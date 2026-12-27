//! The gateway hub: session registry, per-guild subscriber sets, EventBus
//! driven fan-out with per-recipient permission filtering, presence, typing.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use futures::{FutureExt, StreamExt};
use serde_json::{Value, json};
use sr_core::{ChannelId, GuildId, Permissions, UserId};
use sr_events::{DomainEvent, EventBus, Topic};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::presence::{Report, merge as presence_merge, sanitize_activities};
use crate::protocol::{PresenceUpdate, intents};
use crate::session::{Out, Session};
use crate::traits::{AuthedUser, Authenticator, GuildDirectory, OpHandler};
use crate::voice::{VoiceConfig, VoiceState};

/// Discord's default `large_threshold`: guilds at or above it get no initial presences.
pub const LARGE_THRESHOLD_DEFAULT: u64 = 50;
/// Discord's maximum `large_threshold`.
pub const LARGE_THRESHOLD_MAX: u64 = 250;

/// GUILD_CREATE bodies built at once while a session identifies (each is a dozen or more directory reads).
pub(crate) const GUILD_CREATE_CONCURRENCY: usize = 4;

/// Most gateway sessions one account holds, disconnected ones in the resume window included (D-1058).
pub(crate) const MAX_SESSIONS_PER_USER: usize = 25;
/// Most IDENTIFYs one account sends per [`IDENTIFY_WINDOW`] (D-1058). RESUME does not count.
pub(crate) const IDENTIFY_LIMIT: usize = 30;
pub(crate) const IDENTIFY_WINDOW: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct GatewayConfig {
    /// Sent in HELLO. Docs/05 6.4: 41250 ms.
    pub heartbeat_interval: Duration,
    /// Extra slack before a silent client is closed with 4009: 30 s (P24-GW-1), so a stalled page or a
    /// backgrounded tab whose timers Chrome aligns to one wake-up a minute is not timed out.
    pub heartbeat_grace: Duration,
    /// How long a disconnected session stays resumable (2 minutes).
    pub resume_window: Duration,
    /// Max buffered events per session (5,000).
    pub resume_buffer: usize,
    pub resume_gateway_url: Option<String>,
    /// How long a TYPING_START keeps a user "typing".
    pub typing_ttl: Duration,
    /// Period of the background expiry sweep.
    pub sweep_interval: Duration,
    /// GUILD_CREATE carries `presences` only for guilds with fewer members than this
    /// (clamped to [`LARGE_THRESHOLD_MAX`]).
    pub large_threshold: u64,
    /// `Origin` values allowed to authenticate with the `sr_session` cookie.
    /// Empty disables cookie authentication.
    pub allowed_origins: Vec<String>,
    /// Handlers for client opcodes the gateway does not implement itself.
    pub handlers: Vec<Arc<dyn OpHandler>>,
    /// Voice (op 4, `VOICE_SERVER_UPDATE`). `None` disables joining voice channels.
    pub voice: Option<VoiceConfig>,
    /// How often an identified connection re-checks its token or cookie (SEC-AUD-002): 60 s. The
    /// `SessionsRevoked` bus event closes a revoked session's socket at once; this is the backstop for
    /// revocations that publish nothing (a Person ban, the moderation sweep) or an event that was lost.
    pub session_recheck: Duration,
    /// How long a socket may stay open without a successful IDENTIFY or RESUME (SEC-AUD-010): 30 s.
    /// Heartbeats do not extend it. Closed with 4009, which a client answers by reconnecting.
    pub identify_timeout: Duration,
    /// Most sockets one client address may hold open before IDENTIFY/RESUME succeeds (SEC-AUD-010):
    /// 32. Further upgrades from that address get 429. The address comes from the embedder
    /// ([`crate::PeerIp`]); without one there is no per-address cap.
    pub max_unidentified_per_ip: usize,
    /// Least time between two resync rounds for one server or one user after event-bus lag (D-646): 30 s. A lag
    /// inside the floor sets a flag and yields exactly one more round when the floor ends. A code constant, never
    /// an operator setting.
    pub resync_floor: Duration,
    /// The same floor for the platform marker: 60 s.
    pub resync_platform_floor: Duration,
    /// Sessions the whole node tells per second during resyncs (burst: the same number): 40.
    pub resync_sessions_per_second: u32,
    /// Most keys waiting for a resync round; past it the oldest is dropped with a warning: 256.
    pub resync_queue_max: usize,
}

impl fmt::Debug for GatewayConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GatewayConfig")
            .field("heartbeat_interval", &self.heartbeat_interval)
            .field("heartbeat_grace", &self.heartbeat_grace)
            .field("resume_window", &self.resume_window)
            .field("resume_buffer", &self.resume_buffer)
            .field("resume_gateway_url", &self.resume_gateway_url)
            .field("typing_ttl", &self.typing_ttl)
            .field("sweep_interval", &self.sweep_interval)
            .field("large_threshold", &self.large_threshold)
            .field("allowed_origins", &self.allowed_origins)
            .field("handlers", &self.handlers.len())
            .field("voice", &self.voice.is_some())
            .field("session_recheck", &self.session_recheck)
            .field("identify_timeout", &self.identify_timeout)
            .field("max_unidentified_per_ip", &self.max_unidentified_per_ip)
            .field("resync_floor", &self.resync_floor)
            .field("resync_platform_floor", &self.resync_platform_floor)
            .field(
                "resync_sessions_per_second",
                &self.resync_sessions_per_second,
            )
            .field("resync_queue_max", &self.resync_queue_max)
            .finish()
    }
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            heartbeat_interval: Duration::from_millis(41_250),
            heartbeat_grace: Duration::from_secs(30),
            resume_window: Duration::from_secs(120),
            resume_buffer: 5_000,
            resume_gateway_url: None,
            typing_ttl: Duration::from_secs(10),
            sweep_interval: Duration::from_secs(15),
            large_threshold: LARGE_THRESHOLD_DEFAULT,
            allowed_origins: Vec::new(),
            handlers: Vec::new(),
            voice: None,
            session_recheck: Duration::from_secs(60),
            identify_timeout: Duration::from_secs(30),
            max_unidentified_per_ip: 32,
            resync_floor: Duration::from_secs(30),
            resync_platform_floor: Duration::from_secs(60),
            resync_sessions_per_second: 40,
            resync_queue_max: 256,
        }
    }
}

#[derive(Default)]
pub(crate) struct State {
    pub(crate) sessions: HashMap<String, Arc<Session>>,
    pub(crate) by_guild: HashMap<GuildId, HashSet<String>>,
    guild_tasks: HashMap<GuildId, JoinHandle<()>>,
    /// One `Topic::User` subscription per connected user (DM and self events).
    user_tasks: HashMap<UserId, JoinHandle<()>>,
    /// The user's chosen status and custom status (from `PATCH /users/@me/presence`).
    /// Visible only while online.
    presence: HashMap<UserId, PresenceUpdate>,
    /// What each session last reported over op 3 / IDENTIFY, by session id (LNG-PRF-015).
    session_presence: HashMap<String, SessionPresence>,
    /// Orders session reports: larger is newer.
    presence_seq: u64,
    /// The last presence broadcast per user, so a closing session only announces a change.
    last_presence: HashMap<UserId, PresenceUpdate>,
    /// Users with at least one attached socket.
    online: HashSet<UserId>,
    typing: HashMap<(ChannelId, UserId), Instant>,
    /// Voice states by user (a user is in one voice channel at a time). In memory, per node.
    pub(crate) voice: HashMap<UserId, VoiceState>,
    /// Lazy member lists by (guild, channel) while somebody is subscribed (LNG-GLD-010).
    pub(crate) lists: HashMap<(GuildId, ChannelId), crate::lists::ListState>,
    /// Guilds whose lists wait for a debounced refresh; the flag asks for a member refetch.
    pub(crate) list_dirty: HashMap<GuildId, bool>,
    /// Per guild: bumped for every event that changes what a GUILD_CREATE carries (D-646, the snapshot race).
    pub(crate) snapshot_epoch: HashMap<GuildId, u64>,
    /// Per guild: bumped for member, role, channel and guild events, so a session built across one rebuilds.
    structure_epoch: HashMap<GuildId, u64>,
    /// When each account's recent IDENTIFYs were accepted (D-1058).
    identifies: HashMap<UserId, VecDeque<Instant>>,
    /// Sessions being built, which count against the account's session limit.
    identifying: HashMap<UserId, usize>,
    pub(crate) vx: crate::voice::VoiceExtra,
    background: Vec<JoinHandle<()>>,
}

/// One session's last presence report and its client platform.
pub(crate) struct SessionPresence {
    pub platform: &'static str,
    pub update: Option<PresenceUpdate>,
    pub order: u64,
}

pub(crate) struct Inner {
    pub cfg: GatewayConfig,
    pub auth: Arc<dyn Authenticator>,
    pub dir: Arc<dyn GuildDirectory>,
    pub(crate) bus: Arc<dyn EventBus>,
    state: Mutex<State>,
    next_conn: AtomicU64,
    /// Users seen since the last [`Gateway::drain_seen`] (D-166).
    seen: Mutex<HashSet<UserId>>,
    /// Sockets that have not identified yet (SEC-AUD-010).
    unidentified: Mutex<Unidentified>,
    /// Resync rounds after bus lag (D-646).
    pub(crate) resync: Arc<crate::resync::ResyncQueue>,
}

/// Open sockets without a session yet: in total and per client address.
#[derive(Default)]
struct Unidentified {
    total: usize,
    by_ip: HashMap<IpAddr, usize>,
}

/// One socket counted in [`Gateway::unidentified_count`] until it identifies (dropped) or closes.
pub(crate) struct UnidentifiedSlot {
    inner: Weak<Inner>,
    peer: Option<IpAddr>,
}

impl Drop for UnidentifiedSlot {
    fn drop(&mut self) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let mut u = inner
            .unidentified
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        u.total = u.total.saturating_sub(1);
        if let Some(ip) = self.peer
            && let Some(n) = u.by_ip.get_mut(&ip)
        {
            *n = n.saturating_sub(1);
            if *n == 0 {
                u.by_ip.remove(&ip);
            }
        }
    }
}

/// Cheap-to-clone handle; mount [`crate::ws::routes`] with it as router state.
#[derive(Clone)]
pub struct Gateway {
    pub(crate) inner: Arc<Inner>,
}

/// A place under [`MAX_SESSIONS_PER_USER`] held while a session is built. Given back when the session is
/// registered, or on drop.
struct Reservation {
    gw: Gateway,
    user: UserId,
    held: bool,
}

impl Reservation {
    fn release(&mut self, st: &mut State) {
        if !std::mem::take(&mut self.held) {
            return;
        }
        if let Some(n) = st.identifying.get_mut(&self.user) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                st.identifying.remove(&self.user);
            }
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.held {
            let gw = self.gw.clone();
            self.release(&mut gw.st());
        }
    }
}

/// A dispatch derived from a domain event.
struct Dispatch {
    name: &'static str,
    data: Value,
    channel: Option<ChannelId>,
    /// When set, only these users receive the dispatch (producer-computed audience).
    audience: Option<HashSet<UserId>>,
    /// Channel whose 18+ flag gates the dispatch when `channel` is None (a deleted thread's parent).
    age_channel: Option<ChannelId>,
}

/// Unix milliseconds as an ISO 8601 UTC timestamp (`2026-01-02T03:04:05.678000+00:00`).
pub(crate) fn iso_utc(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{millis:03}000+00:00",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// A dispatch whose `d` is the event's ready-made Discord payload object.
fn passthrough(name: &'static str, payload: &Value, channel: Option<ChannelId>) -> Dispatch {
    Dispatch {
        name,
        data: payload.clone(),
        channel,
        audience: None,
        age_channel: None,
    }
}

/// Guild-level permission a recipient must hold for `name`, on top of the intent
/// check. These dispatches describe moderation and configuration state that
/// ordinary members must not see.
pub fn required_guild_permission(name: &str) -> Option<Permissions> {
    match name {
        "INVITE_CREATE" | "INVITE_DELETE" => Some(Permissions::MANAGE_CHANNELS),
        "AUTO_MODERATION_RULE_CREATE"
        | "AUTO_MODERATION_RULE_UPDATE"
        | "AUTO_MODERATION_RULE_DELETE"
        | "AUTO_MODERATION_ACTION_EXECUTION" => Some(Permissions::MANAGE_GUILD),
        "GUILD_AUDIT_LOG_ENTRY_CREATE" => Some(Permissions::VIEW_AUDIT_LOG),
        _ => None,
    }
}

/// Dispatches of an age-restricted channel that sessions without the 18+ answer do not
/// receive (D-199).
fn age_gated(name: &str) -> bool {
    name.starts_with("MESSAGE_")
        || name.starts_with("THREAD_")
        || matches!(name, "TYPING_START" | "CHANNEL_PINS_UPDATE")
}

/// Per-session view of a dispatch. Without `MESSAGE_CONTENT` a bot sees message
/// content, embeds, attachments, components and polls only for DMs, messages that
/// mention it, and its own messages (Discord rule, docs/05 section 6.2).
fn redact_for(session: &Session, name: &str, data: &Value) -> Option<Value> {
    if !matches!(name, "MESSAGE_CREATE" | "MESSAGE_UPDATE")
        || session.intents & intents::MESSAGE_CONTENT != 0
    {
        return None;
    }
    let me = session.user.to_string();
    let is_dm = data.get("guild_id").is_none_or(Value::is_null);
    let own = data.pointer("/author/id").and_then(Value::as_str) == Some(me.as_str());
    let mentioned = data
        .get("mentions")
        .and_then(Value::as_array)
        .is_some_and(|m| {
            m.iter()
                .any(|u| u.get("id").and_then(Value::as_str) == Some(me.as_str()))
        });
    if is_dm || own || mentioned {
        return None;
    }
    let mut v = data.clone();
    if let Some(o) = v.as_object_mut() {
        o.insert("content".into(), json!(""));
        o.remove("message_snapshots");
        o.remove("sticker_items");
        for k in ["embeds", "attachments", "components"] {
            o.insert(k.into(), json!([]));
        }
        o.remove("poll");
    }
    Some(v)
}

/// Deliver `data` to one session, redacted for its intents.
fn deliver_to(session: &Session, name: &str, data: &Value) {
    match redact_for(session, name, data) {
        Some(v) => session.deliver(name, v),
        None => session.deliver(name, data.clone()),
    }
}

fn to_dispatch(ev: &DomainEvent) -> Option<Dispatch> {
    Some(match ev {
        // The message family is full-payload (Discord shaped), built by the producer.
        DomainEvent::MessageSent { channel, data, .. } => Dispatch {
            name: "MESSAGE_CREATE",
            data: data.clone(),
            channel: Some(*channel),
            audience: None,
            age_channel: None,
        },
        // A moderator restored a deleted message (N-21): clients get the full object again, marked so they do
        // not treat it as new (no mention bump, no notification; D-338). Only the dispatch carries the flag; the
        // producer's payload (search, audit) stays the plain object.
        DomainEvent::MessageRestored { channel, data, .. } => {
            let mut data = data.clone();
            if let Some(o) = data.as_object_mut() {
                o.insert("restored".into(), Value::Bool(true));
            }
            Dispatch {
                name: "MESSAGE_CREATE",
                data,
                channel: Some(*channel),
                audience: None,
                age_channel: None,
            }
        }
        DomainEvent::MessageEdited { channel, data, .. } => Dispatch {
            name: "MESSAGE_UPDATE",
            data: data.clone(),
            channel: Some(*channel),
            audience: None,
            age_channel: None,
        },
        DomainEvent::MessageDeleted {
            guild,
            channel,
            message_id,
        } => Dispatch {
            name: "MESSAGE_DELETE",
            data: json!({
                "id": message_id.to_string(), "channel_id": channel, "guild_id": guild,
            }),
            channel: Some(*channel),
            audience: None,
            age_channel: None,
        },
        DomainEvent::MessagesBulkDeleted {
            guild,
            channel,
            message_ids,
        } => Dispatch {
            name: "MESSAGE_DELETE_BULK",
            data: json!({
                "ids": message_ids.iter().map(u64::to_string).collect::<Vec<_>>(),
                "channel_id": channel, "guild_id": guild,
            }),
            channel: Some(*channel),
            audience: None,
            age_channel: None,
        },
        DomainEvent::ReactionAdded {
            guild,
            channel,
            message_id,
            user,
            emoji,
            message_author,
        } => Dispatch {
            name: "MESSAGE_REACTION_ADD",
            data: {
                let mut d = json!({
                    "user_id": user, "channel_id": channel, "message_id": message_id.to_string(),
                    "guild_id": guild, "emoji": emoji, "burst": false,
                });
                // Discord's field: the author of the reacted-to message, when the sender knew it.
                if let Some(a) = message_author {
                    d["message_author_id"] = json!(a);
                }
                d
            },
            channel: Some(*channel),
            audience: None,
            age_channel: None,
        },
        DomainEvent::ReactionRemoved {
            guild,
            channel,
            message_id,
            user,
            emoji,
        } => Dispatch {
            name: "MESSAGE_REACTION_REMOVE",
            data: json!({
                "user_id": user, "channel_id": channel, "message_id": message_id.to_string(),
                "guild_id": guild, "emoji": emoji, "burst": false,
            }),
            channel: Some(*channel),
            audience: None,
            age_channel: None,
        },
        DomainEvent::ReactionsCleared {
            guild,
            channel,
            message_id,
        } => Dispatch {
            name: "MESSAGE_REACTION_REMOVE_ALL",
            data: json!({
                "channel_id": channel, "message_id": message_id.to_string(), "guild_id": guild,
            }),
            channel: Some(*channel),
            audience: None,
            age_channel: None,
        },
        DomainEvent::ReactionEmojiCleared {
            guild,
            channel,
            message_id,
            emoji,
        } => Dispatch {
            name: "MESSAGE_REACTION_REMOVE_EMOJI",
            data: json!({
                "channel_id": channel, "message_id": message_id.to_string(),
                "guild_id": guild, "emoji": emoji,
            }),
            channel: Some(*channel),
            audience: None,
            age_channel: None,
        },
        DomainEvent::PollVoteAdded {
            guild,
            channel,
            message_id,
            user,
            answer_id,
        } => Dispatch {
            name: "MESSAGE_POLL_VOTE_ADD",
            data: json!({
                "user_id": user, "channel_id": channel, "message_id": message_id.to_string(),
                "guild_id": guild, "answer_id": answer_id,
            }),
            channel: Some(*channel),
            audience: None,
            age_channel: None,
        },
        DomainEvent::PollVoteRemoved {
            guild,
            channel,
            message_id,
            user,
            answer_id,
        } => Dispatch {
            name: "MESSAGE_POLL_VOTE_REMOVE",
            data: json!({
                "user_id": user, "channel_id": channel, "message_id": message_id.to_string(),
                "guild_id": guild, "answer_id": answer_id,
            }),
            channel: Some(*channel),
            audience: None,
            age_channel: None,
        },
        DomainEvent::ToolRoomUpdated {
            channel, payload, ..
        } => passthrough("TOOL_ROOM_UPDATE", payload, Some(*channel)),
        DomainEvent::ChannelPinsUpdated {
            guild,
            channel,
            last_pin_ms,
        } => Dispatch {
            name: "CHANNEL_PINS_UPDATE",
            data: json!({
                "channel_id": channel, "guild_id": guild,
                "last_pin_timestamp": last_pin_ms.map(iso_utc),
            }),
            channel: Some(*channel),
            audience: None,
            age_channel: None,
        },
        DomainEvent::TypingStarted {
            guild,
            channel,
            user,
            timestamp,
        } => Dispatch {
            name: "TYPING_START",
            data: json!({
                "channel_id": channel, "guild_id": guild, "user_id": user, "timestamp": timestamp,
            }),
            channel: Some(*channel),
            audience: None,
            age_channel: None,
        },
        DomainEvent::ThreadCreated {
            thread, payload, ..
        } => passthrough("THREAD_CREATE", payload, Some(*thread)),
        DomainEvent::ThreadUpdated {
            thread, payload, ..
        } => passthrough("THREAD_UPDATE", payload, Some(*thread)),
        // The thread is gone, so the producer carries who could see it.
        DomainEvent::ThreadDeleted {
            payload, viewers, ..
        } => Dispatch {
            audience: Some(viewers.iter().copied().collect()),
            // The thread row is gone: its parent decides the 18+ gate (SEC-AUD-068, D-199).
            age_channel: payload
                .get("parent_id")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<u64>().ok())
                .map(ChannelId::new),
            ..passthrough("THREAD_DELETE", payload, None)
        },
        DomainEvent::ThreadMembersUpdated {
            thread, payload, ..
        } => passthrough("THREAD_MEMBERS_UPDATE", payload, Some(*thread)),
        DomainEvent::ThreadMemberUpdated { payload, .. } => {
            passthrough("THREAD_MEMBER_UPDATE", payload, None)
        }
        DomainEvent::MemberJoined { payload, .. } => passthrough("GUILD_MEMBER_ADD", payload, None),
        DomainEvent::MemberLeft { guild, user } => Dispatch {
            name: "GUILD_MEMBER_REMOVE",
            data: json!({ "guild_id": guild, "user": { "id": user } }),
            channel: None,
            audience: None,
            age_channel: None,
        },
        DomainEvent::ChannelCreated {
            channel, payload, ..
        } => passthrough("CHANNEL_CREATE", payload, Some(*channel)),
        DomainEvent::ChannelUpdated {
            channel, payload, ..
        } => passthrough("CHANNEL_UPDATE", payload, Some(*channel)),
        // The channel no longer exists, so it cannot be permission-filtered here; the
        // producer carries the set of members who could see it (open question 159).
        DomainEvent::ChannelDeleted {
            payload, viewers, ..
        } => Dispatch {
            audience: Some(viewers.iter().copied().collect()),
            ..passthrough("CHANNEL_DELETE", payload, None)
        },
        DomainEvent::GuildUpdated { payload, .. } => passthrough("GUILD_UPDATE", payload, None),
        DomainEvent::RoleCreated { payload, .. } => passthrough("GUILD_ROLE_CREATE", payload, None),
        DomainEvent::RoleUpdated { payload, .. } => passthrough("GUILD_ROLE_UPDATE", payload, None),
        DomainEvent::RoleDeleted { payload, .. } => passthrough("GUILD_ROLE_DELETE", payload, None),
        DomainEvent::MemberUpdated { payload, .. } => {
            passthrough("GUILD_MEMBER_UPDATE", payload, None)
        }
        DomainEvent::MemberBanned { payload, .. } => passthrough("GUILD_BAN_ADD", payload, None),
        DomainEvent::MemberUnbanned { payload, .. } => {
            passthrough("GUILD_BAN_REMOVE", payload, None)
        }
        DomainEvent::InviteCreated {
            channel, payload, ..
        } => passthrough("INVITE_CREATE", payload, Some(*channel)),
        DomainEvent::InviteDeleted {
            channel, payload, ..
        } => passthrough("INVITE_DELETE", payload, Some(*channel)),
        DomainEvent::EmojisUpdated { payload, .. } => {
            passthrough("GUILD_EMOJIS_UPDATE", payload, None)
        }
        DomainEvent::ListeningRoomUpdated {
            channel, payload, ..
        } => passthrough("LISTENING_ROOM_UPDATE", payload, Some(*channel)),
        DomainEvent::StorageMountUpdated { payload, .. } => {
            passthrough("STORAGE_MOUNT_UPDATE", payload, None)
        }
        DomainEvent::GuildAppearanceUpdated { payload, .. } => {
            passthrough("SR_GUILD_APPEARANCE_UPDATE", payload, None)
        }
        DomainEvent::GuildEntitlementUpdated { payload, .. } => {
            passthrough("SR_ENTITLEMENT_UPDATE", payload, None)
        }
        DomainEvent::StickersUpdated { payload, .. } => {
            passthrough("GUILD_STICKERS_UPDATE", payload, None)
        }
        DomainEvent::SoundboardUpdated { payload, .. } => {
            passthrough("GUILD_SOUNDBOARD_SOUNDS_UPDATE", payload, None)
        }
        // An event tied to a channel is visible only to members who can view it; an external event
        // has no channel and stays guild-wide (SEC-AUD-072, D-602).
        DomainEvent::ScheduledEvent { kind, payload, .. } => {
            let channel = payload
                .get("channel_id")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<u64>().ok())
                .map(ChannelId::new);
            passthrough(kind.dispatch_name(), payload, channel)
        }
        DomainEvent::WebhooksUpdated { guild, channel } => Dispatch {
            name: "WEBHOOKS_UPDATE",
            data: json!({ "guild_id": guild, "channel_id": channel }),
            channel: Some(*channel),
            audience: None,
            age_channel: None,
        },
        DomainEvent::AutoModRuleCreated { payload, .. } => {
            passthrough("AUTO_MODERATION_RULE_CREATE", payload, None)
        }
        DomainEvent::AutoModRuleUpdated { payload, .. } => {
            passthrough("AUTO_MODERATION_RULE_UPDATE", payload, None)
        }
        DomainEvent::AutoModRuleDeleted { payload, .. } => {
            passthrough("AUTO_MODERATION_RULE_DELETE", payload, None)
        }
        DomainEvent::AutoModActionExecuted { payload, .. } => {
            passthrough("AUTO_MODERATION_ACTION_EXECUTION", payload, None)
        }
        DomainEvent::AuditLogEntryCreated { payload, .. } => {
            passthrough("GUILD_AUDIT_LOG_ENTRY_CREATE", payload, None)
        }
        DomainEvent::UserUpdated { payload, .. } => passthrough("USER_UPDATE", payload, None),
        // Handled as subscription lifecycle by the platform pump.
        DomainEvent::GuildCreated { .. }
        | DomainEvent::GuildDeleted { .. }
        | DomainEvent::FeatureSettingsChanged { .. }
        // Internal voice presence for feature modules; clients get VOICE_STATE_UPDATE.
        | DomainEvent::VoiceJoined { .. }
        | DomainEvent::VoiceLeft { .. }
        | DomainEvent::StaffAlert { .. }
        | DomainEvent::StaffFeed { .. }
        | DomainEvent::PlatformBroadcast { .. }
        | DomainEvent::ReviewCard { .. }
        | DomainEvent::PackageCard { .. }
        // Merged with the live sessions by `Gateway::on_user_event`.
        | DomainEvent::PresenceChanged { .. }
        | DomainEvent::UserScoped { .. }
        // Handled by `Gateway::on_user_event`: never sent to a client.
        | DomainEvent::SessionsRevoked { .. }
        | DomainEvent::CallRestricted { .. } => return None,
    })
}

impl Gateway {
    pub fn new(
        cfg: GatewayConfig,
        auth: Arc<dyn Authenticator>,
        dir: Arc<dyn GuildDirectory>,
        bus: Arc<dyn EventBus>,
    ) -> Self {
        let resync = Arc::new(crate::resync::ResyncQueue::new(&cfg));
        Self {
            inner: Arc::new(Inner {
                cfg,
                auth,
                dir,
                bus,
                state: Mutex::new(State::default()),
                next_conn: AtomicU64::new(1),
                seen: Mutex::new(HashSet::new()),
                unidentified: Mutex::new(Unidentified::default()),
                resync,
            }),
        }
    }

    pub fn config(&self) -> &GatewayConfig {
        &self.inner.cfg
    }

    pub(crate) fn st(&self) -> MutexGuard<'_, State> {
        self.inner.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Spawn the platform-topic pump (guild lifecycle) and the expiry sweeper.
    /// Call once from within a tokio runtime.
    pub fn start(&self) {
        let weak = Arc::downgrade(&self.inner);
        let mut platform = self.inner.bus.subscribe_lagging(Topic::Platform);
        let pump = tokio::spawn(async move {
            while let Some(item) = platform.next().await {
                let Some(inner) = weak.upgrade() else { break };
                let gw = Gateway { inner };
                match item {
                    Ok(ev) => gw.handle_platform(ev).await,
                    Err(missed) => {
                        // Events were dropped: a MemberLeft or MemberJoined may be among them, and access
                        // follows membership (SEC-AUD-124, D-620). Coalesce a burst of gaps into one reconcile;
                        // an event that arrives while draining is handled right after it.
                        tracing::warn!(missed, "platform pump lagged; reconciling memberships");
                        let mut pending = None;
                        while let Some(next) = platform.next().now_or_never().flatten() {
                            match next {
                                Err(more) => {
                                    tracing::warn!(missed = more, "platform pump lagged again")
                                }
                                Ok(ev) => {
                                    pending = Some(ev);
                                    break;
                                }
                            }
                        }
                        gw.reconcile_memberships().await;
                        // Lost broadcasts (feature flags, announcements) are refetched by the clients (D-646).
                        gw.inner.resync.request(crate::resync::Key::Platform);
                        if let Some(ev) = pending {
                            gw.handle_platform(ev).await;
                        }
                    }
                }
            }
        });
        let weak = Arc::downgrade(&self.inner);
        let period = self.inner.cfg.sweep_interval;
        let sweeper = tokio::spawn(async move {
            loop {
                tokio::time::sleep(period).await;
                let Some(inner) = weak.upgrade() else { break };
                Gateway { inner }.sweep().await;
            }
        });
        let resync = tokio::spawn(crate::resync::run(
            self.inner.resync.clone(),
            Arc::downgrade(&self.inner),
        ));
        self.st().background.extend([pump, sweeper, resync]);
    }

    /// Abort every background task.
    pub fn shutdown(&self) {
        let mut st = self.st();
        for h in st.background.drain(..) {
            h.abort();
        }
        for (_, h) in st.guild_tasks.drain() {
            h.abort();
        }
        for (_, h) in st.user_tasks.drain() {
            h.abort();
        }
    }

    pub(crate) fn next_conn_id(&self) -> u64 {
        self.inner.next_conn.fetch_add(1, Ordering::Relaxed)
    }

    /// Note that `user` was seen now (IDENTIFY, RESUME, or the 10-minute refresh of a
    /// live session). The embedder writes the batch with [`Gateway::drain_seen`].
    pub(crate) fn mark_seen(&self, user: UserId) {
        self.inner
            .seen
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(user);
    }

    /// Take the users seen since the last call, for one batched `last_seen_at` write.
    pub fn drain_seen(&self) -> Vec<UserId> {
        let mut seen = self.inner.seen.lock().unwrap_or_else(|p| p.into_inner());
        seen.drain().collect()
    }

    pub fn session_count(&self) -> usize {
        self.st().sessions.len()
    }

    fn unidentified(&self) -> MutexGuard<'_, Unidentified> {
        self.inner
            .unidentified
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Open sockets that have not identified yet; the embedder's connection cap counts them with
    /// [`Self::session_count`] (SEC-AUD-010).
    pub fn unidentified_count(&self) -> usize {
        self.unidentified().total
    }

    /// Count a new socket from `peer` until it identifies, unless that address already holds
    /// [`GatewayConfig::max_unidentified_per_ip`] such sockets (`None`: refuse it).
    pub(crate) fn admit(&self, peer: Option<IpAddr>) -> Option<UnidentifiedSlot> {
        let max = self.inner.cfg.max_unidentified_per_ip;
        let mut u = self.unidentified();
        if let Some(ip) = peer {
            let n = u.by_ip.entry(ip).or_insert(0);
            if *n >= max {
                return None;
            }
            *n += 1;
        }
        u.total += 1;
        Some(UnidentifiedSlot {
            inner: Arc::downgrade(&self.inner),
            peer,
        })
    }

    // ---- session registry -------------------------------------------------

    fn new_session_id() -> String {
        let mut b = [0u8; 16];
        // A failure here is an OS RNG failure; fall back to a time-derived id
        // (resume also requires a valid token for the same user).
        if getrandom::fill(&mut b).is_err() {
            let n = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            b.copy_from_slice(&n.to_le_bytes());
        }
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    /// Count an IDENTIFY of `user` and hold a session place for it (D-1058). At the limit the longest
    /// disconnected session makes room; with every one connected, or over the rate, it is refused.
    fn reserve_session(&self, user: UserId) -> Result<Reservation, &'static str> {
        let now = Instant::now();
        let mut st = self.st();
        let recent = st.identifies.entry(user).or_default();
        while recent
            .front()
            .is_some_and(|at| now.duration_since(*at) >= IDENTIFY_WINDOW)
        {
            recent.pop_front();
        }
        if recent.len() >= IDENTIFY_LIMIT {
            return Err("identify rate limited");
        }
        loop {
            let held = st.sessions.values().filter(|s| s.user == user).count()
                + st.identifying.get(&user).copied().unwrap_or(0);
            if held < MAX_SESSIONS_PER_USER {
                break;
            }
            let oldest = st
                .sessions
                .values()
                .filter(|s| s.user == user)
                .filter_map(|s| s.detached_for(now).map(|d| (d, s.clone())))
                .max_by_key(|(d, _)| *d);
            let Some((_, s)) = oldest else {
                return Err("too many sessions");
            };
            Self::remove_locked(&mut st, &s);
        }
        // Only an accepted IDENTIFY counts, so a tab retrying at the session limit locks nothing out.
        st.identifies.entry(user).or_default().push_back(now);
        *st.identifying.entry(user).or_default() += 1;
        Ok(Reservation {
            gw: self.clone(),
            user,
            held: true,
        })
    }

    /// Create a session wired to `tx`, deliver READY and one GUILD_CREATE per
    /// guild (in that order), then register for fan-out. The client's platform and the IDENTIFY presence
    /// (if one came) are recorded before the session is announced, so others see ONE `PRESENCE_UPDATE`
    /// with the final `client_status` (SEC-AUD-231). `Err` (the close reason): over a D-1058 limit.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn create_session(
        &self,
        user: &AuthedUser,
        intents: u64,
        conn_id: u64,
        tx: mpsc::Sender<Out>,
        shard: Option<(u32, u32)>,
        platform: &'static str,
        presence: Option<PresenceUpdate>,
    ) -> Result<Arc<Session>, &'static str> {
        let mut reservation = self.reserve_session(user.user_id)?;
        let cfg = &self.inner.cfg;
        let mut guilds = self.inner.dir.guilds_for_user(user.user_id).await;
        // A shard is only told about the servers it owns (DEV-BOT-002).
        if let Some((id, n)) = shard {
            guilds.retain(|g| (g.get() >> 22) % u64::from(n.max(1)) == u64::from(id));
        }
        // The guild is followed from before anything is read, so that an idle one does not lose a change made
        // while this session is built.
        let epochs: Vec<u64> = {
            let mut st = self.st();
            guilds
                .iter()
                .map(|g| {
                    self.ensure_guild_task(&mut st, *g);
                    st.structure_epoch.get(g).copied().unwrap_or(0)
                })
                .collect()
        };
        // servers waited for every GUILD_CREATE to be read in turn).
        let built: Vec<(Value, Option<Value>)> = futures::stream::iter(guilds.iter().copied())
            .map(|g| async move {
                let body = self.guild_create_body(user.user_id, g).await;
                let sync = self.inner.dir.thread_list_sync(user.user_id, g).await;
                (body, sync)
            })
            .buffered(GUILD_CREATE_CONCURRENCY)
            .collect()
            .await;
        let (payloads, syncs): (Vec<Value>, Vec<Option<Value>>) = built.into_iter().unzip();
        let extras = self.inner.dir.ready_extras(user.user_id).await;
        let mut fresh = Session::new(
            Self::new_session_id(),
            user.user_id,
            intents,
            cfg.resume_window,
            cfg.resume_buffer,
            conn_id,
            tx,
        );
        fresh.shard = shard;
        fresh.bot = user.bot;
        fresh.set_user_json(user.user.clone());
        let session = Arc::new(fresh);
        let mut sessions: Vec<Value> = self
            .user_sessions(user.user_id)
            .iter()
            .map(|s| session_entry(s))
            .collect();
        sessions.push(session_entry(&session));
        let ready_user = self.ready_user(&user.user, user.user_id, user.bot).await;
        let ready = self.ready_body(&ready_user, &guilds, &session, sessions, &extras);
        session.deliver("READY", ready);
        for (p, sync) in payloads.into_iter().zip(syncs) {
            session.deliver("GUILD_CREATE", p);
            if let Some(s) = sync
                && session.wants("THREAD_LIST_SYNC")
            {
                session.deliver("THREAD_LIST_SYNC", s);
            }
        }
        for g in &guilds {
            session.add_guild(*g);
        }
        let announce_forced = presence.is_some();
        {
            let mut st = self.st();
            Self::record_session_presence(&mut st, &session, platform, presence);
            st.sessions.insert(session.id.clone(), session.clone());
            reservation.release(&mut st);
            for g in &guilds {
                st.by_guild
                    .entry(*g)
                    .or_default()
                    .insert(session.id.clone());
                self.ensure_guild_task(&mut st, *g);
            }
            self.ensure_user_task(&mut st, user.user_id);
        }
        self.recheck_memberships(&session, &guilds, &epochs).await;
        // The status chosen over REST, read after the user topic is subscribed so that a change made now is
        // not lost; a change that arrived meanwhile wins.
        if let Some(mut stored) = self.inner.dir.stored_presence(user.user_id).await {
            stored.activities = sanitize_activities(&stored.activities);
            self.st().presence.entry(user.user_id).or_insert(stored);
        }
        // VOICE-5: a call that was already running would stay invisible to a session that connects now.
        self.call_announce_running(&session).await;
        // A presence sent at IDENTIFY is announced (as op 3 is); without one, only when it changes what others see.
        self.refresh_presence(user.user_id, announce_forced).await;
        Ok(session)
    }

    /// What happened while `session` was being built reached no session of it yet: leave the guilds the user
    /// was removed from, join those gained, and send a guild that changed again.
    async fn recheck_memberships(&self, session: &Arc<Session>, built: &[GuildId], epochs: &[u64]) {
        let user = session.user;
        let current: HashSet<GuildId> = self
            .inner
            .dir
            .guilds_for_user(user)
            .await
            .into_iter()
            .filter(|g| session.owns_guild(*g))
            .collect();
        for (&guild, &epoch) in built.iter().zip(epochs) {
            if !current.contains(&guild) {
                self.leave_user(user, guild);
                self.voice_member_left(guild, user).await;
                continue;
            }
            if self.st().structure_epoch.get(&guild).copied().unwrap_or(0) == epoch {
                continue;
            }
            // A second GUILD_CREATE reads as a re-join to a bot library (D-646): bots get the channel changes.
            if session.bot {
                self.sync_channels(guild, Some(user)).await;
                continue;
            }
            let body = self.guild_create_body(user, guild).await;
            let sync = self.inner.dir.thread_list_sync(user, guild).await;
            if session.guilds().contains(&guild) {
                session.deliver("GUILD_CREATE", body);
                if let Some(sy) = sync
                    && session.wants("THREAD_LIST_SYNC")
                {
                    session.deliver("THREAD_LIST_SYNC", sy);
                }
            }
        }
        for guild in current {
            if !built.contains(&guild) {
                self.join_user(user, guild).await;
            }
        }
    }

    /// The user object of the account's OWN READY: the directory's object, plus `sr_platform_staff: true` when the
    /// account holds an active staff appointment (D-673). Absent otherwise, and always for a bot. This is the only
    /// place the flag is added: the session keeps the plain object, so no other payload can carry it.
    pub(crate) async fn ready_user(&self, user: &Value, id: UserId, bot: bool) -> Value {
        let mut out = user.clone();
        if !bot
            && self.inner.dir.is_platform_staff(id).await
            && let Some(o) = out.as_object_mut()
        {
            o.insert("sr_platform_staff".to_owned(), Value::Bool(true));
        }
        out
    }

    /// The READY payload: the user, one unavailable stub per guild, the session id and the other sessions of the
    /// user, plus the directory's extras (`create_session` and a resync build it the same way).
    pub(crate) fn ready_body(
        &self,
        user: &Value,
        guilds: &[GuildId],
        session: &Session,
        sessions: Vec<Value>,
        extras: &Value,
    ) -> Value {
        let mut ready = json!({
            "v": 1,
            "user": user,
            "guilds": guilds.iter().map(|g| json!({"id": g, "unavailable": true})).collect::<Vec<_>>(),
            "session_id": session.id,
            "shard": session.shard.map(|(i, n)| json!([i, n])),
            "sessions": sessions,
            "resume_gateway_url": self.inner.cfg.resume_gateway_url,
        });
        if let (Some(r), Some(e)) = (ready.as_object_mut(), extras.as_object()) {
            for (k, v) in e {
                r.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
        ready
    }

    /// GUILD_CREATE body: the directory's payload plus initial `presences` when the
    /// guild is below `large_threshold` (Q53).
    pub(crate) async fn guild_create_body(&self, user: UserId, guild: GuildId) -> Value {
        let mut body = self.inner.dir.guild_payload(user, guild).await;
        let voice_states = self.voice_states_for(user, guild).await;
        let stages: Vec<Value> = self
            .stage_instances_for(user, guild)
            .await
            .iter()
            .map(crate::voice_stage::StageInstance::to_json)
            .collect();
        let sounds = self.inner.dir.soundboard_sounds(guild).await;
        // Voice channel statuses ride on the channel objects, as in Discord.
        let statuses = self.voice_statuses_for(user, guild).await;
        if !statuses.is_empty()
            && let Some(channels) = body.get_mut("channels").and_then(Value::as_array_mut)
        {
            for ch in channels {
                let id = ch.get("id").and_then(Value::as_str).map(str::to_owned);
                let found = statuses
                    .iter()
                    .find(|s| id.as_deref() == Some(s.channel_id.to_string().as_str()));
                if let (Some(s), Some(o)) = (found, ch.as_object_mut()) {
                    o.insert("status".into(), Value::String(s.text.clone()));
                }
            }
        }
        if let Some(obj) = body.as_object_mut() {
            obj.insert("voice_states".into(), Value::Array(voice_states));
            obj.insert("stage_instances".into(), Value::Array(stages));
            obj.insert("soundboard_sounds".into(), Value::Array(sounds));
        }
        // Past the default threshold `members` holds only the viewer (D-1056), so it says nothing about who
        // is online.
        let count = body.get("member_count").and_then(Value::as_u64);
        let listed = body.get("members").and_then(Value::as_array);
        if count.is_some_and(|n| n > LARGE_THRESHOLD_DEFAULT)
            && listed.is_some_and(|m| m.len() <= 1)
        {
            return body;
        }
        let threshold = self.inner.cfg.large_threshold.min(LARGE_THRESHOLD_MAX);
        let members: Vec<UserId> = match body.get("members").and_then(Value::as_array) {
            Some(m) if (m.len() as u64) < threshold => m
                .iter()
                .filter_map(|m| m.pointer("/user/id")?.as_str()?.parse::<u64>().ok())
                .map(UserId::new)
                .collect(),
            _ => return body,
        };
        // A block hides presence both ways, also at connect (SEC-AUD-067, D-601).
        let hidden: HashSet<UserId> = self
            .inner
            .dir
            .blocked_peers(user)
            .await
            .into_iter()
            .collect();
        let presences: Vec<Value> = {
            let st = self.st();
            members
                .into_iter()
                .filter(|u| !hidden.contains(u))
                .filter_map(|u| {
                    let p = Self::effective(&st, u)?;
                    (p.visible_status() != "offline").then(|| presence_body(u, guild, &p))
                })
                .collect()
        };
        if let Some(obj) = body.as_object_mut() {
            obj.insert("presences".into(), Value::Array(presences));
        }
        body
    }

    /// Look up a resumable session for `user`.
    pub(crate) fn find_resumable(&self, id: &str, user: UserId) -> Option<Arc<Session>> {
        let s = self.st().sessions.get(id).cloned()?;
        (s.user == user && !s.is_expired()).then_some(s)
    }

    fn ensure_guild_task(&self, st: &mut State, g: GuildId) {
        if st.guild_tasks.contains_key(&g) {
            return;
        }
        let mut stream = self.inner.bus.subscribe_lagging(Topic::Guild(g));
        let weak: Weak<Inner> = Arc::downgrade(&self.inner);
        st.guild_tasks.insert(
            g,
            tokio::spawn(async move {
                while let Some(item) = stream.next().await {
                    let Some(inner) = weak.upgrade() else { break };
                    match item {
                        Ok(ev) => Gateway { inner }.on_guild_event(g, ev).await,
                        Err(missed) => {
                            let gw = Gateway { inner };
                            gw.on_guild_lag(g, missed);
                            // The resync skips bots and detached sessions: take away what they lost.
                            gw.sync_unrepaired_channels(g).await;
                        }
                    }
                }
            }),
        );
    }

    /// One `Topic::User` subscription per connected user: DM events and self events.
    fn ensure_user_task(&self, st: &mut State, user: UserId) {
        if st.user_tasks.contains_key(&user) {
            return;
        }
        let mut stream = self.inner.bus.subscribe_lagging(Topic::User(user));
        let weak: Weak<Inner> = Arc::downgrade(&self.inner);
        st.user_tasks.insert(
            user,
            tokio::spawn(async move {
                while let Some(item) = stream.next().await {
                    let Some(inner) = weak.upgrade() else { break };
                    match item {
                        Ok(ev) => Gateway { inner }.on_user_event(user, ev).await,
                        Err(missed) => Gateway { inner }.on_user_lag(user, missed),
                    }
                }
            }),
        );
    }

    /// The guild pump fell behind (SEC-AUD-141, D-628): a membership change may be among the lost events, so the
    /// member list is rebuilt. Then (D-646) the sessions of the guild are sent a fresh GUILD_CREATE and an `SR_RESYNC`
    /// marker by the resync worker.
    fn on_guild_lag(&self, guild: GuildId, missed: u64) {
        tracing::warn!(%guild, missed, "guild pump lagged; refreshing the member list");
        self.schedule_list_refresh(guild, true);
        // Then repair what the lost events carried (D-646): a fresh GUILD_CREATE per member, queued and rate capped.
        self.inner.resync.request(crate::resync::Key::Guild(guild));
    }

    /// The user pump fell behind (SEC-AUD-141, D-628): a `SessionsRevoked` or a safety change may be among the
    /// lost events, so every session of the user re-checks its credential and drops its cached age and safety
    /// state. Then (D-646) the resync worker sends each session a fresh READY and its guilds.
    fn on_user_lag(&self, user: UserId, missed: u64) {
        tracing::warn!(%user, missed, "user pump lagged; re-checking the user's sessions");
        for s in self.user_sessions(user) {
            s.send_recheck();
            s.clear_age_cache();
            s.clear_safety_cache();
        }
        // The credential re-check above is queued on each socket first, so a revoked session closes before it is
        // sent anything (D-646).
        self.inner.resync.request(crate::resync::Key::User(user));
    }

    async fn on_guild_event(&self, guild: GuildId, ev: DomainEvent) {
        if crate::lists::changes_snapshot(&ev) {
            self.bump_snapshot_epoch(guild);
        }
        if crate::lists::changes_members(&ev) || matches!(ev, DomainEvent::ChannelCreated { .. }) {
            *self.st().structure_epoch.entry(guild).or_default() += 1;
        }
        self.note_typing(&ev);
        if crate::lists::changes_members(&ev) {
            self.schedule_list_refresh(guild, true);
        }
        self.voice_on_guild_event(guild, &ev).await;
        let access = crate::channel_sync::scope(&ev);
        // Before an edited channel's CHANNEL_UPDATE, so that a member who gained it gets the CHANNEL_CREATE
        // first. Every other event goes out first, so the client has the new roles when the channel arrives.
        let sync_first = matches!(ev, DomainEvent::ChannelUpdated { .. });
        if let Some(only) = access
            && sync_first
        {
            self.sync_channels(guild, only).await;
        }
        if let Some(mut d) = to_dispatch(&ev) {
            // The Discord bridge banner rides on the channel object (BRG-COR-001).
            if matches!(d.name, "CHANNEL_CREATE" | "CHANNEL_UPDATE")
                && let Some(ch) = d.channel
                && d.data.get("sr_bridge").is_none()
                && let Some(state) = self.inner.dir.channel_bridge_state(ch).await
                && let Some(o) = d.data.as_object_mut()
            {
                o.insert("sr_bridge".into(), state);
            }
            // The changed user's own sessions hear about it as a self event.
            if let DomainEvent::UserUpdated { user, .. } = &ev {
                d.audience = Some(self.guild_users(guild, Some(*user)));
            }
            // A block hides typing both ways, as it hides presence (SEC-AUD-257, D-744). One
            // directory call per typing event; an empty answer leaves the audience unset.
            if let DomainEvent::TypingStarted { user, .. } = &ev {
                let hidden = self.inner.dir.blocked_peers(*user).await;
                if !hidden.is_empty() {
                    let mut a = self.guild_users(guild, None);
                    a.retain(|u| !hidden.contains(u));
                    d.audience = Some(a);
                }
            }
            if let DomainEvent::ThreadMembersUpdated { also, .. } = &ev {
                for u in also {
                    self.dispatch_user(*u, d.name, d.data.clone()).await;
                }
            }
            self.dispatch_guild_gated(
                guild,
                d.name,
                d.data,
                d.channel,
                d.audience.as_ref(),
                d.age_channel,
            )
            .await;
        }
        if let Some(only) = access
            && !sync_first
        {
            self.sync_channels(guild, only).await;
        }
    }

    /// Note that something a GUILD_CREATE carries changed: a resync snapshot built before this is stale (D-646).
    pub(crate) fn bump_snapshot_epoch(&self, guild: GuildId) {
        *self.st().snapshot_epoch.entry(guild).or_default() += 1;
    }

    /// Every session subscribed to `guild`.
    pub(crate) fn guild_sessions(&self, guild: GuildId) -> Vec<Arc<Session>> {
        let st = self.st();
        st.by_guild
            .get(&guild)
            .into_iter()
            .flatten()
            .filter_map(|id| st.sessions.get(id).cloned())
            .collect()
    }

    /// Users with a session in `guild`, optionally without `except`.
    fn guild_users(&self, guild: GuildId, except: Option<UserId>) -> HashSet<UserId> {
        let st = self.st();
        st.by_guild
            .get(&guild)
            .into_iter()
            .flatten()
            .filter_map(|id| st.sessions.get(id))
            .map(|s| s.user)
            .filter(|u| Some(*u) != except)
            .collect()
    }

    async fn on_user_event(&self, user: UserId, ev: DomainEvent) {
        self.note_typing(&ev);
        // SEC-AUD-002: some of the user's sessions were revoked (logout, logout-all, password change,
        // staff action). Every socket of the user re-checks its credential now; a revoked one closes
        // with 4004, the others carry on. Other users' sockets are untouched.
        if let DomainEvent::SessionsRevoked { .. } = &ev {
            for s in self.user_sessions(user) {
                s.send_recheck();
            }
            return;
        }
        // D-1102: a timeout or case freeze was just imposed.
        if let DomainEvent::CallRestricted { .. } = &ev {
            self.voice_end_restricted(user).await;
            return;
        }
        if let DomainEvent::PresenceChanged {
            user: changed,
            status,
            custom_status,
        } = &ev
        {
            let update = PresenceUpdate {
                status: status.clone(),
                activities: custom_status.iter().cloned().collect(),
                ..PresenceUpdate::default()
            };
            self.set_presence(*changed, update).await;
            return;
        }
        if let DomainEvent::UserScoped { name, payload, .. } = &ev {
            if name == "SR_USER_UPDATE" {
                for s in self.user_sessions(user) {
                    s.clear_age_cache();
                    s.clear_safety_cache();
                }
            } else if name.starts_with("RELATIONSHIP_") {
                for s in self.user_sessions(user) {
                    s.clear_safety_cache();
                }
            }
            self.dispatch_user(user, name, payload.clone()).await;
            // A group DM the user was removed from (or left): out of its call too (SEC-AUD-GDM).
            if name == "CHANNEL_DELETE"
                && payload.get("guild_id").is_none_or(Value::is_null)
                && let Some(channel) = payload
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<u64>().ok())
            {
                self.call_recipient_removed(user, ChannelId::new(channel))
                    .await;
            }
            return;
        }
        if let Some(d) = to_dispatch(&ev) {
            self.dispatch_user(user, d.name, d.data).await;
        }
    }

    /// Typing is recorded from the bus event, so REST and gateway paths converge.
    fn note_typing(&self, ev: &DomainEvent) {
        if let DomainEvent::TypingStarted { channel, user, .. } = ev {
            self.st().typing.insert((*channel, *user), Instant::now());
        }
    }

    fn drop_guild_if_empty(st: &mut State, g: GuildId) {
        if st.by_guild.get(&g).is_some_and(HashSet::is_empty) {
            st.by_guild.remove(&g);
            st.snapshot_epoch.remove(&g);
            st.structure_epoch.remove(&g);
            if let Some(h) = st.guild_tasks.remove(&g) {
                h.abort();
            }
        }
    }

    pub(crate) fn user_sessions(&self, user: UserId) -> Vec<Arc<Session>> {
        self.st()
            .sessions
            .values()
            .filter(|s| s.user == user)
            .cloned()
            .collect()
    }

    /// Take a session out of every registry.
    fn remove_locked(st: &mut State, s: &Session) {
        st.sessions.remove(&s.id);
        Self::drop_list_subs(st, &s.id, None);
        for g in s.guilds() {
            if let Some(set) = st.by_guild.get_mut(&g) {
                set.remove(&s.id);
            }
            Self::drop_guild_if_empty(st, g);
        }
        st.session_presence.remove(&s.id);
        if !st.sessions.values().any(|o| o.user == s.user) {
            st.presence.remove(&s.user);
            if let Some(h) = st.user_tasks.remove(&s.user) {
                h.abort();
            }
        }
    }

    /// Remove a session and update presence; used by expiry.
    async fn remove_session(&self, s: &Arc<Session>) {
        Self::remove_locked(&mut self.st(), s);
        // Expiry only follows a detach, so the user was already marked offline.
        self.refresh_presence(s.user, false).await;
    }

    /// Drop sessions whose resume window elapsed and prune typing state.
    pub async fn sweep(&self) {
        let expired: Vec<_> = self
            .st()
            .sessions
            .values()
            .filter(|s| s.is_expired())
            .cloned()
            .collect();
        for s in expired {
            self.remove_session(&s).await;
        }
        self.voice_sweep().await;
        let ttl = self.inner.cfg.typing_ttl;
        let now = Instant::now();
        let mut st = self.st();
        st.typing.retain(|_, at| now.duration_since(*at) <= ttl);
        st.identifies.retain(|_, at| {
            at.back()
                .is_some_and(|last| now.duration_since(*last) < IDENTIFY_WINDOW)
        });
    }

    /// Ask every live client to reconnect (op 7). Sessions stay resumable.
    pub fn request_reconnect(&self) {
        let all: Vec<_> = self.st().sessions.values().cloned().collect();
        for s in all {
            s.send_reconnect();
        }
    }

    // ---- fan-out ----------------------------------------------------------

    /// Deliver to every session subscribed to `guild` that passes the intent
    /// check and, when `channel` is set, may view that channel.
    pub(crate) async fn dispatch_guild(
        &self,
        guild: GuildId,
        name: &str,
        data: Value,
        channel: Option<ChannelId>,
        audience: Option<&HashSet<UserId>>,
    ) {
        // The voice, stage and sound dispatches change what a GUILD_CREATE carries too (D-646).
        self.bump_snapshot_epoch(guild);
        self.dispatch_guild_gated(guild, name, data, channel, audience, None)
            .await;
    }

    /// [`Self::dispatch_guild`] with a channel that only decides the 18+ gate.
    pub(crate) async fn dispatch_guild_gated(
        &self,
        guild: GuildId,
        name: &str,
        data: Value,
        channel: Option<ChannelId>,
        audience: Option<&HashSet<UserId>>,
        age_channel: Option<ChannelId>,
    ) {
        let targets: Vec<Arc<Session>> = {
            let st = self.st();
            st.by_guild
                .get(&guild)
                .into_iter()
                .flatten()
                .filter_map(|id| st.sessions.get(id).cloned())
                .filter(|s| s.wants(name))
                .filter(|s| audience.is_none_or(|a| a.contains(&s.user)))
                .collect()
        };
        let needs = required_guild_permission(name);
        let users: HashSet<UserId> = targets.iter().map(|s| s.user).collect();
        // One directory call for the whole audience, not one per recipient (RDY-PERF-002).
        let allowed: HashSet<UserId> = if channel.is_none() && needs.is_none() {
            users
        } else {
            let users: Vec<UserId> = users.into_iter().collect();
            self.inner
                .dir
                .dispatch_audience(guild, channel, needs, &users)
                .await
        };
        let gate = match channel.or(age_channel) {
            Some(ch) if age_gated(name) => self.inner.dir.channel_age_restricted(ch).await,
            _ => false,
        };
        for s in targets {
            if !allowed.contains(&s.user) {
                continue;
            }
            if gate && !self.session_age_confirmed(&s).await {
                continue;
            }
            self.deliver_filtered(&s, name, &data, gate).await;
        }
    }

    /// [`deliver_to`] after the viewer's sensitive-media settings (D-230): the same
    /// `sr_chat::sensitive` function the REST decorators call. `restricted`: the channel is
    /// age-restricted.
    async fn deliver_filtered(&self, s: &Session, name: &str, data: &Value, restricted: bool) {
        // PAR-FU-002: the likely-spam flag is the recipient's view; the author's sessions get the payload without it.
        let masked;
        let data = if matches!(name, "MESSAGE_CREATE" | "MESSAGE_UPDATE")
            && data
                .get("flags")
                .and_then(Value::as_u64)
                .is_some_and(|f| f & u64::from(sr_chat::message_flags::LIKELY_SPAM) != 0)
            && data
                .pointer("/author/id")
                .and_then(Value::as_str)
                .and_then(|a| a.parse::<u64>().ok())
                == Some(s.user.get())
        {
            let mut v = data.clone();
            if let Some(f) = v.get("flags").and_then(Value::as_u64) {
                v["flags"] = Value::from(f & !u64::from(sr_chat::message_flags::LIKELY_SPAM));
            }
            masked = v;
            &masked
        } else {
            data
        };
        let has_files = matches!(name, "MESSAGE_CREATE" | "MESSAGE_UPDATE")
            && data
                .get("attachments")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
        if !has_files {
            return deliver_to(s, name, data);
        }
        let view = match s.safety_cached() {
            Some(v) => v,
            None => {
                let looked = self.inner.dir.sensitive_view(s.user).await;
                s.set_safety_cached(looked)
            }
        };
        let Some((prefs, friends)) = view.as_ref() else {
            return deliver_to(s, name, data);
        };
        let author = data
            .pointer("/author/id")
            .and_then(Value::as_str)
            .and_then(|a| a.parse::<u64>().ok())
            .map(UserId::new);
        let bot = data
            .pointer("/author/bot")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let relation = match author {
            Some(a) if a == s.user => sr_chat::sensitive::Relation::Exempt,
            _ if bot => sr_chat::sensitive::Relation::Exempt,
            Some(a) if friends.contains(&a) => sr_chat::sensitive::Relation::Friend,
            _ => sr_chat::sensitive::Relation::Other,
        };
        let ctx = sr_chat::sensitive::ChannelCtx {
            dm: data.get("guild_id").is_none_or(Value::is_null),
            age_restricted: restricted,
        };
        let mut v = data.clone();
        if sr_chat::sensitive::apply_to_message(prefs, relation, &ctx, &mut v) {
            deliver_to(s, name, &v);
        } else {
            deliver_to(s, name, data);
        }
    }

    /// The session age-gate answer, looked up once and cached until `SR_USER_UPDATE`.
    async fn session_age_confirmed(&self, s: &Session) -> bool {
        if let Some(v) = s.age_cached() {
            return v;
        }
        let v = self.inner.dir.age_confirmed(s.user).await;
        s.set_age_cached(v);
        v
    }

    /// Deliver to every session of `user` (DM and self events; no guild check).
    pub(crate) async fn dispatch_user(&self, user: UserId, name: &str, data: Value) {
        for s in self.user_sessions(user) {
            if s.wants(name) && s.owns_user_event(&data) {
                self.deliver_filtered(&s, name, &data, false).await;
            }
        }
    }

    /// Deliver to every session (`SR_FEATURE_UPDATE` and the like).
    pub(crate) fn dispatch_all(&self, name: &str, data: &Value) {
        let sessions: Vec<Arc<Session>> = self.st().sessions.values().cloned().collect();
        for s in sessions {
            if s.wants(name) {
                deliver_to(&s, name, data);
            }
        }
    }

    /// Bring every connected session's guild set back in line with the directory after the platform pump missed
    /// events (SEC-AUD-124, D-620): leave the guilds the user no longer belongs to (GUILD_DELETE, voice leave), join
    /// the ones they gained. Runs on the pump task, so it is ordered with later events.
    pub(crate) async fn reconcile_memberships(&self) {
        let mut held: HashMap<UserId, HashSet<GuildId>> = HashMap::new();
        for s in self.st().sessions.values() {
            held.entry(s.user).or_default().extend(s.guilds());
        }
        for (user, have) in held {
            let want: HashSet<GuildId> = self
                .inner
                .dir
                .guilds_for_user(user)
                .await
                .into_iter()
                .collect();
            for &guild in have.difference(&want) {
                self.leave_user(user, guild);
                self.voice_member_left(guild, user).await;
            }
            for &guild in want.difference(&have) {
                self.join_user(user, guild).await;
            }
        }
    }

    /// Guild lifecycle events from the platform topic.
    async fn handle_platform(&self, ev: DomainEvent) {
        match ev {
            DomainEvent::GuildCreated { guild, owner: user }
            | DomainEvent::MemberJoined { guild, user, .. } => self.join_user(user, guild).await,
            DomainEvent::MemberLeft { guild, user } => {
                self.leave_user(user, guild);
                self.voice_member_left(guild, user).await;
            }
            DomainEvent::GuildDeleted { guild } => {
                self.drop_guild(guild);
                self.voice_guild_deleted(guild).await;
            }
            DomainEvent::PlatformBroadcast { name, payload } => {
                self.dispatch_all(&name, &payload);
            }
            DomainEvent::StaffAlert { kind, detail } => {
                let body = json!({ "kind": kind.as_str(), "detail": detail });
                for user in self.inner.dir.staff_users().await {
                    self.dispatch_user(user, "SR_STAFF_ALERT", body.clone())
                        .await;
                }
            }
            _ => {}
        }
    }

    async fn join_user(&self, user: UserId, guild: GuildId) {
        let sessions = self.user_sessions(user);
        if sessions.is_empty() {
            return;
        }
        let payload = self.guild_create_body(user, guild).await;
        let sync = self.inner.dir.thread_list_sync(user, guild).await;
        let mut st = self.st();
        for s in sessions {
            if s.owns_guild(guild) && s.add_guild(guild) {
                s.deliver("GUILD_CREATE", payload.clone());
                if let Some(sy) = &sync
                    && s.wants("THREAD_LIST_SYNC")
                {
                    s.deliver("THREAD_LIST_SYNC", sy.clone());
                }
                st.by_guild.entry(guild).or_default().insert(s.id.clone());
            }
        }
        if st.by_guild.contains_key(&guild) {
            self.ensure_guild_task(&mut st, guild);
        }
    }

    fn leave_user(&self, user: UserId, guild: GuildId) {
        let sessions = self.user_sessions(user);
        let mut st = self.st();
        for s in sessions {
            if s.remove_guild(guild) {
                s.deliver("GUILD_DELETE", json!({ "id": guild }));
                Self::drop_list_subs(&mut st, &s.id, Some(guild));
                if let Some(set) = st.by_guild.get_mut(&guild) {
                    set.remove(&s.id);
                }
            }
        }
        Self::drop_guild_if_empty(&mut st, guild);
    }

    fn drop_guild(&self, guild: GuildId) {
        let mut st = self.st();
        let ids = st.by_guild.remove(&guild).unwrap_or_default();
        st.snapshot_epoch.remove(&guild);
        st.structure_epoch.remove(&guild);
        st.lists.retain(|k, _| k.0 != guild);
        for id in ids {
            if let Some(s) = st.sessions.get(&id) {
                s.remove_guild(guild);
                s.deliver("GUILD_DELETE", json!({ "id": guild }));
            }
        }
        if let Some(h) = st.guild_tasks.remove(&guild) {
            h.abort();
        }
    }

    // ---- presence & typing (memory only) -----------------------------------

    /// What other users see for `user`: `None` without any live or resumable session,
    /// `offline` without an attached socket, otherwise the chosen status.
    /// Whether `user` has an attached session that is not idle (D-191). Web Push is held
    /// back while this is true. A session that never reported counts as active; one idle
    /// session does not make the user idle while another is active.
    pub fn has_active_session(&self, user: UserId) -> bool {
        let st = self.st();
        st.sessions
            .values()
            .filter(|s| s.user == user && s.is_attached())
            .any(|s| {
                st.session_presence
                    .get(&s.id)
                    .and_then(|sp| sp.update.as_ref())
                    .is_none_or(|u| !(u.afk || u.status == "idle"))
            })
    }

    pub fn presence(&self, user: UserId) -> Option<PresenceUpdate> {
        Self::effective(&self.st(), user)
    }

    /// API entry point (`PATCH /users/@me/presence`): store the user's chosen status and
    /// custom status and broadcast the merged presence while online.
    pub async fn set_presence(&self, user: UserId, mut update: PresenceUpdate) {
        update.activities = sanitize_activities(&update.activities);
        self.st().presence.insert(user, update);
        self.refresh_presence(user, true).await;
    }

    /// Op 3 / IDENTIFY: record what one session reports (status, `afk`, activities) and
    /// broadcast the presence merged over all of the user's sessions.
    pub(crate) async fn set_session_presence(&self, session: &Session, update: PresenceUpdate) {
        {
            let mut st = self.st();
            let platform = st
                .session_presence
                .get(&session.id)
                .map_or("web", |sp| sp.platform);
            Self::record_session_presence(&mut st, session, platform, Some(update));
        }
        self.refresh_presence(session.user, true).await;
    }

    /// Store what one session reports: its platform, and its presence when it has sent one.
    fn record_session_presence(
        st: &mut State,
        session: &Session,
        platform: &'static str,
        update: Option<PresenceUpdate>,
    ) {
        let Some(mut update) = update else {
            st.session_presence
                .entry(session.id.clone())
                .or_insert(SessionPresence {
                    platform,
                    update: None,
                    order: 0,
                })
                .platform = platform;
            return;
        };
        update.activities = sanitize_activities(&update.activities);
        st.presence_seq += 1;
        let order = st.presence_seq;
        let entry = st
            .session_presence
            .entry(session.id.clone())
            .or_insert(SessionPresence {
                platform,
                update: None,
                order,
            });
        entry.platform = platform;
        entry.update = Some(update);
        entry.order = order;
    }

    pub(crate) fn effective(st: &State, user: UserId) -> Option<PresenceUpdate> {
        if !st.sessions.values().any(|s| s.user == user) {
            return None;
        }
        Some(if st.online.contains(&user) {
            // The merge rules (open question 119, LNG-PRF-015) are in `presence::merge`.
            let reports: Vec<Report<'_>> = st
                .sessions
                .values()
                .filter(|s| s.user == user && s.is_attached())
                .map(|s| match st.session_presence.get(&s.id) {
                    Some(sp) => Report {
                        platform: sp.platform,
                        update: sp.update.as_ref(),
                        order: sp.order,
                    },
                    None => Report {
                        platform: "web",
                        update: None,
                        order: 0,
                    },
                })
                .collect();
            if reports.is_empty() {
                PresenceUpdate::offline()
            } else {
                presence_merge(st.presence.get(&user), &reports)
            }
        } else {
            PresenceUpdate::offline()
        })
    }

    /// Recompute whether `user` has an attached socket and broadcast the effective
    /// presence on a transition (or always when `force`). Offline is immediate when
    /// the last socket closes; the resume buffer does not keep the user online.
    pub(crate) async fn refresh_presence(&self, user: UserId, force: bool) {
        let (changed, update, guilds, online) = {
            let mut st = self.st();
            // A forced refresh is also an announcement: remember what was sent.
            let announce = |st: &mut State, u: Option<&PresenceUpdate>| match u {
                Some(u) => {
                    st.last_presence.insert(user, u.clone());
                }
                None => {
                    st.last_presence.remove(&user);
                }
            };
            let online = st
                .sessions
                .values()
                .any(|s| s.user == user && s.is_attached());
            let was = st.online.contains(&user);
            if online {
                st.online.insert(user);
            } else {
                st.online.remove(&user);
            }
            let guilds: HashSet<GuildId> = st
                .sessions
                .values()
                .filter(|s| s.user == user)
                .flat_map(|s| s.guilds())
                .collect();
            let update = Self::effective(&st, user);
            // Another session closing or changing can alter the merged presence without
            // changing whether the user is online: announce when it differs.
            let differs = st.last_presence.get(&user) != update.as_ref();
            if online && !force && differs {
                announce(&mut st, update.as_ref());
                (true, update, guilds, online)
            } else {
                if online && (force || online != was) {
                    announce(&mut st, update.as_ref());
                } else if !online {
                    announce(&mut st, None);
                }
                (online != was, update, guilds, online)
            }
        };
        let went_offline = changed && !online;
        let Some(update) = update else {
            if went_offline {
                self.inner.dir.user_offline(user).await;
            }
            return;
        };
        if changed || force {
            self.notify_friends(user, &update, &guilds).await;
            let hidden: HashSet<UserId> = self
                .inner
                .dir
                .blocked_peers(user)
                .await
                .into_iter()
                .collect();
            for g in guilds {
                self.schedule_list_refresh(g, false);
                self.dispatch_guild(
                    g,
                    "PRESENCE_UPDATE",
                    presence_body(user, g, &update),
                    None,
                    // A block hides presence both ways (SEC-AUD-011).
                    (!hidden.is_empty())
                        .then(|| {
                            let mut a = self.guild_users(g, None);
                            a.retain(|u| !hidden.contains(u));
                            a
                        })
                        .as_ref(),
                )
                .await;
            }
        }
        if went_offline {
            self.inner.dir.user_offline(user).await;
        }
    }

    /// `PRESENCE_UPDATE` to the user's friends. Friends who already hear about the
    /// user through one of `guilds` are skipped so nobody gets it twice.
    async fn notify_friends(
        &self,
        user: UserId,
        update: &PresenceUpdate,
        guilds: &HashSet<GuildId>,
    ) {
        let friends = self.inner.dir.friends_of(user).await;
        if friends.is_empty() {
            return;
        }
        let via_guild: HashSet<UserId> = guilds
            .iter()
            .flat_map(|g| self.guild_users(*g, Some(user)))
            .collect();
        let users: Vec<UserId> = friends
            .into_iter()
            .filter(|f| !via_guild.contains(f))
            .collect();
        if users.is_empty() {
            return;
        }
        let ev = DomainEvent::UserScoped {
            users: users.clone(),
            name: "PRESENCE_UPDATE".into(),
            payload: friend_presence_body(user, update),
        };
        for f in users {
            // Best effort: a failed publish only delays a presence dot.
            let _ = self.inner.bus.publish(Topic::User(f), ev.clone()).await;
        }
    }

    /// The socket of `session` closed (or was taken over). Marks the user offline
    /// when it was their last attached socket.
    pub(crate) async fn session_detached(&self, session: &Session) {
        self.refresh_presence(session.user, false).await;
    }

    /// Users currently typing in `channel` (TTL not yet elapsed).
    pub fn typing_users(&self, channel: ChannelId) -> Vec<UserId> {
        let ttl = self.inner.cfg.typing_ttl;
        let now = Instant::now();
        self.st()
            .typing
            .iter()
            .filter(|((c, _), at)| *c == channel && now.duration_since(**at) <= ttl)
            .map(|((_, u), _)| *u)
            .collect()
    }
}

/// One entry of READY's `sessions` array.
pub(crate) fn session_entry(s: &Session) -> Value {
    let active = s.is_attached();
    json!({
        "session_id": s.id,
        "status": if active { "online" } else { "offline" },
        "active": active,
    })
}

/// `PRESENCE_UPDATE` body for friends, who see it outside any guild.
pub(crate) fn friend_presence_body(user: UserId, p: &PresenceUpdate) -> Value {
    json!({
        "user": { "id": user },
        "status": p.visible_status(), "activities": p.visible_activities(),
        "client_status": client_status_of(p),
    })
}

/// `client_status` as other users see it: invisible users show no platform at all.
fn client_status_of(p: &PresenceUpdate) -> Value {
    if p.visible_status() == "offline" || p.client_status.is_null() {
        json!({})
    } else {
        p.client_status.clone()
    }
}

fn presence_body(user: UserId, guild: GuildId, p: &PresenceUpdate) -> Value {
    json!({
        "user": { "id": user }, "guild_id": guild,
        "status": p.visible_status(), "activities": p.visible_activities(),
        "client_status": client_status_of(p),
    })
}
