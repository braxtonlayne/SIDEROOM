//! One gateway session: sequence counter, replay buffer, live connection slot.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Value, json};
use sr_core::{GuildId, UserId};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::protocol::{Payload, op};

/// Messages from a session to its connection task.
#[derive(Debug, Clone)]
pub(crate) enum Out {
    Frame(Arc<str>),
    Reconnect,
    /// Re-check the connection's credential now: the account's sessions were revoked (SEC-AUD-002).
    Recheck,
}

struct Buffered {
    seq: u64,
    at: Instant,
    text: Arc<str>,
}

struct Link {
    conn_id: u64,
    tx: mpsc::Sender<Out>,
}

struct Inner {
    seq: u64,
    buf: VecDeque<Buffered>,
    link: Option<Link>,
    detached_at: Option<Instant>,
    guilds: HashSet<GuildId>,
    /// Per guild, what the client has been sent and still holds (D-1056). Kept by [`Session::deliver`].
    sent: HashMap<GuildId, Sent>,
}

/// The channels and threads of one guild that a session's client holds.
#[derive(Debug, Clone, Default)]
pub(crate) struct Sent {
    /// Channel id -> channel type.
    pub channels: HashMap<u64, u64>,
    /// Thread id -> (parent channel id, channel type).
    pub threads: HashMap<u64, (Option<u64>, u64)>,
}

/// A snowflake in a payload: a string (Discord's shape) or a number.
fn id_of(v: Option<&Value>) -> Option<u64> {
    let v = v?;
    v.as_str()
        .and_then(|s| s.parse().ok())
        .or_else(|| v.as_u64())
}

fn kind_of(v: &Value) -> u64 {
    v.get("type").and_then(Value::as_u64).unwrap_or(0)
}

fn note_thread(sent: &mut Sent, v: &Value) {
    if let Some(id) = id_of(v.get("id")) {
        sent.threads
            .insert(id, (id_of(v.get("parent_id")), kind_of(v)));
    }
}

/// Follow a dispatch into the record of what the client holds.
fn track(sent: &mut HashMap<GuildId, Sent>, name: &str, data: &Value) {
    let guild_key = match name {
        "GUILD_CREATE" | "GUILD_DELETE" => "id",
        "CHANNEL_CREATE" | "CHANNEL_UPDATE" | "CHANNEL_DELETE" | "THREAD_CREATE"
        | "THREAD_UPDATE" | "THREAD_DELETE" | "THREAD_LIST_SYNC" => "guild_id",
        _ => return,
    };
    let Some(guild) = id_of(data.get(guild_key)).map(GuildId::new) else {
        return;
    };
    let list = |key: &str| data.get(key).and_then(Value::as_array);
    match name {
        "GUILD_DELETE" => {
            sent.remove(&guild);
        }
        "GUILD_CREATE" => {
            // A body without a channel list (unavailable guild) leaves nothing to compare against.
            let Some(channels) = list("channels") else {
                sent.remove(&guild);
                return;
            };
            let mut s = Sent::default();
            for c in channels {
                if let Some(id) = id_of(c.get("id")) {
                    s.channels.insert(id, kind_of(c));
                }
            }
            for t in list("threads").into_iter().flatten() {
                note_thread(&mut s, t);
            }
            sent.insert(guild, s);
        }
        _ => {
            let Some(s) = sent.get_mut(&guild) else {
                return;
            };
            let id = id_of(data.get("id"));
            match name {
                "CHANNEL_CREATE" | "CHANNEL_UPDATE" => {
                    if let Some(id) = id {
                        s.channels.insert(id, kind_of(data));
                    }
                }
                "CHANNEL_DELETE" => {
                    if let Some(id) = id {
                        s.channels.remove(&id);
                    }
                }
                "THREAD_CREATE" | "THREAD_UPDATE" => note_thread(s, data),
                "THREAD_DELETE" => {
                    if let Some(id) = id {
                        s.threads.remove(&id);
                    }
                }
                _ => {
                    for t in list("threads").into_iter().flatten() {
                        note_thread(s, t);
                    }
                }
            }
        }
    }
}

pub(crate) struct Session {
    pub id: String,
    pub user: UserId,
    pub intents: u64,
    /// `(shard_id, shard_count)` of a sharded bot session (DEV-BOT-002).
    pub shard: Option<(u32, u32)>,
    /// A bot account (op 8 checks its intents; user sessions hold all of them).
    pub bot: bool,
    window: Duration,
    capacity: usize,
    /// Cached age-gate answer: 0 unknown, 1 confirmed, 2 not confirmed (D-199).
    age: AtomicU8,
    /// Cached sensitive-media settings and friends (D-230); `None` until looked up.
    safety: Mutex<Option<Arc<SafetyView>>>,
    /// The user object READY carried, refreshed by every credential re-check; a resync's READY reuses it.
    user_json: Mutex<Value>,
    inner: Mutex<Inner>,
}

/// What the session`s user wants done with sensitive attachments, and who their friends are.
/// `None` inside means nothing is filtered (bots, or no source).
pub(crate) type SafetyView = Option<(sr_chat::social::safety::SensitiveMedia, HashSet<UserId>)>;

impl Session {
    pub fn new(
        id: String,
        user: UserId,
        intents: u64,
        window: Duration,
        capacity: usize,
        conn_id: u64,
        tx: mpsc::Sender<Out>,
    ) -> Self {
        Self {
            id,
            user,
            intents,
            shard: None,
            bot: false,
            window,
            capacity,
            age: AtomicU8::new(0),
            safety: Mutex::new(None),
            user_json: Mutex::new(Value::Null),
            inner: Mutex::new(Inner {
                seq: 0,
                buf: VecDeque::new(),
                link: Some(Link { conn_id, tx }),
                detached_at: None,
                guilds: HashSet::new(),
                sent: HashMap::new(),
            }),
        }
    }

    /// The user object for READY (identify, or the last credential re-check).
    pub fn user_json(&self) -> Value {
        self.user_json
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn set_user_json(&self, user: Value) {
        *self.user_json.lock().unwrap_or_else(|p| p.into_inner()) = user;
    }

    /// The cached age-gate answer, `None` until looked up.
    pub fn age_cached(&self) -> Option<bool> {
        match self.age.load(Ordering::Relaxed) {
            1 => Some(true),
            2 => Some(false),
            _ => None,
        }
    }

    pub fn set_age_cached(&self, confirmed: bool) {
        self.age
            .store(if confirmed { 1 } else { 2 }, Ordering::Relaxed);
    }

    pub fn safety_cached(&self) -> Option<Arc<SafetyView>> {
        self.safety
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn set_safety_cached(&self, v: SafetyView) -> Arc<SafetyView> {
        let v = Arc::new(v);
        *self.safety.lock().unwrap_or_else(|p| p.into_inner()) = Some(v.clone());
        v
    }

    /// Forget the cached sensitive-media view (settings or relationships changed).
    pub fn clear_safety_cache(&self) {
        *self.safety.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// Forget the cached age-gate answer (the account answer changed).
    pub fn clear_age_cache(&self) {
        self.age.store(0, Ordering::Relaxed);
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn trim(&self, g: &mut Inner, now: Instant) {
        while g.buf.len() > self.capacity
            || g.buf
                .front()
                .is_some_and(|b| now.duration_since(b.at) > self.window)
        {
            g.buf.pop_front();
        }
    }

    /// Assign the next sequence number, buffer for resume, push to the live
    /// connection. A full or closed queue detaches the connection (the client
    /// then resumes from the buffer).
    pub fn deliver(&self, name: &str, data: Value) {
        let now = Instant::now();
        let mut g = self.lock();
        track(&mut g.sent, name, &data);
        g.seq += 1;
        let seq = g.seq;
        let mut p = Payload::new(op::DISPATCH, data);
        p.s = Some(seq);
        p.t = Some(name.to_owned());
        let text: Arc<str> = p.to_text().into();
        g.buf.push_back(Buffered {
            seq,
            at: now,
            text: text.clone(),
        });
        self.trim(&mut g, now);
        if let Some(l) = &g.link
            && l.tx.try_send(Out::Frame(text)).is_err()
        {
            tracing::warn!(user = %self.user, seq, "gateway session fell behind its connection; detached");
            g.link = None;
            g.detached_at = Some(now);
        }
    }

    pub fn deliver_marker(&self, name: &str) {
        self.deliver(name, json!({}));
    }

    /// Attach a new connection and replay everything after `after`.
    /// `false` when the buffer no longer covers the gap or `after` is ahead.
    pub fn resume(&self, conn_id: u64, tx: mpsc::Sender<Out>, after: u64) -> bool {
        let now = Instant::now();
        let mut g = self.lock();
        self.trim(&mut g, now);
        if after > g.seq {
            return false;
        }
        if after < g.seq && g.buf.front().is_none_or(|b| b.seq > after + 1) {
            return false;
        }
        for b in g.buf.iter().filter(|b| b.seq > after) {
            if tx.try_send(Out::Frame(b.text.clone())).is_err() {
                return false;
            }
        }
        g.link = Some(Link { conn_id, tx });
        g.detached_at = None;
        true
    }

    pub fn detach(&self, conn_id: u64) {
        let mut g = self.lock();
        if g.link.as_ref().is_some_and(|l| l.conn_id == conn_id) {
            g.link = None;
            g.detached_at = Some(Instant::now());
        }
    }

    pub fn send_reconnect(&self) {
        if let Some(l) = &self.lock().link {
            let _ = l.tx.try_send(Out::Reconnect);
        }
    }

    /// Ask the attached connection to re-check its credential now (SEC-AUD-002). A connection whose
    /// session was revoked closes with 4004; one whose session is still live carries on.
    pub fn send_recheck(&self) {
        if let Some(l) = &self.lock().link {
            let _ = l.tx.try_send(Out::Recheck);
        }
    }

    pub fn is_expired(&self) -> bool {
        self.lock()
            .detached_at
            .is_some_and(|t| Instant::now().duration_since(t) > self.window)
    }

    /// How long the session has had no socket attached; `None` while one is.
    pub fn detached_for(&self, now: Instant) -> Option<Duration> {
        self.lock()
            .detached_at
            .map(|t| now.saturating_duration_since(t))
    }

    /// Whether a live socket is currently attached (not just resumable).
    pub fn is_attached(&self) -> bool {
        self.lock().link.is_some()
    }

    pub fn guilds(&self) -> Vec<GuildId> {
        self.lock().guilds.iter().copied().collect()
    }

    /// What this session's client holds of `guild`; `None` when it was sent no channel list.
    pub(crate) fn sent(&self, guild: GuildId) -> Option<Sent> {
        self.lock().sent.get(&guild).cloned()
    }

    pub fn add_guild(&self, g: GuildId) -> bool {
        self.lock().guilds.insert(g)
    }

    pub fn remove_guild(&self, g: GuildId) -> bool {
        self.lock().guilds.remove(&g)
    }

    /// Whether this session's shard owns `guild` (`(guild_id >> 22) % shard_count ==
    /// shard_id`, Discord's rule). Unsharded sessions own everything.
    pub fn owns_guild(&self, g: GuildId) -> bool {
        self.shard
            .is_none_or(|(id, n)| (g.get() >> 22) % u64::from(n.max(1)) == u64::from(id))
    }

    /// Whether a user-addressed dispatch belongs to this shard: events naming a guild go to
    /// the guild's shard, everything else (direct messages, account events) to shard 0.
    pub fn owns_user_event(&self, data: &Value) -> bool {
        let Some((id, n)) = self.shard else {
            return true;
        };
        if n <= 1 {
            return true;
        }
        match data
            .get("guild_id")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<u64>().ok())
        {
            Some(g) => (g >> 22) % u64::from(n) == u64::from(id),
            None => id == 0,
        }
    }

    /// Whether this session should receive `event` given its intents.
    pub fn wants(&self, event: &str) -> bool {
        crate::protocol::intents::required_for(event).is_none_or(|bit| self.intents & bit != 0)
    }
}

/// What an [`crate::traits::OpHandler`] gets to see of an authenticated session.
#[derive(Clone)]
pub struct SessionHandle {
    inner: Arc<Session>,
}

impl SessionHandle {
    pub(crate) fn new(inner: Arc<Session>) -> Self {
        Self { inner }
    }

    pub fn id(&self) -> &str {
        &self.inner.id
    }

    pub fn user(&self) -> UserId {
        self.inner.user
    }

    /// Send a dispatch to this session only.
    pub fn deliver(&self, name: &str, data: Value) {
        self.inner.deliver(name, data);
    }
}
