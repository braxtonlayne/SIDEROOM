//! Postgres-backed [`Authenticator`] and [`GuildDirectory`] for the gateway.

use async_trait::async_trait;
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use sr_api::routes::guilds::dto::{ChannelObject, GuildObject, MemberObject, iso8601};
use sr_api::routes::social::model::DmChannelObject;
use sr_auth::{repo::SessionRepository, session::SessionPolicy, session::SessionToken};
use sr_chat::domain::ChannelType;
use sr_chat::repo::UserLookup;
use sr_chat::{
    repo::{ChannelRepository, GuildRepository},
    social::{
        dm::{RequestReason, RequestState},
        relationships::RelationshipKind,
        repo::{DmRepository, ReadStateRepository, RelationshipRepository},
    },
    threads::access::guild_channel_permissions,
    threads::repo::ThreadRepository,
};
use sr_core::{ChannelId, Clock, GuildId, Permissions, UserId};
use sr_db::{auth_repo::PgAuthRepo, chat_repo::PgChatRepo, social_repo::PgSocialRepo};
use sr_events::DomainEvent;
use sr_gateway::{
    AuthError, AuthedUser, Authenticator, ChannelView, ChannelViews, GuildDirectory,
    LARGE_THRESHOLD_DEFAULT, PresenceUpdate, VoiceChannelInfo, VoiceChannelKind, VoiceGuildInfo,
    VoiceLimits,
};
use std::sync::Arc;

type BuildResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Users per thread membership query: one role edit may ask about every connected member of a big guild.
const MEMBERSHIP_CHUNK: usize = 10_000;

/// The GUILD_CREATE-only fields of Discord's guild object that SIDE ROOM has no own value for, set
/// only when absent. Typed libraries require them (serenity 0.12's `Guild` fails to decode
/// without `premium_tier`, `nsfw_level`, `joined_at`, `large`, `member_count`, ...) and then
/// drop the whole event. Boosts do not exist (tier 0, no progress bar); the guild's NSFW level is
/// "default"; scheduled events are fetched over REST (`GET /guilds/{id}/scheduled-events`).
fn fill_guild_create_fields(
    obj: &mut serde_json::Map<String, Value>,
    member_count: u64,
    joined_at: Option<String>,
) {
    let large = member_count > LARGE_THRESHOLD_DEFAULT;
    for (k, v) in [
        ("premium_tier", json!(0)),
        ("premium_subscription_count", json!(0)),
        ("premium_progress_bar_enabled", json!(false)),
        ("nsfw_level", json!(0)),
        ("emojis", json!([])),
        ("stickers", json!([])),
        ("guild_scheduled_events", json!([])),
        ("member_count", json!(member_count)),
        ("large", json!(large)),
        ("unavailable", json!(false)),
        ("joined_at", joined_at.map_or(Value::Null, Value::String)),
    ] {
        obj.entry(k).or_insert(v);
    }
}

/// Which of a guild's channels (threads not included) `member` may see (D-1056): `listed`, what
/// `GUILD_CREATE` carries, and `viewable`, those they hold `VIEW_CHANNEL` on. A category is listed when one of
/// its channels is visible, or when the member can view it and manages channels there.
fn visible_channels(
    guild: &sr_chat::domain::Guild,
    member: &sr_chat::domain::Member,
    roles: &[sr_chat::domain::Role],
    channels: &[sr_chat::domain::Channel],
    overwrites: &std::collections::HashMap<ChannelId, Vec<sr_core::permissions::Overwrite>>,
    now_ms: i64,
) -> (
    std::collections::HashSet<ChannelId>,
    std::collections::HashSet<ChannelId>,
) {
    let perms: Vec<(&sr_chat::domain::Channel, Permissions)> = channels
        .iter()
        .map(|c| {
            let own = overwrites.get(&c.id).map_or(&[][..], Vec::as_slice);
            let p = sr_chat::threads::access::permissions_with_overwrites(
                guild, member, roles, c, own, false, now_ms,
            );
            (c, p)
        })
        .collect();
    let viewable: std::collections::HashSet<ChannelId> = perms
        .iter()
        .filter(|(_, p)| p.contains(Permissions::VIEW_CHANNEL))
        .map(|(c, _)| c.id)
        .collect();
    let parents: std::collections::HashSet<ChannelId> = perms
        .iter()
        .filter(|(c, _)| c.kind != ChannelType::Category && viewable.contains(&c.id))
        .filter_map(|(c, _)| c.parent_id)
        .collect();
    let listed = perms
        .iter()
        .filter(|(c, p)| {
            if c.kind == ChannelType::Category {
                parents.contains(&c.id)
                    || p.contains(Permissions::VIEW_CHANNEL | Permissions::MANAGE_CHANNELS)
            } else {
                viewable.contains(&c.id)
            }
        })
        .map(|(c, _)| c.id)
        .collect();
    (listed, viewable)
}

/// Resolves a gateway token or `sr_session` cookie to a user. A token with dots in it is a bot
/// token (`base64url(id).base64url(issued).base64url(secret)`, open question 56): it is checked
/// against the application store, which also decides the privileged intents it may use.
pub struct PgAuthenticator {
    auth: PgAuthRepo,
    pool: PgPool,
    clock: Arc<dyn Clock>,
    apps: Option<Arc<sr_apps::AppsService>>,
}

impl PgAuthenticator {
    pub fn new(auth: PgAuthRepo, pool: PgPool, clock: Arc<dyn Clock>) -> Self {
        Self {
            auth,
            pool,
            clock,
            apps: None,
        }
    }

    /// Accept bot tokens (without it every bot IDENTIFY is refused).
    pub fn with_apps(mut self, apps: Arc<sr_apps::AppsService>) -> Self {
        self.apps = Some(apps);
        self
    }

    async fn resolve_bot(&self, token: &str) -> Result<AuthedUser, AuthError> {
        let apps = self.apps.as_ref().ok_or(AuthError::Invalid)?;
        let bot = apps
            .gateway_bot(token)
            .await
            .map_err(unavailable)?
            .ok_or(AuthError::Invalid)?;
        let row = sqlx::query(
            "SELECT username::text AS username, display_name, avatar_key FROM accounts \n             WHERE id = $1 AND state = 'active' AND is_bot",
        )
        .bind(bot.user_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(unavailable)?
        .ok_or(AuthError::Invalid)?;
        let user_id = UserId::new(bot.user_id as u64);
        Ok(AuthedUser {
            user_id,
            bot: true,
            allowed_privileged_intents: bot.allowed_intents,
            user: json!({
                "id": user_id.to_string(),
                "username": row.try_get::<String, _>("username").map_err(unavailable)?,
                "global_name": row.try_get::<Option<String>, _>("display_name").map_err(unavailable)?,
                "avatar": row.try_get::<Option<String>, _>("avatar_key").map_err(unavailable)?,
                "discriminator": "0",
                "bot": true,
            }),
        })
    }

    async fn resolve(&self, token: &SessionToken) -> Result<AuthedUser, AuthError> {
        let rec = self
            .auth
            .find_by_hash(&token.hash())
            .await
            .map_err(unavailable)?
            .ok_or(AuthError::Invalid)?;
        let now = self.clock.now_unix_ms().div_euclid(1000);
        if !SessionPolicy::is_valid(rec.expires_at, now) {
            return Err(AuthError::Invalid);
        }
        let row = sqlx::query(
            "SELECT username::text AS username, display_name FROM accounts \
             WHERE id = $1 AND state = 'active'",
        )
        .bind(rec.user_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(unavailable)?
        .ok_or(AuthError::Invalid)?;
        let username: String = row.try_get("username").map_err(unavailable)?;
        let display: Option<String> = row.try_get("display_name").map_err(unavailable)?;
        let user_id = UserId::new(rec.user_id as u64);
        Ok(AuthedUser {
            user_id,
            bot: false,
            allowed_privileged_intents: 0,
            user: json!({
                "id": user_id.to_string(),
                "username": username,
                "global_name": display,
                "bot": false,
            }),
        })
    }
}

fn unavailable(e: impl std::fmt::Display) -> AuthError {
    AuthError::Unavailable(e.to_string())
}

#[async_trait]
impl Authenticator for PgAuthenticator {
    async fn authenticate(&self, token: &str) -> Result<AuthedUser, AuthError> {
        // Libraries send the bare token; tolerate the REST header form too.
        let token = token.strip_prefix("Bot ").unwrap_or(token);
        if token.contains('.') {
            return self.resolve_bot(token).await;
        }
        let token = SessionToken::parse(token).ok_or(AuthError::Invalid)?;
        self.resolve(&token).await
    }

    async fn authenticate_session_cookie(&self, cookie: &str) -> Result<AuthedUser, AuthError> {
        let token = SessionToken::parse(cookie).ok_or(AuthError::Invalid)?;
        self.resolve(&token).await
    }
}

/// Guild membership, channel visibility and READY/GUILD_CREATE bodies from Postgres.
/// Visibility is decided by `sr_chat::perms::channel_permissions` (owner/admin bypass,
/// role and member overwrites, `VIEW_CHANNEL`).
pub struct PgGuildDirectory {
    pool: PgPool,
    chat: PgChatRepo,
    social: PgSocialRepo,
    clock: Arc<dyn Clock>,
    apps: Option<Arc<sr_apps::AppsService>>,
    offline: Option<Arc<TemporaryMembers>>,
    entitlements: Option<Arc<dyn sr_payments::entitlements::Entitlements>>,
    staff: Option<StaffSlot>,
}

/// Whether an account holds an active staff appointment right now: the question READY asks once per
/// session (D-673). A trait so the gateway side never names the admin crate.
#[async_trait]
pub trait StaffStanding: Send + Sync {
    async fn is_staff(&self, user: UserId) -> bool;
}

/// The same resolve the admin API and the staff file gate use (`AdminService::resolve`, no cache). A lookup
/// error is "no": the flag only shows a menu entry, and the admin API stays the boundary.
#[async_trait]
impl StaffStanding for sr_admin::AdminService {
    async fn is_staff(&self, user: UserId) -> bool {
        let Ok(id) = i64::try_from(user.get()) else {
            return false;
        };
        match self.resolve(id, None).await {
            Ok(_) => true,
            Err(sr_admin::AdminError::NotStaff) => false,
            Err(e) => {
                tracing::error!(error = %e, "READY: staff lookup failed; no staff flag");
                false
            }
        }
    }
}

/// The staff source, attached late: the gateway is built before the admin service.
pub type StaffSlot = Arc<std::sync::OnceLock<Arc<dyn StaffStanding>>>;

impl PgGuildDirectory {
    pub fn new(pool: PgPool, clock: Arc<dyn Clock>) -> Self {
        Self {
            chat: PgChatRepo::new(pool.clone()),
            social: PgSocialRepo::new(pool.clone()),
            pool,
            clock,
            apps: None,
            offline: None,
            entitlements: None,
            staff: None,
        }
    }

    /// Where READY learns that the account is platform staff (D-673). Without it nobody gets the flag.
    pub fn with_staff(mut self, staff: StaffSlot) -> Self {
        self.staff = Some(staff);
        self
    }

    /// Drop temporary memberships when a user goes offline (LNG-INV-005).
    pub fn with_temporary_members(mut self, hook: Arc<TemporaryMembers>) -> Self {
        self.offline = Some(hook);
        self
    }

    /// Server levels and Patron status for the voice allowance (D-050..D-052). Without it
    /// everyone gets the free tier.
    pub fn with_entitlements(
        mut self,
        entitlements: Arc<dyn sr_payments::entitlements::Entitlements>,
    ) -> Self {
        self.entitlements = Some(entitlements);
        self
    }

    /// Lets READY describe a bot's application (`application: {id, flags}`).
    pub fn with_apps(mut self, apps: Arc<sr_apps::AppsService>) -> Self {
        self.apps = Some(apps);
        self
    }

    /// Bridged channels of a server and their direction (`bridge_channel_maps`, BRG-COR-001).
    async fn bridge_directions(
        &self,
        guild: GuildId,
    ) -> BuildResult<std::collections::HashMap<i64, Value>> {
        let rows: Vec<(i64, String, String)> = sqlx::query_as(
            "SELECT m.channel_id, m.direction, b.mode FROM bridge_channel_maps m \
             JOIN bridges b ON b.guild_id = m.guild_id WHERE m.guild_id = $1",
        )
        .bind(guild.get() as i64)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(c, d, m)| (c, json!({ "direction": d, "mode": m })))
            .collect())
    }

    /// GUILD_CREATE body: guild object, the `channels` and `threads` the viewer can see (D-1056), `roles`,
    /// and `members`: all of them when the guild is at most the default large threshold, else the viewer
    /// alone. The hub adds `presences` for guilds small enough to carry them.
    async fn build_guild_create(&self, user: UserId, guild: GuildId) -> BuildResult<Value> {
        let Some(g) = self.chat.get_guild(guild).await? else {
            return Ok(json!({ "id": guild, "unavailable": true }));
        };
        let roles = self.chat.list_roles(guild).await?;
        // Every channel's overwrites in one query (RDY-PERF-002).
        let list = self.chat.list_guild_channels(guild).await?;
        let ids: Vec<ChannelId> = list.iter().map(|c| c.id).collect();
        let mut overwrites = self.chat.get_overwrites_of(&ids).await?;
        // The viewer's own row, read once for what they can see and `joined_at` (RDY-PERF-002).
        let me = self.chat.get_member(guild, user).await?;
        // D-1056: a channel the viewer cannot see is not sent at all. Without a member row, none is.
        let listed = me.as_ref().map(|m| {
            let now = self.clock.now_unix_ms();
            visible_channels(&g, m, &roles, &list, &overwrites, now).0
        });
        let channels: Vec<ChannelObject> = list
            .iter()
            .filter(|c| listed.as_ref().is_some_and(|l| l.contains(&c.id)))
            .map(|c| ChannelObject::new(c, &overwrites.remove(&c.id).unwrap_or_default()))
            .collect();
        let mut body = serde_json::to_value(GuildObject::new(
            &g,
            Some(roles.as_slice()),
            Some(channels.as_slice()),
        ))?;
        // The Discord bridge state of each bridged channel (BRG-COR-001), as on `GET /guilds/{id}/channels`. A map
        // exists only while the module and the operator's switch are on: switching either off tears the maps down.
        let bridged = self.bridge_directions(guild).await?;
        if !bridged.is_empty()
            && let Some(list) = body.get_mut("channels").and_then(Value::as_array_mut)
        {
            for ch in list {
                let id = ch
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<i64>().ok());
                if let (Some(state), Some(o)) =
                    (id.and_then(|i| bridged.get(&i)), ch.as_object_mut())
                {
                    o.insert("sr_bridge".into(), state.clone());
                }
            }
        }
        // One row past the threshold tells whether the member list fits.
        let member_ids: Vec<i64> = sqlx::query_scalar(
            "SELECT gm.user_id FROM guild_members gm WHERE gm.guild_id = $1 \
             AND NOT EXISTS (SELECT 1 FROM accounts sys WHERE sys.id = gm.user_id \
                             AND (sys.flags & 1) <> 0) \
             ORDER BY gm.user_id LIMIT $2",
        )
        .bind(guild.get() as i64)
        .bind(LARGE_THRESHOLD_DEFAULT as i64 + 1)
        .fetch_all(&self.pool)
        .await?;
        if let Some(obj) = body.as_object_mut() {
            let threads = match &me {
                Some(m) => self.visible_threads_of(user, guild, &g, m, &roles).await?.0,
                None => Vec::new(),
            };
            obj.insert("threads".into(), json!(threads));
            if member_ids.len() as u64 <= LARGE_THRESHOLD_DEFAULT {
                // One query for the member rows, in the list's user id order (RDY-PERF-002: one per member
                // made READY of a member of 60 servers cost thousands of queries).
                let ids: Vec<UserId> = member_ids
                    .iter()
                    .map(|&id| UserId::new(id as u64))
                    .collect();
                let mut found = self.chat.get_members(guild, &ids).await?;
                found.sort_by_key(|m| m.user_id);
                // Name fields for the member objects (open question 157).
                let ids: Vec<UserId> = found.iter().map(|m| m.user_id).collect();
                let users: std::collections::HashMap<UserId, sr_chat::repo::UserSummary> = self
                    .chat
                    .users(&ids)
                    .await?
                    .into_iter()
                    .map(|u| (u.id, u))
                    .collect();
                let members: Vec<MemberObject> = found
                    .iter()
                    .map(|m| MemberObject::new(m, false, &users))
                    .collect();
                obj.insert("members".into(), json!(members));
            } else if let Some(m) = &me {
                // Too many members to list, but the viewer's own row always comes: without their roles a
                // client cannot tell what they may do in a channel (D-1056).
                let users: std::collections::HashMap<UserId, sr_chat::repo::UserSummary> = self
                    .chat
                    .users(&[user])
                    .await?
                    .into_iter()
                    .map(|u| (u.id, u))
                    .collect();
                obj.insert(
                    "members".into(),
                    json!([MemberObject::new(m, false, &users)]),
                );
            }
            // The guild's expressions, as Discord's GUILD_CREATE carries them.
            {
                use sr_chat::settings::repo::ExpressionRepository;
                let expr = sr_db::settings_repo::PgSettingsRepo::new(self.pool.clone());
                let emoji = expr.list_emoji(guild).await?;
                let stickers = expr.list_stickers(guild).await?;
                let creators: Vec<UserId> = emoji
                    .iter()
                    .map(|e| e.creator_id)
                    .chain(stickers.iter().map(|s| s.creator_id))
                    .collect();
                let creators: std::collections::HashMap<UserId, sr_chat::repo::UserSummary> = self
                    .chat
                    .users(&creators)
                    .await?
                    .into_iter()
                    .map(|u| (u.id, u))
                    .collect();
                obj.insert(
                    "emojis".into(),
                    json!(
                        emoji
                            .iter()
                            .map(|e| sr_api::routes::settings::expressions::EmojiObject::of(
                                e, &creators
                            ))
                            .collect::<Vec<_>>()
                    ),
                );
                obj.insert(
                    "stickers".into(),
                    json!(
                        stickers
                            .iter()
                            .map(
                                |s| sr_api::routes::settings::expressions::StickerObject::of(
                                    s, &creators
                                )
                            )
                            .collect::<Vec<_>>()
                    ),
                );
            }
            let member_count = self.chat.count_members(guild).await?;
            let joined_at = me.as_ref().map(|m| iso8601(m.joined_at_ms));
            fill_guild_create_fields(obj, member_count, joined_at);
        }
        Ok(body)
    }

    /// What each of `users` may hold of `guild`'s channels and threads, with the guild, roles, channels and
    /// overwrites read once and the members in one query (D-1056).
    async fn build_channel_views(
        &self,
        guild: GuildId,
        users: &[UserId],
    ) -> BuildResult<ChannelViews> {
        use sr_chat::threads::access::{
            needs_thread_membership, overwrite_source, permissions_with_overwrites,
        };
        let mut out = ChannelViews::default();
        let Some(g) = self.chat.get_guild(guild).await? else {
            return Ok(out);
        };
        let roles = self.chat.list_roles(guild).await?;
        let list = self.chat.list_guild_channels(guild).await?;
        let ids: Vec<ChannelId> = list.iter().map(|c| c.id).collect();
        let overwrites = self.chat.get_overwrites_of(&ids).await?;
        // Archived ones too: a client keeps a thread it was sent after it is archived.
        let threads = self.chat.list_guild_threads(guild).await?;
        let private: Vec<ChannelId> = threads
            .iter()
            .filter(|t| needs_thread_membership(t))
            .map(|t| t.id)
            .collect();
        for c in &list {
            let own = overwrites.get(&c.id).map_or(&[][..], Vec::as_slice);
            out.channels
                .insert(c.id, serde_json::to_value(ChannelObject::new(c, own))?);
        }
        let now = self.clock.now_unix_ms();
        let mut joined = self.thread_members_of(&private, users).await?;
        for member in self.chat.get_members(guild, users).await? {
            let joined = joined.remove(&member.user_id).unwrap_or_default();
            let (listed, viewable) = visible_channels(&g, &member, &roles, &list, &overwrites, now);
            let mut allowed = viewable;
            allowed.extend(listed.iter().copied());
            for t in &threads {
                // A thread whose parent is gone cannot be seen.
                let Some(parent) = overwrite_source(t).and_then(|p| overwrites.get(&p)) else {
                    continue;
                };
                let perms = permissions_with_overwrites(
                    &g,
                    &member,
                    &roles,
                    t,
                    parent,
                    joined.contains(&t.id),
                    now,
                );
                if perms.contains(Permissions::VIEW_CHANNEL) {
                    allowed.insert(t.id);
                }
            }
            out.views
                .insert(member.user_id, ChannelView { listed, allowed });
        }
        Ok(out)
    }

    /// Active threads `user` can see in `guild` as channel objects (with their own
    /// `member`), and their membership rows.
    async fn visible_threads(
        &self,
        user: UserId,
        guild: GuildId,
    ) -> BuildResult<(Vec<Value>, Vec<Value>)> {
        let (Some(g), Some(member)) = (
            self.chat.get_guild(guild).await?,
            self.chat.get_member(guild, user).await?,
        ) else {
            return Ok((Vec::new(), Vec::new()));
        };
        let roles = self.chat.list_roles(guild).await?;
        self.visible_threads_of(user, guild, &g, &member, &roles)
            .await
    }

    /// [`Self::visible_threads`] with the guild, the viewer's member row and the roles already read.
    async fn visible_threads_of(
        &self,
        user: UserId,
        guild: GuildId,
        g: &sr_chat::domain::Guild,
        member: &sr_chat::domain::Member,
        roles: &[sr_chat::domain::Role],
    ) -> BuildResult<(Vec<Value>, Vec<Value>)> {
        let now = self.clock.now_unix_ms();
        let mut seen = Vec::new();
        for t in self.chat.list_active_threads(guild).await? {
            let perms = guild_channel_permissions(&self.chat, g, member, roles, &t, now).await?;
            if perms.contains(Permissions::VIEW_CHANNEL) {
                seen.push(t);
            }
        }
        let ids: Vec<ChannelId> = seen.iter().map(|t| t.id).collect();
        let memberships = self.chat.thread_memberships(user, &ids).await?;
        let threads = seen
            .iter()
            .map(|t| {
                let me = memberships.iter().find(|m| m.thread_id == t.id);
                json!(ChannelObject::new(t, &[]).with_member(me))
            })
            .collect();
        let members = memberships
            .iter()
            .map(|m| {
                json!({
                    "id": m.thread_id, "user_id": m.user_id, "flags": m.flags,
                    "join_timestamp": iso8601(m.joined_at_ms), "guild_id": guild,
                })
            })
            .collect();
        Ok((threads, members))
    }

    /// Which of `channels` `user` can see: their own direct messages (closed ones too), and channels and
    /// threads of their guilds that they may view (D-1056). The number of queries does not depend on how many
    /// guilds or channels there are (six), and whatever is not found is left out.
    async fn visible_among(
        &self,
        user: UserId,
        channels: Vec<ChannelId>,
    ) -> BuildResult<std::collections::HashSet<ChannelId>> {
        use sr_chat::domain::{Channel, Guild, Member, Role};
        use sr_chat::threads::access::{
            needs_thread_membership, overwrite_source, permissions_with_overwrites,
        };
        use std::collections::{HashMap, HashSet};
        let mut out = HashSet::new();
        if channels.is_empty() {
            return Ok(out);
        }
        let ids: Vec<i64> = channels.iter().map(|c| c.get() as i64).collect();
        let me = user.get() as i64;
        // `parent_found`: a thread whose parent is not a channel of the same guild cannot be seen.
        let rows = sqlx::query(
            "SELECT c.id, c.guild_id, c.type, c.parent_id, p.id IS NOT NULL AS parent_found, \
             EXISTS (SELECT 1 FROM channel_recipients r \
                     WHERE r.channel_id = c.id AND r.user_id = $2) AS mine \
             FROM channels c LEFT JOIN channels p ON p.id = c.parent_id \
             AND p.guild_id = c.guild_id AND p.type NOT IN (10, 11, 12) \
             WHERE c.id = ANY($1)",
        )
        .bind(ids)
        .bind(me)
        .fetch_all(&self.pool)
        .await?;
        let mut wanted: Vec<(Channel, ChannelId)> = Vec::new();
        for r in &rows {
            let id = ChannelId::new(r.try_get::<i64, _>("id")? as u64);
            let Some(guild) = r.try_get::<Option<i64>, _>("guild_id")? else {
                if r.try_get::<bool, _>("mine")? {
                    out.insert(id);
                }
                continue;
            };
            let Some(kind) = ChannelType::from_code(r.try_get("type")?) else {
                continue;
            };
            let mut c = Channel::new(id, Some(GuildId::new(guild as u64)), kind);
            c.parent_id = r
                .try_get::<Option<i64>, _>("parent_id")?
                .map(|p| ChannelId::new(p as u64));
            if kind.is_thread() && !r.try_get::<bool, _>("parent_found")? {
                continue;
            }
            if let Some(source) = overwrite_source(&c) {
                wanted.push((c, source));
            }
        }
        if wanted.is_empty() {
            return Ok(out);
        }
        let sources: Vec<ChannelId> = wanted.iter().map(|(_, s)| *s).collect();
        let overwrites = self.chat.get_overwrites_of(&sources).await?;
        let guild_ids: Vec<i64> = wanted
            .iter()
            .filter_map(|(c, _)| c.guild_id)
            .map(|g| g.get() as i64)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        // Only what the permission computation reads is filled in; the rest is blank.
        let mut guilds: HashMap<GuildId, Guild> = HashMap::new();
        for r in
            sqlx::query("SELECT id, owner_id FROM guilds WHERE id = ANY($1) AND deleted_at IS NULL")
                .bind(&guild_ids)
                .fetch_all(&self.pool)
                .await?
        {
            let id = GuildId::new(r.try_get::<i64, _>("id")? as u64);
            let guild = Guild {
                id,
                name: String::new(),
                description: None,
                icon_key: None,
                banner_key: None,
                splash_key: None,
                owner_id: UserId::new(r.try_get::<i64, _>("owner_id")? as u64),
                is_staff_guild: false,
                system_channel_id: None,
                afk_channel_id: None,
                afk_timeout: 300,
                verification_level: 0,
                default_message_notifications: 0,
                explicit_content_filter: 0,
                preferred_locale: String::new(),
                vanity_code: None,
                rules_channel_id: None,
                public_updates_channel_id: None,
                safety_alerts_channel_id: None,
                hide_suspicious_links: false,
                mfa_level: 0,
                system_channel_flags: 0,
                widget_enabled: false,
                widget_channel_id: None,
                traits: Vec::new(),
                incidents: Default::default(),
            };
            guilds.insert(id, guild);
        }
        let mut roles: HashMap<GuildId, Vec<Role>> = HashMap::new();
        for r in sqlx::query(
            "SELECT id, guild_id, position, permissions FROM roles WHERE guild_id = ANY($1)",
        )
        .bind(&guild_ids)
        .fetch_all(&self.pool)
        .await?
        {
            let guild_id = GuildId::new(r.try_get::<i64, _>("guild_id")? as u64);
            roles.entry(guild_id).or_default().push(Role {
                id: sr_core::RoleId::new(r.try_get::<i64, _>("id")? as u64),
                guild_id,
                name: String::new(),
                color: 0,
                secondary_color: None,
                tertiary_color: None,
                hoist: false,
                position: r.try_get("position")?,
                permissions: Permissions::from_bits_truncate(
                    r.try_get::<i64, _>("permissions")? as u64
                ),
                mentionable: false,
                managed: false,
                unicode_emoji: None,
                icon_key: None,
            });
        }
        let mut members: HashMap<GuildId, Member> = HashMap::new();
        for r in sqlx::query(
            "SELECT gm.guild_id, gm.pending, \
             (extract(epoch FROM gm.communication_disabled_until) * 1000)::bigint AS timeout_ms, \
             COALESCE((SELECT array_agg(mr.role_id) FROM member_roles mr \
                       WHERE mr.guild_id = gm.guild_id AND mr.user_id = gm.user_id), '{}') AS role_ids \
             FROM guild_members gm WHERE gm.user_id = $1 AND gm.guild_id = ANY($2)",
        )
        .bind(me)
        .bind(&guild_ids)
        .fetch_all(&self.pool)
        .await?
        {
            let guild_id = GuildId::new(r.try_get::<i64, _>("guild_id")? as u64);
            let member = Member {
                guild_id,
                user_id: user,
                nick: None,
                role_ids: r
                    .try_get::<Vec<i64>, _>("role_ids")?
                    .into_iter()
                    .map(|id| sr_core::RoleId::new(id as u64))
                    .collect(),
                joined_at_ms: 0,
                communication_disabled_until_ms: r.try_get("timeout_ms")?,
                pending: r.try_get("pending")?,
                avatar_key: None,
                banner_key: None,
                bio: None,
                extras: Default::default(),
            };
            members.insert(guild_id, member);
        }
        let private: Vec<ChannelId> = wanted
            .iter()
            .filter(|(c, _)| needs_thread_membership(c))
            .map(|(c, _)| c.id)
            .collect();
        let joined = self.thread_members_of(&private, &[user]).await?;
        let now = self.clock.now_unix_ms();
        for (c, source) in &wanted {
            let Some(guild_id) = c.guild_id else { continue };
            let (Some(g), Some(member), Some(own)) = (
                guilds.get(&guild_id),
                members.get(&guild_id),
                overwrites.get(source),
            ) else {
                continue;
            };
            let guild_roles = roles.get(&guild_id).map_or(&[][..], Vec::as_slice);
            let in_thread = joined.get(&user).is_some_and(|t| t.contains(&c.id));
            let perms = permissions_with_overwrites(g, member, guild_roles, c, own, in_thread, now);
            if perms.contains(Permissions::VIEW_CHANNEL) {
                out.insert(c.id);
            }
        }
        Ok(out)
    }

    /// Which of `threads` each of `users` has joined, in one query per [`MEMBERSHIP_CHUNK`] users.
    async fn thread_members_of(
        &self,
        threads: &[ChannelId],
        users: &[UserId],
    ) -> BuildResult<std::collections::HashMap<UserId, std::collections::HashSet<ChannelId>>> {
        let mut out: std::collections::HashMap<UserId, std::collections::HashSet<ChannelId>> =
            Default::default();
        if threads.is_empty() {
            return Ok(out);
        }
        let threads: Vec<i64> = threads.iter().map(|c| c.get() as i64).collect();
        for chunk in users.chunks(MEMBERSHIP_CHUNK) {
            let users: Vec<i64> = chunk.iter().map(|u| u.get() as i64).collect();
            let rows: Vec<(i64, i64)> = sqlx::query_as(
                "SELECT user_id, channel_id FROM thread_members \
                 WHERE channel_id = ANY($1) AND user_id = ANY($2)",
            )
            .bind(&threads)
            .bind(users)
            .fetch_all(&self.pool)
            .await?;
            for (user, thread) in rows {
                out.entry(UserId::new(user as u64))
                    .or_default()
                    .insert(ChannelId::new(thread as u64));
            }
        }
        Ok(out)
    }

    /// READY extras from the social repositories: DM `private_channels`,
    /// `relationships` (friends, blocks, pending requests) and `read_state`.
    async fn build_ready_extras(&self, user: UserId) -> BuildResult<Value> {
        // A bot's READY carries its application and none of a person's private state.
        if let Some(apps) = &self.apps
            && let Some(app) = apps.application_of_bot(user.get() as i64).await?
        {
            return Ok(json!({
                "application": { "id": app.id.to_string(), "flags": app.flags() },
            }));
        }
        // Full `recipients` user objects (everyone but the viewer), the same shape as
        // `GET /users/@me/channels` and the DM `CHANNEL_CREATE` (D-181).
        let dms = self.social.list_dms(user, false).await?;
        let ids: Vec<UserId> = dms
            .iter()
            .flat_map(|d| d.recipients.iter().copied())
            .collect();
        let users: std::collections::HashMap<UserId, sr_chat::repo::UserSummary> = self
            .chat
            .users(&ids)
            .await?
            .into_iter()
            .map(|u| (u.id, u))
            .collect();
        // A conversation sitting in the viewer's Message Requests carries
        // `is_message_request: true`, as in `GET /users/@me/channels`.
        let mut private_channels: Vec<Value> = Vec::with_capacity(dms.len());
        let mut pending: Vec<sr_core::ChannelId> = Vec::new();
        let mut objs: Vec<DmChannelObject> = Vec::with_capacity(dms.len());
        for d in &dms {
            let mut obj = DmChannelObject::new(d, user, &users);
            let state = self.social.get_request_state(user, d.id).await?;
            if matches!(state, Some(RequestState::Pending | RequestState::Spam)) {
                obj.is_message_request = Some(true);
                obj.sr_request_reason = self
                    .social
                    .get_request_reason(user, d.id)
                    .await?
                    .or((state == Some(RequestState::Spam)).then_some(RequestReason::Spam))
                    .map(|r| r.as_str().to_owned());
                pending.push(d.id);
            }
            objs.push(obj);
        }
        // D-688: the latest message of every pending sender, read once for the whole READY.
        let previews = if pending.is_empty() {
            std::collections::HashMap::new()
        } else {
            self.social.latest_from_others(user, &pending).await?
        };
        for (mut obj, d) in objs.into_iter().zip(&dms) {
            if let Some(g) = previews
                .get(&d.id)
                .filter(|_| obj.is_message_request == Some(true))
            {
                obj.sr_request_preview =
                    Some(sr_api::routes::social::model::RequestPreviewObject::new(g));
            }
            private_channels.push(json!(obj));
        }
        let relationships: Vec<Value> = self
            .social
            .list_relationships(user)
            .await?
            .iter()
            .map(|r| {
                let kind = match r.kind {
                    RelationshipKind::Friend => 1,
                    RelationshipKind::Blocked => 2,
                    RelationshipKind::PendingIncoming => 3,
                    RelationshipKind::PendingOutgoing => 4,
                };
                json!({
                    "id": r.target,
                    "type": kind,
                    "nickname": r.nickname,
                    "since": iso8601(r.since_ms),
                })
            })
            .collect();
        // D-1056: no read state (and so no mention count, which the app badge adds up) of a channel the
        // viewer cannot see.
        let states = self.social.list_read_states(user).await?;
        // A failed read hides: no entry is better than one about a hidden channel.
        let seen = self
            .visible_among(user, states.iter().map(|s| s.channel).collect())
            .await
            .unwrap_or_else(|e| {
                tracing::error!(error = %e, "read state filter failed; sending none");
                Default::default()
            });
        let entries: Vec<Value> = states
            .iter()
            .filter(|s| seen.contains(&s.channel))
            .map(|s| {
                json!({
                    "id": s.channel,
                    "last_message_id": s.last_read,
                    "mention_count": s.mention_count,
                    "last_pin_timestamp": s.last_pin_ms.map(iso8601),
                })
            })
            .collect();
        Ok(json!({
            "private_channels": private_channels,
            "relationships": relationships,
            "read_state": { "entries": entries },
        }))
    }
}

#[async_trait]
impl GuildDirectory for PgGuildDirectory {
    async fn user_offline(&self, user: UserId) {
        if let Some(hook) = &self.offline {
            hook.schedule(user);
        }
    }

    async fn member_list(
        &self,
        guild: GuildId,
        channel: ChannelId,
    ) -> Option<sr_gateway::member_list::MemberListSource> {
        use sr_chat::threads::access::{
            needs_thread_membership, overwrite_source, permissions_with_overwrites,
        };
        use sr_gateway::member_list::{ListMember, MemberListSource};
        /// Lists beyond this many members are not served lazily; the sidebar falls back to
        /// the paged `GET /guilds/{id}/members`.
        const MAX_LIST_MEMBERS: usize = 20_000;
        let built = async {
            let g = self.chat.get_guild(guild).await?;
            let Some(g) = g else { return Ok(None) };
            let roles = self.chat.list_roles(guild).await?;
            // A thread follows its parent's overwrites, and a private thread also needs membership
            // (SEC-AUD-071), as `dispatch_audience` does.
            let thread = match self.chat.get_channel(channel).await? {
                Some(ch) if ch.guild_id == Some(guild) => ch,
                _ => return Ok(None),
            };
            let overwrites = match overwrite_source(&thread) {
                Some(source) => self.chat.get_overwrites(source).await?,
                None => return Ok(None),
            };
            let now = self.clock.now_unix_ms();
            let mut all = Vec::new();
            let mut after = None;
            loop {
                let page = self.chat.page_members(guild, after, 1000).await?;
                let full = page.len() == 1000;
                after = page.last().map(|m| m.user_id);
                all.extend(page);
                if !full {
                    break;
                }
                if all.len() > MAX_LIST_MEMBERS {
                    return Ok::<_, sr_chat::RepoError>(None);
                }
            }
            let total = all.len();
            let mut visible = Vec::new();
            for m in all {
                let joined = needs_thread_membership(&thread)
                    && self.chat.is_thread_member(thread.id, m.user_id).await?;
                if permissions_with_overwrites(&g, &m, &roles, &thread, &overwrites, joined, now)
                    .contains(Permissions::VIEW_CHANNEL)
                {
                    visible.push(m);
                }
            }
            let mut users = std::collections::HashMap::new();
            for chunk in visible.chunks(1000) {
                let ids: Vec<UserId> = chunk.iter().map(|m| m.user_id).collect();
                for u in self.chat.users(&ids).await? {
                    users.insert(u.id, u);
                }
            }
            let members = visible
                .iter()
                .map(|m| {
                    let hoist = roles
                        .iter()
                        .filter(|r| r.hoist && m.role_ids.contains(&r.id))
                        .max_by_key(|r| r.position)
                        .map(|r| (r.id.to_string(), r.position));
                    let user = users.get(&m.user_id);
                    let sort_key = m
                        .nick
                        .clone()
                        .or_else(|| user.and_then(|u| u.display_name.clone()))
                        .or_else(|| user.map(|u| u.username.clone()))
                        .unwrap_or_default();
                    ListMember {
                        user: m.user_id,
                        member: serde_json::to_value(MemberObject::new(m, false, &users))
                            .unwrap_or(Value::Null),
                        hoist,
                        sort_key,
                    }
                })
                .collect::<Vec<_>>();
            Ok(Some(MemberListSource {
                everyone: members.len() == total,
                members,
            }))
        }
        .await;
        match built {
            Ok(v) => v,
            Err(e) => {
                tracing::error!(error = %e, "building a member list failed");
                None
            }
        }
    }

    async fn channel_views(&self, guild: GuildId, users: &[UserId]) -> Option<ChannelViews> {
        match self.build_channel_views(guild, users).await {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::error!(error = %e, "channel_views failed");
                None
            }
        }
    }

    async fn stored_presence(&self, user: UserId) -> Option<PresenceUpdate> {
        use sr_chat::social::repo::PresenceRepository;
        let prefs = match self.social.get_presence(user).await {
            Ok(p) => p?.resolved(self.clock.now_unix_ms()),
            Err(e) => {
                // The choice is unknown: appearing offline is the safe side of it.
                tracing::error!(error = %e, "stored_presence failed; treating the account as invisible");
                return Some(PresenceUpdate {
                    status: "invisible".to_owned(),
                    ..PresenceUpdate::default()
                });
            }
        };
        match sr_api::routes::social::events::presence_changed(&prefs) {
            DomainEvent::PresenceChanged {
                status,
                custom_status,
                ..
            } => Some(PresenceUpdate {
                status,
                activities: custom_status.into_iter().collect(),
                ..PresenceUpdate::default()
            }),
            _ => None,
        }
    }

    async fn guilds_for_user(&self, user: UserId) -> Vec<GuildId> {
        let rows = sqlx::query_scalar::<_, i64>(
            "SELECT guild_id FROM guild_members WHERE user_id = $1 ORDER BY guild_id",
        )
        .bind(user.get() as i64)
        .fetch_all(&self.pool)
        .await;
        match rows {
            Ok(v) => v.into_iter().map(|g| GuildId::new(g as u64)).collect(),
            Err(e) => {
                tracing::error!(error = %e, "guilds_for_user failed");
                Vec::new()
            }
        }
    }

    async fn friends_of(&self, user: UserId) -> Vec<UserId> {
        match self.social.list_relationships(user).await {
            Ok(rels) => rels
                .into_iter()
                .filter(|r| r.kind == RelationshipKind::Friend)
                .map(|r| r.target)
                .collect(),
            Err(e) => {
                tracing::error!(error = %e, "friends_of failed");
                Vec::new()
            }
        }
    }

    async fn blocked_peers(&self, user: UserId) -> Vec<UserId> {
        let rows: Result<Vec<i64>, sqlx::Error> = sqlx::query_scalar(
            "SELECT target_id FROM relationships WHERE user_id = $1 AND type = 2 \n             UNION SELECT user_id FROM relationships WHERE target_id = $1 AND type = 2",
        )
        .bind(i64::try_from(user.get()).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await;
        match rows {
            Ok(r) => r
                .into_iter()
                .filter_map(|v| u64::try_from(v).ok().map(UserId::new))
                .collect(),
            Err(e) => {
                tracing::error!(error = %e, "blocked_peers failed");
                Vec::new()
            }
        }
    }

    async fn can_view_channel(&self, user: UserId, guild: GuildId, channel: ChannelId) -> bool {
        let res: Result<bool, sr_chat::error::RepoError> = async {
            let Some(ch) = self.chat.get_channel(channel).await? else {
                return Ok(false);
            };
            if ch.guild_id != Some(guild) {
                return Ok(false);
            }
            let (Some(g), Some(member)) = (
                self.chat.get_guild(guild).await?,
                self.chat.get_member(guild, user).await?,
            ) else {
                return Ok(false);
            };
            let roles = self.chat.list_roles(guild).await?;
            // Threads inherit the parent's overwrites; private ones need membership.
            let perms = guild_channel_permissions(
                &self.chat,
                &g,
                &member,
                &roles,
                &ch,
                self.clock.now_unix_ms(),
            )
            .await?;
            Ok(perms.contains(Permissions::VIEW_CHANNEL))
        }
        .await;
        res.unwrap_or_else(|e| {
            tracing::error!(error = %e, "can_view_channel failed");
            false
        })
    }

    async fn has_guild_permission(
        &self,
        user: UserId,
        guild: GuildId,
        needed: Permissions,
    ) -> bool {
        let res: Result<bool, sr_chat::error::RepoError> = async {
            let (Some(g), Some(member)) = (
                self.chat.get_guild(guild).await?,
                self.chat.get_member(guild, user).await?,
            ) else {
                return Ok(false);
            };
            let roles = self.chat.list_roles(guild).await?;
            Ok(sr_chat::perms::guild_permissions(&g, &member, &roles).contains(needed))
        }
        .await;
        res.unwrap_or_else(|e| {
            tracing::error!(error = %e, "has_guild_permission failed");
            false
        })
    }

    async fn dispatch_audience(
        &self,
        guild: GuildId,
        channel: Option<ChannelId>,
        needed: Option<Permissions>,
        users: &[UserId],
    ) -> std::collections::HashSet<UserId> {
        use sr_chat::threads::access::{
            needs_thread_membership, overwrite_source, permissions_with_overwrites,
        };
        if users.is_empty() {
            return std::collections::HashSet::new();
        }
        // The same decision as `can_view_channel` and `has_guild_permission`, with the channel, guild, roles
        // and overwrites read once and the members in one query (RDY-PERF-002).
        let res: Result<std::collections::HashSet<UserId>, sr_chat::error::RepoError> = async {
            let none = std::collections::HashSet::new();
            let ch = match channel {
                Some(id) => match self.chat.get_channel(id).await? {
                    Some(ch) if ch.guild_id == Some(guild) => Some(ch),
                    _ => return Ok(none),
                },
                None => None,
            };
            let Some(g) = self.chat.get_guild(guild).await? else {
                return Ok(none);
            };
            let roles = self.chat.list_roles(guild).await?;
            let overwrites = match ch.as_ref().and_then(overwrite_source) {
                Some(source) => self.chat.get_overwrites(source).await?,
                None => Vec::new(),
            };
            let now = self.clock.now_unix_ms();
            let mut out = std::collections::HashSet::new();
            for member in self.chat.get_members(guild, users).await? {
                if let Some(p) = needed
                    && !sr_chat::perms::guild_permissions(&g, &member, &roles).contains(p)
                {
                    continue;
                }
                if let Some(ch) = &ch {
                    let joined = needs_thread_membership(ch)
                        && self.chat.is_thread_member(ch.id, member.user_id).await?;
                    let perms = permissions_with_overwrites(
                        &g,
                        &member,
                        &roles,
                        ch,
                        &overwrites,
                        joined,
                        now,
                    );
                    if !perms.contains(Permissions::VIEW_CHANNEL) {
                        continue;
                    }
                }
                out.insert(member.user_id);
            }
            Ok(out)
        }
        .await;
        res.unwrap_or_else(|e| {
            tracing::error!(error = %e, "dispatch_audience failed");
            std::collections::HashSet::new()
        })
    }

    async fn channel_guild(&self, channel: ChannelId) -> Option<GuildId> {
        match self.chat.get_channel(channel).await {
            Ok(c) => c.and_then(|c| c.guild_id),
            Err(e) => {
                tracing::error!(error = %e, "channel_guild failed");
                None
            }
        }
    }

    async fn voice_guild(&self, guild: GuildId) -> VoiceGuildInfo {
        match self.chat.get_guild(guild).await {
            Ok(Some(g)) => VoiceGuildInfo {
                afk_channel: g.afk_channel_id,
                afk_timeout_secs: g.afk_timeout,
            },
            Ok(None) => VoiceGuildInfo::default(),
            Err(e) => {
                tracing::error!(error = %e, "voice_guild failed");
                VoiceGuildInfo::default()
            }
        }
    }

    async fn account_restricted(&self, user: UserId) -> bool {
        // MOD-GRD-001: a timeout or a case freeze in force. A failed lookup does not lock anybody out.
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM member_restrictions WHERE account_id = $1 AND state = 'active'              AND ends_at > now() AND kind IN ('timeout', 'case_freeze'))",
        )
        .bind(user.get() as i64)
        .fetch_one(&self.pool)
        .await
        .unwrap_or(false)
    }

    async fn voice_moderation(&self, guild: GuildId, user: UserId) -> Option<(bool, bool)> {
        // D-1101. A non-member has nothing stored; a failed read refuses the join (fail closed).
        sqlx::query_as::<_, (bool, bool)>(
            "SELECT voice_mute, voice_deaf FROM guild_members WHERE guild_id = $1 AND user_id = $2",
        )
        .bind(guild.get() as i64)
        .bind(user.get() as i64)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.unwrap_or((false, false)))
        .map_err(|e| tracing::error!(error = %e, "voice_moderation failed"))
        .ok()
    }

    async fn set_voice_moderation(
        &self,
        guild: GuildId,
        user: UserId,
        mute: Option<bool>,
        deaf: Option<bool>,
    ) -> bool {
        sqlx::query(
            "UPDATE guild_members SET voice_mute = COALESCE($3, voice_mute), \
             voice_deaf = COALESCE($4, voice_deaf) WHERE guild_id = $1 AND user_id = $2",
        )
        .bind(guild.get() as i64)
        .bind(user.get() as i64)
        .bind(mute)
        .bind(deaf)
        .execute(&self.pool)
        .await
        .map_err(|e| tracing::error!(error = %e, "set_voice_moderation failed"))
        .is_ok()
    }

    async fn voice_timed_out(&self, user: UserId, guild: GuildId) -> bool {
        match self.chat.get_member(guild, user).await {
            Ok(Some(m)) => m.pending || m.is_timed_out(self.clock.now_unix_ms()),
            // Not a member, or unreadable: they do not keep a room they cannot join.
            Ok(None) => true,
            Err(e) => {
                tracing::error!(error = %e, "voice_timed_out failed");
                true
            }
        }
    }

    async fn voice_session_ended(&self, user: UserId, seconds: i64) {
        // D-392 counts voice seconds; a failure here only means the total is short.
        if let Err(e) = sqlx::query(
            "INSERT INTO account_activity (account_id, voice_seconds) VALUES ($1, $2)              ON CONFLICT (account_id) DO UPDATE SET voice_seconds = account_activity.voice_seconds + EXCLUDED.voice_seconds,              updated_at = now()",
        )
        .bind(user.get() as i64)
        .bind(seconds)
        .execute(&self.pool)
        .await
        {
            tracing::warn!(error = %e, "could not record voice seconds");
        }
    }

    async fn age_confirmed(&self, user: UserId) -> bool {
        match sqlx::query_scalar::<_, bool>(
            "SELECT age_confirmed_at IS NOT NULL FROM accounts WHERE id = $1",
        )
        .bind(user.get() as i64)
        .fetch_optional(&self.pool)
        .await
        {
            Ok(v) => v.unwrap_or(false),
            Err(e) => {
                tracing::warn!(error = %e, "age lookup failed; treating the account as unconfirmed");
                false
            }
        }
    }

    async fn sensitive_view(
        &self,
        user: UserId,
    ) -> Option<(
        sr_chat::social::safety::SensitiveMedia,
        std::collections::HashSet<UserId>,
    )> {
        use sr_chat::social::repo::RelationshipRepository;
        // Bots get their messages as they are.
        let is_bot = match self.chat.users(&[user]).await {
            Ok(v) => v.first().is_some_and(|u| u.bot),
            Err(_) => true,
        };
        if is_bot {
            return None;
        }
        let prefs = self
            .social
            .get_privacy(user)
            .await
            .ok()?
            .safety
            .sensitive_media;
        let friends = self
            .social
            .list_relationships(user)
            .await
            .ok()?
            .into_iter()
            .filter(|r| r.kind == RelationshipKind::Friend)
            .map(|r| r.target)
            .collect();
        Some((prefs, friends))
    }

    async fn channel_age_restricted(&self, channel: ChannelId) -> bool {
        match sqlx::query_scalar::<_, bool>(
            "SELECT c.nsfw OR COALESCE(p.nsfw, FALSE) FROM channels c \n             LEFT JOIN channels p ON p.id = c.parent_id AND c.type IN (10, 11, 12) \n             WHERE c.id = $1",
        )
        .bind(channel.get() as i64)
        .fetch_optional(&self.pool)
        .await
        {
            Ok(v) => v.unwrap_or(false),
            Err(e) => {
                tracing::warn!(error = %e, "age-restriction lookup failed; withholding the dispatch");
                true
            }
        }
    }

    async fn voice_limits(&self, user: UserId, guild: Option<GuildId>) -> VoiceLimits {
        let Some(ents) = &self.entitlements else {
            return VoiceLimits::free();
        };
        match ents
            .limits(user.get() as i64, guild.map(|g| g.get() as i64))
            .await
        {
            Ok(l) => VoiceLimits {
                video_senders: l.video_senders,
                stream_viewers: l.stream_viewers,
                exempt: l.exempt_from_sender_limit,
                profiles: l.video_profiles.iter().map(|p| (p.height, p.fps)).collect(),
                tier: sr_voice::governor::Tier::of(l.guild_level, l.patron).0,
            },
            Err(e) => {
                tracing::error!(error = %e, "voice_limits failed; using the free tier");
                VoiceLimits::free()
            }
        }
    }

    async fn dm_call_members(&self, channel: ChannelId, user: UserId) -> Option<Vec<UserId>> {
        match self.social.get_dm(channel).await {
            Ok(Some(dm)) if dm.has(user) => {
                // SEC-AUD-003: a block closes a 1:1 call (no ring, no join); a group DM stays open.
                if dm.kind == sr_chat::social::dm::DmKind::Dm
                    && let Some(other) = dm.recipients.iter().copied().find(|u| *u != user)
                {
                    use sr_chat::social::repo::{RelationshipRepository, kind_of};
                    let blocked = |a, b| async move {
                        self.social.get_relationship(a, b).await.map(|r| {
                            kind_of(&r)
                                == Some(sr_chat::social::relationships::RelationshipKind::Blocked)
                        })
                    };
                    match (blocked(user, other).await, blocked(other, user).await) {
                        (Ok(false), Ok(false)) => {}
                        (Ok(_), Ok(_)) => return None,
                        _ => {
                            tracing::error!("dm_call_members block check failed");
                            return None;
                        }
                    }
                }
                Some(dm.recipients)
            }
            Ok(_) => None,
            Err(e) => {
                tracing::error!(error = %e, "dm_call_members failed");
                None
            }
        }
    }

    async fn soundboard_sounds(&self, guild: GuildId) -> Vec<Value> {
        use sr_chat::settings::repo::ExpressionRepository;
        let repo = sr_db::settings_repo::PgSettingsRepo::new(self.pool.clone());
        match repo.list_sounds(guild).await {
            Ok(list) => list.iter().map(|s| s.to_json(None)).collect(),
            Err(e) => {
                tracing::error!(error = %e, "soundboard_sounds failed");
                Vec::new()
            }
        }
    }

    async fn voice_channel(&self, guild: GuildId, channel: ChannelId) -> Option<VoiceChannelInfo> {
        match self.chat.get_channel(channel).await {
            Ok(Some(c)) if c.guild_id == Some(guild) => Some(VoiceChannelInfo {
                kind: match c.kind {
                    ChannelType::Voice => VoiceChannelKind::Voice,
                    ChannelType::Stage => VoiceChannelKind::Stage,
                    _ => VoiceChannelKind::Other,
                },
                user_limit: c.user_limit.unwrap_or(0),
                bitrate: c.bitrate,
                age_restricted: c.nsfw,
                video_quality: c.video_quality_mode,
                music_allowed: c.music_allowed,
                music_bitrate_kbps: c.music_bitrate_kbps,
            }),
            Ok(_) => None,
            Err(e) => {
                tracing::error!(error = %e, "voice_channel failed");
                None
            }
        }
    }

    async fn channel_permissions(
        &self,
        user: UserId,
        guild: GuildId,
        channel: ChannelId,
    ) -> Option<Permissions> {
        let res: Result<Option<Permissions>, sr_chat::error::RepoError> = async {
            let Some(ch) = self.chat.get_channel(channel).await? else {
                return Ok(None);
            };
            if ch.guild_id != Some(guild) {
                return Ok(None);
            }
            let (Some(g), Some(member)) = (
                self.chat.get_guild(guild).await?,
                self.chat.get_member(guild, user).await?,
            ) else {
                return Ok(None);
            };
            let roles = self.chat.list_roles(guild).await?;
            Ok(Some(
                guild_channel_permissions(
                    &self.chat,
                    &g,
                    &member,
                    &roles,
                    &ch,
                    self.clock.now_unix_ms(),
                )
                .await?,
            ))
        }
        .await;
        res.unwrap_or_else(|e| {
            tracing::error!(error = %e, "channel_permissions failed");
            None
        })
    }

    async fn request_members(
        &self,
        guild: GuildId,
        request: &sr_gateway::MemberRequest,
    ) -> Option<sr_gateway::RequestedMembers> {
        use sr_chat::admin_repo::{GuildAdminRepository, MemberFilter};
        /// The longest name query the REST search accepts.
        const QUERY_MAX: usize = 64;
        /// Rows fetched per round trip of a long listing.
        const PAGE: usize = 1000;
        let found: Result<(Vec<sr_chat::domain::Member>, Vec<UserId>), sr_chat::RepoError> =
            async {
                match request {
                    sr_gateway::MemberRequest::Ids(ids) => {
                        let mut members = Vec::new();
                        let mut missing = Vec::new();
                        for id in ids {
                            match self.chat.get_member(guild, *id).await? {
                                Some(m) => members.push(m),
                                None => missing.push(*id),
                            }
                        }
                        members.sort_by_key(|m| m.user_id);
                        Ok((members, missing))
                    }
                    sr_gateway::MemberRequest::Search { query, limit } => {
                        let q = query.trim();
                        if q.chars().count() > QUERY_MAX {
                            return Ok((Vec::new(), Vec::new()));
                        }
                        let filter = MemberFilter {
                            query: (!q.is_empty()).then(|| q.to_owned()),
                            role: None,
                        };
                        let want = if *limit == 0 { usize::MAX } else { *limit };
                        let mut all = Vec::new();
                        let mut after = None;
                        while all.len() < want {
                            let take = PAGE.min(want - all.len());
                            let page = self.chat.list_members(guild, &filter, after, take).await?;
                            let full = page.len() == take;
                            after = page.last().map(|m| m.user_id);
                            all.extend(page);
                            if !full {
                                break;
                            }
                        }
                        Ok((all, Vec::new()))
                    }
                }
            }
            .await;
        let (members, not_found) = match found {
            Ok(v) => v,
            Err(e) => {
                tracing::error!(error = %e, "request_members failed");
                return None;
            }
        };
        let ids: Vec<UserId> = members.iter().map(|m| m.user_id).collect();
        let users: std::collections::HashMap<UserId, sr_chat::repo::UserSummary> =
            match self.chat.users(&ids).await {
                Ok(u) => u.into_iter().map(|u| (u.id, u)).collect(),
                Err(e) => {
                    tracing::error!(error = %e, "request_members users failed");
                    return None;
                }
            };
        Some(sr_gateway::RequestedMembers {
            members: members
                .iter()
                .map(|m| json!(MemberObject::new(m, false, &users)))
                .collect(),
            not_found,
        })
    }

    async fn member_payload(&self, guild: GuildId, user: UserId) -> Option<Value> {
        let res: Result<Option<Value>, sr_chat::error::RepoError> = async {
            let Some(m) = self.chat.get_member(guild, user).await? else {
                return Ok(None);
            };
            let users: std::collections::HashMap<UserId, sr_chat::repo::UserSummary> = self
                .chat
                .users(&[user])
                .await?
                .into_iter()
                .map(|u| (u.id, u))
                .collect();
            Ok(Some(json!(MemberObject::new(&m, false, &users))))
        }
        .await;
        res.unwrap_or_else(|e| {
            tracing::error!(error = %e, "member_payload failed");
            None
        })
    }

    async fn staff_users(&self) -> Vec<UserId> {
        let rows = sqlx::query_scalar::<_, i64>(
            "SELECT gm.user_id FROM guild_members gm \
             JOIN guilds g ON g.id = gm.guild_id WHERE g.is_staff_guild ORDER BY gm.user_id",
        )
        .fetch_all(&self.pool)
        .await;
        match rows {
            Ok(v) => v.into_iter().map(|u| UserId::new(u as u64)).collect(),
            Err(e) => {
                tracing::error!(error = %e, "staff_users failed");
                Vec::new()
            }
        }
    }

    async fn channel_bridge_state(&self, channel: ChannelId) -> Option<Value> {
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT m.direction, b.mode FROM bridge_channel_maps m \
             JOIN bridges b ON b.guild_id = m.guild_id WHERE m.channel_id = $1",
        )
        .bind(channel.get() as i64)
        .fetch_optional(&self.pool)
        .await
        .unwrap_or_else(|e| {
            tracing::error!(error = %e, "channel_bridge_state failed");
            None
        });
        row.map(|(d, m)| json!({ "direction": d, "mode": m }))
    }

    async fn guild_payload(&self, _user: UserId, guild: GuildId) -> Value {
        self.build_guild_create(_user, guild)
            .await
            .unwrap_or_else(|e| {
                tracing::error!(error = %e, "guild_payload failed");
                json!({ "id": guild, "unavailable": true })
            })
    }

    async fn thread_list_sync(&self, user: UserId, guild: GuildId) -> Option<Value> {
        match self.visible_threads(user, guild).await {
            Ok((threads, members)) if !threads.is_empty() => Some(json!({
                "guild_id": guild, "threads": threads, "members": members,
            })),
            Ok(_) => None,
            Err(e) => {
                tracing::error!(error = %e, "thread_list_sync failed");
                None
            }
        }
    }

    async fn ready_extras(&self, user: UserId) -> Value {
        self.build_ready_extras(user).await.unwrap_or_else(|e| {
            tracing::error!(error = %e, "ready_extras failed");
            json!({})
        })
    }

    async fn is_platform_staff(&self, user: UserId) -> bool {
        match self.staff.as_ref().and_then(|s| s.get()) {
            Some(source) => source.is_staff(user).await,
            None => false,
        }
    }
}

/// Temporary membership (LNG-INV-005): a member who joined through a temporary invite and holds
/// no role is removed once they have been offline for `grace`. The grace period spares them a
/// removal when the connection merely blinks (a reload, a flaky network).
///
/// The gateway is built after the settings state, so it is attached late with
/// [`TemporaryMembers::attach`].
pub struct TemporaryMembers {
    joiner: Arc<sr_api::routes::settings::InviteMemberJoiner>,
    gateway: std::sync::OnceLock<sr_gateway::Gateway>,
    grace: std::time::Duration,
}

impl TemporaryMembers {
    pub fn new(
        joiner: Arc<sr_api::routes::settings::InviteMemberJoiner>,
        grace: std::time::Duration,
    ) -> Self {
        Self {
            joiner,
            gateway: std::sync::OnceLock::new(),
            grace,
        }
    }

    pub fn attach(&self, gateway: sr_gateway::Gateway) {
        let _ = self.gateway.set(gateway);
    }

    /// Remove the temporary memberships of accounts that have no live session. Run once after
    /// boot (D-200): a restart ends every session without a `user_offline` call, so members who
    /// were offline for good would otherwise keep their seat. Returns how many accounts lost a
    /// membership.
    pub async fn sweep(&self, pool: &PgPool) -> usize {
        let users: Vec<i64> =
            match sqlx::query_scalar("SELECT DISTINCT user_id FROM guild_members WHERE temporary")
                .fetch_all(pool)
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    tracing::error!(error = %e, "temporary-member sweep failed");
                    return 0;
                }
            };
        let mut swept = 0;
        for id in users {
            let user = UserId::new(id as u64);
            let live = self
                .gateway
                .get()
                .and_then(|gw| gw.presence(user))
                .is_some_and(|p| p.status != "offline");
            if !live && !self.joiner.drop_temporary(user).await.is_empty() {
                swept += 1;
            }
        }
        swept
    }

    /// Run [`Self::sweep`] once, after the offline grace has let reconnecting clients return.
    pub fn schedule_startup_sweep(self: &Arc<Self>, pool: PgPool) {
        let me = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(me.grace).await;
            let n = me.sweep(&pool).await;
            if n > 0 {
                tracing::info!(accounts = n, "removed stale temporary memberships");
            }
        });
    }

    /// `user` just went offline: after the grace period, drop their temporary memberships
    /// unless they came back.
    pub fn schedule(self: &Arc<Self>, user: UserId) {
        let me = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(me.grace).await;
            let back = me
                .gateway
                .get()
                .and_then(|gw| gw.presence(user))
                .is_some_and(|p| p.status != "offline");
            if !back {
                me.joiner.drop_temporary(user).await;
            }
        });
    }
}

/// Presence for invite previews, read from the gateway's in-memory presence map.
/// The gateway is built after the settings state, so it is attached late with
/// [`GatewayPresence::attach`]; until then every user counts as offline.
#[derive(Default)]
pub struct GatewayPresence {
    gateway: std::sync::OnceLock<sr_gateway::Gateway>,
}

impl GatewayPresence {
    pub fn attach(&self, gateway: sr_gateway::Gateway) {
        let _ = self.gateway.set(gateway);
    }
}

impl sr_api::routes::settings::PresenceCounter for GatewayPresence {
    fn count_online(&self, users: &[sr_core::UserId]) -> u64 {
        let Some(gw) = self.gateway.get() else {
            return 0;
        };
        users
            .iter()
            .filter(|u| {
                gw.presence(**u)
                    .is_some_and(|p| p.visible_status() != "offline")
            })
            .count() as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sr_chat::social::repo::DmRepository;
    use sr_core::{SnowflakeGenerator, SystemClock};

    #[test]
    fn guild_create_gets_discords_required_fields_without_overwriting() {
        let mut obj = serde_json::Map::new();
        obj.insert("emojis".into(), json!([{"id": "1"}]));
        fill_guild_create_fields(&mut obj, 3, Some("2026-01-01T00:00:00.000+00:00".into()));
        assert_eq!(obj["emojis"], json!([{"id": "1"}]), "a real list stays");
        assert_eq!(obj["stickers"], json!([]));
        assert_eq!(obj["premium_tier"], json!(0));
        assert_eq!(obj["nsfw_level"], json!(0));
        assert_eq!(obj["premium_progress_bar_enabled"], json!(false));
        assert_eq!(obj["guild_scheduled_events"], json!([]));
        assert_eq!(obj["member_count"], json!(3));
        assert_eq!(obj["large"], json!(false));
        assert_eq!(obj["unavailable"], json!(false));
        assert_eq!(obj["joined_at"], json!("2026-01-01T00:00:00.000+00:00"));
        let mut big = serde_json::Map::new();
        fill_guild_create_fields(&mut big, LARGE_THRESHOLD_DEFAULT + 1, None);
        assert_eq!(big["large"], json!(true));
        assert_eq!(big["joined_at"], Value::Null);
    }

    async fn account(pool: &PgPool, ids: &SnowflakeGenerator<Arc<dyn Clock>>) -> UserId {
        let person = ids.generate().get() as i64;
        let acct = ids.generate();
        sqlx::query("INSERT INTO persons (id) VALUES ($1)")
            .bind(person)
            .execute(pool)
            .await
            .unwrap();
        let name = format!("u{}", acct.get());
        sqlx::query(
            "INSERT INTO accounts (id, person_id, username, email, password_hash) \
             VALUES ($1, $2, $3, $4, 'x')",
        )
        .bind(acct.get() as i64)
        .bind(person)
        .bind(&name[..name.len().min(32)])
        .bind(format!("{name}@example.test"))
        .execute(pool)
        .await
        .unwrap();
        UserId::new(acct.get())
    }

    /// READY `private_channels` carry full `recipients` and flag only the conversation that sits
    /// in the viewer's Message Requests (D-181).
    #[tokio::test]
    #[ignore = "needs SR_TEST_DATABASE_URL"]
    async fn ready_private_channels_flag_message_requests() {
        let url = std::env::var("SR_TEST_DATABASE_URL").expect("SR_TEST_DATABASE_URL must be set");
        let pool = sr_db::connect(&sr_db::DbConfig::new(url))
            .await
            .expect("connect");
        sr_db::migrate(&pool).await.expect("migrate");
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let w = ((std::process::id() % 16) * 2) as u8 + 1;
        let ids = SnowflakeGenerator::new(clock.clone(), w, w).expect("ids");
        let (me, friend, stranger) = (
            account(&pool, &ids).await,
            account(&pool, &ids).await,
            account(&pool, &ids).await,
        );
        let repo = PgSocialRepo::new(pool.clone());
        let accepted = ChannelId::new(ids.generate().get());
        let request = ChannelId::new(ids.generate().get());
        repo.insert_dm(accepted, me, friend).await.unwrap();
        repo.insert_dm(request, stranger, me).await.unwrap();
        repo.set_request_state(me, request, RequestState::Pending)
            .await
            .unwrap();

        let dir = PgGuildDirectory::new(pool, clock);
        let extras = dir.build_ready_extras(me).await.unwrap();
        let list = extras["private_channels"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        for c in list {
            let rid = c["recipients"][0]["id"].as_str().unwrap();
            let is_request = c["id"] == request.to_string();
            assert_eq!(rid, if is_request { stranger } else { friend }.to_string());
            assert_eq!(
                c["is_message_request"].as_bool().unwrap_or(false),
                is_request
            );
            assert!(c.get("recipient_ids").is_none());
        }

        // Closed conversations are the only ones left out, as on `GET /users/@me/channels`; the read state of
        // one stays (it is still the viewer's).
        sqlx::query("INSERT INTO read_states (user_id, channel_id) VALUES ($1, $2)")
            .bind(me.get() as i64)
            .bind(accepted.get() as i64)
            .execute(&dir.pool)
            .await
            .unwrap();
        repo.set_hidden(me, accepted, true).await.unwrap();
        let extras = dir.build_ready_extras(me).await.unwrap();
        let list = extras["private_channels"].as_array().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["id"], request.to_string());
        assert_eq!(extras["read_state"]["entries"].as_array().unwrap().len(), 1);
    }

    /// D-688: the READY row of a conversation in Message Requests carries the sender's latest message as
    /// words and a count, for all pending rows in one read; an accepted row carries none.
    #[tokio::test]
    #[ignore = "needs SR_TEST_DATABASE_URL"]
    async fn ready_request_rows_carry_the_preview() {
        let url = std::env::var("SR_TEST_DATABASE_URL").expect("SR_TEST_DATABASE_URL must be set");
        let pool = sr_db::connect(&sr_db::DbConfig::new(url))
            .await
            .expect("connect");
        sr_db::migrate(&pool).await.expect("migrate");
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let w = ((std::process::id() % 15) * 2) as u8 + 2;
        let ids = SnowflakeGenerator::new(clock.clone(), w, w).expect("ids");
        let (me, friend, stranger) = (
            account(&pool, &ids).await,
            account(&pool, &ids).await,
            account(&pool, &ids).await,
        );
        let repo = PgSocialRepo::new(pool.clone());
        let accepted = ChannelId::new(ids.generate().get());
        let request = ChannelId::new(ids.generate().get());
        repo.insert_dm(accepted, me, friend).await.unwrap();
        repo.insert_dm(request, stranger, me).await.unwrap();
        repo.set_request_state(me, request, RequestState::Pending)
            .await
            .unwrap();
        let mut request_message = 0u64;
        for (channel, author, text) in [
            (accepted, friend, "hello friend"),
            (
                request,
                stranger,
                "hi  there
stranger",
            ),
        ] {
            sqlx::query(
                "INSERT INTO messages (id, channel_id, author_id, content) VALUES ($1, $2, $3, $4)",
            )
            .bind({
                let id = ids.generate().get();
                if channel == request {
                    request_message = id;
                }
                id as i64
            })
            .bind(channel.get() as i64)
            .bind(author.get() as i64)
            .bind(text)
            .execute(&pool)
            .await
            .unwrap();
        }
        let dir = PgGuildDirectory::new(pool, clock);
        let extras = dir.build_ready_extras(me).await.unwrap();
        for c in extras["private_channels"].as_array().unwrap() {
            if c["id"] == request.to_string() {
                assert_eq!(
                    c["sr_request_preview"]["content"], "hi there stranger",
                    "{c}"
                );
                assert_eq!(c["sr_request_preview"]["attachments"], 0);
                assert_eq!(
                    c["sr_request_preview"]["message_id"],
                    request_message.to_string(),
                    "{c}"
                );
            } else {
                assert!(c.get("sr_request_preview").is_none(), "{c}");
            }
        }
    }

    /// D-673: the directory asks its staff source (attached late) and says no without one.
    #[tokio::test]
    async fn the_directory_asks_its_staff_source() {
        struct Fixed(UserId);
        #[async_trait]
        impl StaffStanding for Fixed {
            async fn is_staff(&self, user: UserId) -> bool {
                user == self.0
            }
        }
        let pool = PgPool::connect_lazy("postgres://u:p@127.0.0.1:1/none").expect("lazy pool");
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let slot: StaffSlot = Arc::new(std::sync::OnceLock::new());
        let dir = PgGuildDirectory::new(pool, clock).with_staff(slot.clone());
        let staff = UserId::new(7);
        assert!(
            !dir.is_platform_staff(staff).await,
            "no source yet: no flag"
        );
        let _ = slot.set(Arc::new(Fixed(staff)));
        assert!(dir.is_platform_staff(staff).await);
        assert!(!dir.is_platform_staff(UserId::new(8)).await);
    }

    /// The lazy member list lists the members who can see the channel, with their hoisted
    /// role and display name, and says whether it is the `everyone` list.
    #[tokio::test]
    #[ignore = "needs SR_TEST_DATABASE_URL"]
    async fn member_list_has_the_channels_viewers_with_hoisted_roles() {
        use sr_chat::{ChatLimits, ChatService, role_rules::NewRole};
        use sr_core::permissions::{Overwrite, OverwriteKind};
        let url = std::env::var("SR_TEST_DATABASE_URL").expect("SR_TEST_DATABASE_URL must be set");
        let pool = sr_db::connect(&sr_db::DbConfig::new(url))
            .await
            .expect("connect");
        sr_db::migrate(&pool).await.expect("migrate");
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        // w and w + 16 must both stay within the 0..=31 worker range for every pid.
        let w = ((std::process::id() % 4) * 4) as u8 + 3;
        let ids = SnowflakeGenerator::new(clock.clone(), w, w).expect("ids");
        let svc = ChatService::new(
            PgChatRepo::new(pool.clone()),
            clock.clone(),
            SnowflakeGenerator::new(clock.clone(), w + 16, w + 16).expect("ids"),
            ChatLimits::default(),
        );
        let (owner, regular, outsider) = (
            account(&pool, &ids).await,
            account(&pool, &ids).await,
            account(&pool, &ids).await,
        );
        let bp = svc.create_guild(owner, "List Club").await.unwrap();
        let (guild, general) = (bp.guild.id, bp.channels[2].id);
        for u in [regular, outsider] {
            sqlx::query("INSERT INTO guild_members (guild_id, user_id) VALUES ($1, $2)")
                .bind(guild.get() as i64)
                .bind(u.get() as i64)
                .execute(&pool)
                .await
                .unwrap();
        }
        let mods = svc
            .create_role(
                owner,
                guild,
                NewRole {
                    name: Some("mods".into()),
                    hoist: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        sqlx::query("INSERT INTO member_roles (guild_id, user_id, role_id) VALUES ($1, $2, $3)")
            .bind(guild.get() as i64)
            .bind(regular.get() as i64)
            .bind(mods.id.get() as i64)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE guild_members SET nick = 'Zoe' WHERE guild_id = $1 AND user_id = $2")
            .bind(guild.get() as i64)
            .bind(regular.get() as i64)
            .execute(&pool)
            .await
            .unwrap();

        let dir = PgGuildDirectory::new(pool.clone(), clock.clone());
        let open = dir.member_list(guild, general).await.expect("a list");
        assert!(open.everyone);
        assert_eq!(open.members.len(), 3);
        let zoe = open.members.iter().find(|m| m.user == regular).unwrap();
        assert_eq!(zoe.sort_key, "Zoe");
        assert_eq!(zoe.hoist, Some((mods.id.to_string(), mods.position)));
        assert_eq!(zoe.member["nick"], "Zoe");
        assert_eq!(zoe.member["roles"][0], mods.id.to_string());
        assert!(
            open.members
                .iter()
                .find(|m| m.user == owner)
                .unwrap()
                .hoist
                .is_none()
        );

        // Only the role may see the channel: the outsider drops out and the list is no
        // longer the `everyone` list.
        let deny_everyone = Overwrite {
            id: guild.snowflake(),
            kind: OverwriteKind::Role,
            allow: Permissions::empty(),
            deny: Permissions::VIEW_CHANNEL,
        };
        let allow_mods = Overwrite {
            id: mods.id.snowflake(),
            kind: OverwriteKind::Role,
            allow: Permissions::VIEW_CHANNEL,
            deny: Permissions::empty(),
        };
        svc.set_overwrite(owner, general, deny_everyone)
            .await
            .unwrap();
        svc.set_overwrite(owner, general, allow_mods).await.unwrap();
        let private = dir.member_list(guild, general).await.expect("a list");
        assert!(!private.everyone);
        let mut users: Vec<_> = private.members.iter().map(|m| m.user).collect();
        users.sort();
        let mut want = vec![owner, regular];
        want.sort();
        assert_eq!(users, want);
        // Unknown guilds have no list.
        assert!(
            dir.member_list(GuildId::new(1), ChannelId::new(1))
                .await
                .is_none()
        );
    }

    /// SEC-AUD-071: the member list of a thread follows its parent's overwrites, and a private
    /// thread also needs membership.
    #[tokio::test]
    #[ignore = "needs SR_TEST_DATABASE_URL"]
    async fn member_list_of_a_thread_follows_its_private_parent() {
        use sr_chat::{ChatLimits, ChatService, role_rules::NewRole};
        use sr_core::permissions::{Overwrite, OverwriteKind};
        let url = std::env::var("SR_TEST_DATABASE_URL").expect("SR_TEST_DATABASE_URL must be set");
        let pool = sr_db::connect(&sr_db::DbConfig::new(url))
            .await
            .expect("connect");
        sr_db::migrate(&pool).await.expect("migrate");
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let w = ((std::process::id() % 4) * 4) as u8 + 2;
        let ids = SnowflakeGenerator::new(clock.clone(), w, w).expect("ids");
        let svc = ChatService::new(
            PgChatRepo::new(pool.clone()),
            clock.clone(),
            SnowflakeGenerator::new(clock.clone(), w + 16, w + 16).expect("ids"),
            ChatLimits::default(),
        );
        let (owner, regular, outsider) = (
            account(&pool, &ids).await,
            account(&pool, &ids).await,
            account(&pool, &ids).await,
        );
        let bp = svc.create_guild(owner, "Thread Club").await.unwrap();
        let (guild, general) = (bp.guild.id, bp.channels[2].id);
        for u in [regular, outsider] {
            sqlx::query("INSERT INTO guild_members (guild_id, user_id) VALUES ($1, $2)")
                .bind(guild.get() as i64)
                .bind(u.get() as i64)
                .execute(&pool)
                .await
                .unwrap();
        }
        let mods = svc
            .create_role(
                owner,
                guild,
                NewRole {
                    name: Some("mods".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        sqlx::query("INSERT INTO member_roles (guild_id, user_id, role_id) VALUES ($1, $2, $3)")
            .bind(guild.get() as i64)
            .bind(regular.get() as i64)
            .bind(mods.id.get() as i64)
            .execute(&pool)
            .await
            .unwrap();
        // The parent is private to the mods role.
        svc.set_overwrite(
            owner,
            general,
            Overwrite {
                id: guild.snowflake(),
                kind: OverwriteKind::Role,
                allow: Permissions::empty(),
                deny: Permissions::VIEW_CHANNEL,
            },
        )
        .await
        .unwrap();
        svc.set_overwrite(
            owner,
            general,
            Overwrite {
                id: mods.id.snowflake(),
                kind: OverwriteKind::Role,
                allow: Permissions::VIEW_CHANNEL,
                deny: Permissions::empty(),
            },
        )
        .await
        .unwrap();
        let thread = |kind: i16| {
            let id = ids.generate();
            let pool = pool.clone();
            async move {
                sqlx::query(
                    "INSERT INTO channels (id, guild_id, type, name, parent_id) VALUES ($1, $2, $3, 't', $4)",
                )
                .bind(id.get() as i64)
                .bind(guild.get() as i64)
                .bind(kind)
                .bind(general.get() as i64)
                .execute(&pool)
                .await
                .unwrap();
                ChannelId::new(id.get())
            }
        };
        let dir = PgGuildDirectory::new(pool.clone(), clock.clone());
        let users = |l: sr_gateway::member_list::MemberListSource| {
            let mut v: Vec<_> = l.members.iter().map(|m| m.user).collect();
            v.sort();
            v
        };
        let mut both = vec![owner, regular];
        both.sort();

        // A public thread under the private parent: the parent's viewers, not everybody.
        let public = thread(11).await;
        let list = dir.member_list(guild, public).await.expect("a list");
        assert!(!list.everyone);
        assert_eq!(users(list), both);

        // A private thread: the parent's viewers who joined it (the owner manages threads).
        let private = thread(12).await;
        let list = dir.member_list(guild, private).await.expect("a list");
        assert_eq!(users(list), vec![owner]);
        sqlx::query("INSERT INTO thread_members (channel_id, user_id) VALUES ($1, $2)")
            .bind(private.get() as i64)
            .bind(regular.get() as i64)
            .execute(&pool)
            .await
            .unwrap();
        let list = dir.member_list(guild, private).await.expect("a list");
        assert_eq!(users(list), both);
        // Joining a thread never lets a member who cannot see the parent in.
        sqlx::query("INSERT INTO thread_members (channel_id, user_id) VALUES ($1, $2)")
            .bind(private.get() as i64)
            .bind(outsider.get() as i64)
            .execute(&pool)
            .await
            .unwrap();
        let list = dir.member_list(guild, private).await.expect("a list");
        assert_eq!(users(list), both);
    }

    /// Op 8 (D-242): members by name, by id (missing ids reported) and the whole list, as the REST
    /// search shows them, without the moderator-only join fields.
    #[tokio::test]
    #[ignore = "needs SR_TEST_DATABASE_URL"]
    async fn request_members_searches_by_name_and_ids() {
        use sr_chat::{ChatLimits, ChatService};
        use sr_gateway::{MemberRequest, RequestedMembers};
        let url = std::env::var("SR_TEST_DATABASE_URL").expect("SR_TEST_DATABASE_URL must be set");
        let pool = sr_db::connect(&sr_db::DbConfig::new(url))
            .await
            .expect("connect");
        sr_db::migrate(&pool).await.expect("migrate");
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let w = ((std::process::id() % 4) * 4) as u8 + 2;
        let ids = SnowflakeGenerator::new(clock.clone(), w, w).expect("ids");
        let svc = ChatService::new(
            PgChatRepo::new(pool.clone()),
            clock.clone(),
            SnowflakeGenerator::new(clock.clone(), w + 16, w + 16).expect("ids"),
            ChatLimits::default(),
        );
        let (owner, zoe, other) = (
            account(&pool, &ids).await,
            account(&pool, &ids).await,
            account(&pool, &ids).await,
        );
        let guild = svc
            .create_guild(owner, "Roster Club")
            .await
            .unwrap()
            .guild
            .id;
        for u in [zoe, other] {
            sqlx::query("INSERT INTO guild_members (guild_id, user_id) VALUES ($1, $2)")
                .bind(guild.get() as i64)
                .bind(u.get() as i64)
                .execute(&pool)
                .await
                .unwrap();
        }
        sqlx::query(
            "UPDATE guild_members SET nick = 'Zoe Quartz' WHERE guild_id = $1 AND user_id = $2",
        )
        .bind(guild.get() as i64)
        .bind(zoe.get() as i64)
        .execute(&pool)
        .await
        .unwrap();

        let dir = PgGuildDirectory::new(pool.clone(), clock.clone());
        let ids_of = |r: &RequestedMembers| -> Vec<String> {
            r.members
                .iter()
                .map(|m| m["user"]["id"].as_str().unwrap().to_owned())
                .collect()
        };
        let by_name = dir
            .request_members(
                guild,
                &MemberRequest::Search {
                    query: "quartz".into(),
                    limit: 5,
                },
            )
            .await
            .expect("an answer");
        assert_eq!(ids_of(&by_name), vec![zoe.to_string()]);
        assert_eq!(by_name.members[0]["nick"], "Zoe Quartz");
        assert!(by_name.members[0].get("sr_join").is_none());
        assert!(by_name.members[0].get("sr_signals").is_none());

        let everyone = dir
            .request_members(
                guild,
                &MemberRequest::Search {
                    query: String::new(),
                    limit: 0,
                },
            )
            .await
            .expect("an answer");
        let mut want = [owner, zoe, other];
        want.sort();
        assert_eq!(
            ids_of(&everyone),
            want.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
        let limited = dir
            .request_members(
                guild,
                &MemberRequest::Search {
                    query: String::new(),
                    limit: 2,
                },
            )
            .await
            .expect("an answer");
        assert_eq!(limited.members.len(), 2);

        let stranger = UserId::new(1);
        let by_id = dir
            .request_members(guild, &MemberRequest::Ids(vec![other, stranger, zoe]))
            .await
            .expect("an answer");
        let mut got = [other, zoe];
        got.sort();
        assert_eq!(
            ids_of(&by_id),
            got.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
        assert_eq!(by_id.not_found, vec![stranger]);
    }

    /// D-1056: GUILD_CREATE carries only the channels the viewer may see (`bot` is a second role holder; bots
    /// take the same path), always their own member and the
    /// @everyone role, and READY has no read state for a hidden channel.
    #[tokio::test]
    #[ignore = "needs SR_TEST_DATABASE_URL"]
    async fn guild_create_holds_only_what_the_viewer_can_see() {
        use sr_chat::{ChatLimits, ChatService, role_rules::NewRole};
        use sr_core::permissions::{Overwrite, OverwriteKind};
        let url = std::env::var("SR_TEST_DATABASE_URL").expect("SR_TEST_DATABASE_URL must be set");
        let pool = sr_db::connect(&sr_db::DbConfig::new(url))
            .await
            .expect("connect");
        sr_db::migrate(&pool).await.expect("migrate");
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let w = ((std::process::id() % 3) * 4) as u8 + 1;
        let ids = SnowflakeGenerator::new(clock.clone(), w, w).expect("ids");
        let svc = ChatService::new(
            PgChatRepo::new(pool.clone()),
            clock.clone(),
            SnowflakeGenerator::new(clock.clone(), w + 16, w + 16).expect("ids"),
            ChatLimits::default(),
        );
        let (owner, plain, holder, admin, bot) = (
            account(&pool, &ids).await,
            account(&pool, &ids).await,
            account(&pool, &ids).await,
            account(&pool, &ids).await,
            account(&pool, &ids).await,
        );
        let bp = svc.create_guild(owner, "Private Club").await.unwrap();
        let (guild, category, general) = (bp.guild.id, bp.channels[0].id, bp.channels[2].id);
        for u in [plain, holder, admin, bot] {
            sqlx::query("INSERT INTO guild_members (guild_id, user_id) VALUES ($1, $2)")
                .bind(guild.get() as i64)
                .bind(u.get() as i64)
                .execute(&pool)
                .await
                .unwrap();
        }
        let new_role = |name: &str, permissions: Permissions| NewRole {
            name: Some(name.into()),
            permissions: Some(permissions),
            ..Default::default()
        };
        let insiders = svc
            .create_role(owner, guild, new_role("insiders", Permissions::empty()))
            .await
            .unwrap();
        let admins = svc
            .create_role(owner, guild, new_role("admins", Permissions::ADMINISTRATOR))
            .await
            .unwrap();
        for (u, role) in [
            (holder, insiders.id),
            (bot, insiders.id),
            (admin, admins.id),
        ] {
            sqlx::query(
                "INSERT INTO member_roles (guild_id, user_id, role_id) VALUES ($1, $2, $3)",
            )
            .bind(guild.get() as i64)
            .bind(u.get() as i64)
            .bind(role.get() as i64)
            .execute(&pool)
            .await
            .unwrap();
        }
        let thread = ids.generate().get();
        sqlx::query(
            "INSERT INTO channels (id, guild_id, type, name, parent_id) VALUES ($1, $2, 11, 't', $3)",
        )
        .bind(thread as i64)
        .bind(guild.get() as i64)
        .bind(general.get() as i64)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO thread_metadata (channel_id) VALUES ($1)")
            .bind(thread as i64)
            .execute(&pool)
            .await
            .unwrap();
        let thread = ChannelId::new(thread);
        let deny = |id, allow, deny| Overwrite {
            id,
            kind: OverwriteKind::Role,
            allow,
            deny,
        };
        svc.set_overwrite(
            owner,
            general,
            deny(
                guild.snowflake(),
                Permissions::empty(),
                Permissions::VIEW_CHANNEL,
            ),
        )
        .await
        .unwrap();
        svc.set_overwrite(
            owner,
            general,
            deny(
                insiders.id.snowflake(),
                Permissions::VIEW_CHANNEL,
                Permissions::empty(),
            ),
        )
        .await
        .unwrap();

        let dir = PgGuildDirectory::new(pool.clone(), clock.clone());
        let has = |body: &Value, key: &str, id: ChannelId| {
            body[key]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["id"] == id.to_string())
        };
        for (user, sees) in [
            (owner, true),
            (admin, true),
            (holder, true),
            (bot, true),
            (plain, false),
        ] {
            let body = dir.build_guild_create(user, guild).await.unwrap();
            assert_eq!(has(&body, "channels", general), sees, "{body}");
            assert_eq!(has(&body, "threads", thread), sees, "{body}");
            assert!(
                body["members"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|m| m["user"]["id"] == user.to_string()),
                "{body}"
            );
            assert!(
                body["roles"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r["id"] == guild.to_string()),
                "{body}"
            );
            let views = dir.build_channel_views(guild, &[user]).await.unwrap();
            let view = &views.views[&user];
            assert_eq!(view.listed.contains(&general), sees);
            assert_eq!(view.allowed.contains(&thread), sees);
        }

        // A read state of the hidden channel is not in READY; the holder's is.
        for user in [plain, holder] {
            sqlx::query(
                "INSERT INTO read_states (user_id, channel_id, mention_count) VALUES ($1, $2, 3)",
            )
            .bind(user.get() as i64)
            .bind(general.get() as i64)
            .execute(&pool)
            .await
            .unwrap();
        }
        let entries = |extras: Value| extras["read_state"]["entries"].as_array().unwrap().len();
        assert_eq!(entries(dir.build_ready_extras(plain).await.unwrap()), 0);
        assert_eq!(entries(dir.build_ready_extras(holder).await.unwrap()), 1);

        // The batched READY filter answers exactly as the single-channel check does: a private category, a
        // thread under a private parent, and private threads with and without the viewer in them.
        let new_channel = |kind: i16, parent: Option<ChannelId>| {
            let id = ids.generate().get();
            let pool = pool.clone();
            async move {
                sqlx::query(
                    "INSERT INTO channels (id, guild_id, type, name, parent_id) \
                     VALUES ($1, $2, $3, 'c', $4)",
                )
                .bind(id as i64)
                .bind(guild.get() as i64)
                .bind(kind)
                .bind(parent.map(|p| p.get() as i64))
                .execute(&pool)
                .await
                .unwrap();
                ChannelId::new(id)
            }
        };
        let hidden_category = new_channel(4, None).await;
        svc.set_overwrite(
            owner,
            hidden_category,
            deny(
                guild.snowflake(),
                Permissions::empty(),
                Permissions::VIEW_CHANNEL,
            ),
        )
        .await
        .unwrap();
        let open = new_channel(0, None).await;
        let open_private = new_channel(12, Some(open)).await;
        let hidden_private = new_channel(12, Some(general)).await;
        for (channel, user) in [(open_private, plain), (hidden_private, holder)] {
            sqlx::query("INSERT INTO thread_members (channel_id, user_id) VALUES ($1, $2)")
                .bind(channel.get() as i64)
                .bind(user.get() as i64)
                .execute(&pool)
                .await
                .unwrap();
        }
        let mut all: Vec<ChannelId> = bp.channels.iter().map(|c| c.id).collect();
        all.extend([thread, hidden_category, open, open_private, hidden_private]);
        for user in [owner, admin, holder, plain] {
            let batched = dir.visible_among(user, all.clone()).await.unwrap();
            for &channel in &all {
                assert_eq!(
                    batched.contains(&channel),
                    dir.can_view_channel(user, guild, channel).await,
                    "user {user} channel {channel}"
                );
            }
        }
        let seen = dir.visible_among(plain, all.clone()).await.unwrap();
        assert!(seen.contains(&open_private) && !seen.contains(&hidden_private));
        assert!(!seen.contains(&hidden_category) && !seen.contains(&thread));
        let seen = dir.visible_among(holder, all.clone()).await.unwrap();
        assert!(seen.contains(&hidden_private) && !seen.contains(&open_private));

        // With every channel of the category hidden, it goes too, except for who manages channels there.
        for channel in &bp.channels {
            if channel.parent_id == Some(category) && channel.id != general {
                svc.set_overwrite(
                    owner,
                    channel.id,
                    deny(
                        guild.snowflake(),
                        Permissions::empty(),
                        Permissions::VIEW_CHANNEL,
                    ),
                )
                .await
                .unwrap();
            }
        }
        let children: Vec<ChannelId> = bp
            .channels
            .iter()
            .filter(|c| c.parent_id == Some(category))
            .map(|c| c.id)
            .collect();
        assert!(
            children.contains(&general),
            "general sits in the first category"
        );
        let body = dir.build_guild_create(plain, guild).await.unwrap();
        assert!(!has(&body, "channels", category), "{body}");
        let body = dir.build_guild_create(admin, guild).await.unwrap();
        assert!(has(&body, "channels", category), "{body}");

        // A large server: the member list is the viewer's own row, roles included.
        for _ in 0..LARGE_THRESHOLD_DEFAULT {
            let u = account(&pool, &ids).await;
            sqlx::query("INSERT INTO guild_members (guild_id, user_id) VALUES ($1, $2)")
                .bind(guild.get() as i64)
                .bind(u.get() as i64)
                .execute(&pool)
                .await
                .unwrap();
        }
        let body = dir.build_guild_create(holder, guild).await.unwrap();
        let members = body["members"].as_array().unwrap();
        assert_eq!(members.len(), 1, "{body}");
        assert_eq!(members[0]["user"]["id"], holder.to_string());
        assert_eq!(members[0]["roles"], json!([insiders.id.to_string()]));
    }

    /// RDY-PERF-002: the batched fan-out audience decides exactly as the per-user checks do (overwrites,
    /// non-members, guild permissions, a channel of another guild), from a handful of queries.
    #[tokio::test]
    #[ignore = "needs SR_TEST_DATABASE_URL"]
    async fn dispatch_audience_matches_the_per_user_checks() {
        use sr_chat::{ChatLimits, ChatService, role_rules::NewRole};
        use sr_core::permissions::{Overwrite, OverwriteKind};
        use std::collections::HashSet;
        let url = std::env::var("SR_TEST_DATABASE_URL").expect("SR_TEST_DATABASE_URL must be set");
        let pool = sr_db::connect(&sr_db::DbConfig::new(url))
            .await
            .expect("connect");
        sr_db::migrate(&pool).await.expect("migrate");
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let w = ((std::process::id() % 4) * 4) as u8;
        let ids = SnowflakeGenerator::new(clock.clone(), w, w).expect("ids");
        let svc = ChatService::new(
            PgChatRepo::new(pool.clone()),
            clock.clone(),
            SnowflakeGenerator::new(clock.clone(), w + 16, w + 16).expect("ids"),
            ChatLimits::default(),
        );
        let (owner, modr, member, stranger) = (
            account(&pool, &ids).await,
            account(&pool, &ids).await,
            account(&pool, &ids).await,
            account(&pool, &ids).await,
        );
        let bp = svc.create_guild(owner, "Audience Club").await.unwrap();
        let (guild, general) = (bp.guild.id, bp.channels[2].id);
        let other = svc.create_guild(owner, "Elsewhere").await.unwrap();
        for u in [modr, member] {
            sqlx::query("INSERT INTO guild_members (guild_id, user_id) VALUES ($1, $2)")
                .bind(guild.get() as i64)
                .bind(u.get() as i64)
                .execute(&pool)
                .await
                .unwrap();
        }
        let mods = svc
            .create_role(
                owner,
                guild,
                NewRole {
                    name: Some("mods".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        sqlx::query("INSERT INTO member_roles (guild_id, user_id, role_id) VALUES ($1, $2, $3)")
            .bind(guild.get() as i64)
            .bind(modr.get() as i64)
            .bind(mods.id.get() as i64)
            .execute(&pool)
            .await
            .unwrap();
        let dir = PgGuildDirectory::new(pool.clone(), clock.clone());
        let everyone = [owner, modr, member, stranger];
        let set = |v: &[UserId]| v.iter().copied().collect::<HashSet<_>>();
        let per_user = |ch: ChannelId| {
            let dir = &dir;
            async move {
                let mut out = HashSet::new();
                for u in everyone {
                    if dir.can_view_channel(u, guild, ch).await {
                        out.insert(u);
                    }
                }
                out
            }
        };

        // Open channel: every member, not the stranger.
        let open = dir
            .dispatch_audience(guild, Some(general), None, &everyone)
            .await;
        assert_eq!(open, set(&[owner, modr, member]));
        assert_eq!(open, per_user(general).await);

        // Only the role may look: the owner bypasses, the plain member drops out.
        for o in [
            Overwrite {
                id: guild.snowflake(),
                kind: OverwriteKind::Role,
                allow: Permissions::empty(),
                deny: Permissions::VIEW_CHANNEL,
            },
            Overwrite {
                id: mods.id.snowflake(),
                kind: OverwriteKind::Role,
                allow: Permissions::VIEW_CHANNEL,
                deny: Permissions::empty(),
            },
        ] {
            svc.set_overwrite(owner, general, o).await.unwrap();
        }
        let closed = dir
            .dispatch_audience(guild, Some(general), None, &everyone)
            .await;
        assert_eq!(closed, set(&[owner, modr]));
        assert_eq!(closed, per_user(general).await);
        // The batched overwrite read (GUILD_CREATE) agrees with the per-channel one.
        let others: Vec<ChannelId> = bp.channels.iter().map(|c| c.id).collect();
        let batched = dir.chat.get_overwrites_of(&others).await.unwrap();
        assert_eq!(batched.len(), others.len());
        for c in &others {
            let mut one = dir.chat.get_overwrites(*c).await.unwrap();
            let mut many = batched[c].clone();
            one.sort_by_key(|o| o.id);
            many.sort_by_key(|o| o.id);
            assert_eq!(one, many);
        }
        assert_eq!(batched[&general].len(), 2);
        let payload = dir.guild_payload(owner, guild).await;
        let ch = payload["channels"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == general.to_string())
            .unwrap();
        assert_eq!(ch["permission_overwrites"].as_array().unwrap().len(), 2);

        // A guild-level permission, with and without a channel.
        let manage = dir
            .dispatch_audience(guild, None, Some(Permissions::MANAGE_GUILD), &everyone)
            .await;
        assert_eq!(manage, set(&[owner]));
        for u in everyone {
            assert_eq!(
                manage.contains(&u),
                dir.has_guild_permission(u, guild, Permissions::MANAGE_GUILD)
                    .await
            );
        }
        let both = dir
            .dispatch_audience(
                guild,
                Some(general),
                Some(Permissions::VIEW_CHANNEL),
                &everyone,
            )
            .await;
        assert_eq!(both, set(&[owner, modr]));

        // A channel of another guild, an unknown guild and nobody asked: nobody.
        let foreign = other.channels[2].id;
        assert!(
            dir.dispatch_audience(guild, Some(foreign), None, &everyone)
                .await
                .is_empty()
        );
        assert!(
            dir.dispatch_audience(
                GuildId::new(1),
                None,
                Some(Permissions::VIEW_CHANNEL),
                &everyone
            )
            .await
            .is_empty()
        );
        assert!(
            dir.dispatch_audience(guild, Some(general), None, &[])
                .await
                .is_empty()
        );
        // The batched member read leaves out non-members.
        let found = dir.chat.get_members(guild, &everyone).await.unwrap();
        assert_eq!(
            found.iter().map(|m| m.user_id).collect::<HashSet<_>>(),
            set(&[owner, modr, member])
        );
        assert!(
            found
                .iter()
                .find(|m| m.user_id == modr)
                .unwrap()
                .role_ids
                .contains(&mods.id)
        );
    }

    /// Age-restricted channels (and threads of them), GUILD_CREATE without the system user,
    /// and the startup sweep of stale temporary memberships (D-188, D-199, D-200).
    #[tokio::test]
    #[ignore = "needs SR_TEST_DATABASE_URL"]
    async fn age_gate_system_member_and_temporary_sweep() {
        use sr_chat::{ChatLimits, ChatService};
        use sr_events::InProcessBus;
        let url = std::env::var("SR_TEST_DATABASE_URL").expect("SR_TEST_DATABASE_URL must be set");
        let pool = sr_db::connect(&sr_db::DbConfig::new(url))
            .await
            .expect("connect");
        sr_db::migrate(&pool).await.expect("migrate");
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        // w and w + 16 must both stay within the 0..=31 worker range for every pid.
        let w = ((std::process::id() % 4) * 4) as u8 + 1;
        let ids = SnowflakeGenerator::new(clock.clone(), w, w).expect("ids");
        let svc = ChatService::new(
            PgChatRepo::new(pool.clone()),
            clock.clone(),
            SnowflakeGenerator::new(clock.clone(), w + 16, w + 16).expect("ids"),
            ChatLimits::default(),
        );
        let (owner, system, guest) = (
            account(&pool, &ids).await,
            account(&pool, &ids).await,
            account(&pool, &ids).await,
        );
        sqlx::query("UPDATE accounts SET flags = flags | 1 WHERE id = $1")
            .bind(system.get() as i64)
            .execute(&pool)
            .await
            .unwrap();
        let bp = svc.create_guild(owner, "Gate Club").await.unwrap();
        let (guild, general) = (bp.guild.id, bp.channels[2].id);
        for (u, temporary) in [(system, false), (guest, true)] {
            sqlx::query(
                "INSERT INTO guild_members (guild_id, user_id, temporary) VALUES ($1, $2, $3)",
            )
            .bind(guild.get() as i64)
            .bind(u.get() as i64)
            .bind(temporary)
            .execute(&pool)
            .await
            .unwrap();
        }
        let dir = PgGuildDirectory::new(pool.clone(), clock.clone());

        // The age gate: a channel and a thread under it (types 10..12 inherit the parent).
        assert!(!dir.channel_age_restricted(general).await);
        sqlx::query("UPDATE channels SET nsfw = TRUE WHERE id = $1")
            .bind(general.get() as i64)
            .execute(&pool)
            .await
            .unwrap();
        assert!(dir.channel_age_restricted(general).await);
        let thread = ids.generate();
        sqlx::query(
            "INSERT INTO channels (id, guild_id, type, name, parent_id) VALUES ($1, $2, 11, 't', $3)",
        )
        .bind(thread.get() as i64)
        .bind(guild.get() as i64)
        .bind(general.get() as i64)
        .execute(&pool)
        .await
        .unwrap();
        assert!(
            dir.channel_age_restricted(ChannelId::new(thread.get()))
                .await
        );

        // GUILD_CREATE members leave the system user out.
        let body = dir.guild_payload(owner, guild).await;
        let listed: Vec<&str> = body["members"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m.pointer("/user/id")?.as_str())
            .collect();
        assert!(listed.contains(&owner.to_string().as_str()));
        assert!(!listed.contains(&system.to_string().as_str()));
        // Discord's GUILD_CREATE fields that typed libraries require (serenity's `Guild`).
        for k in ["emojis", "stickers", "guild_scheduled_events"] {
            assert!(body[k].is_array(), "{k} missing: {body}");
        }
        // The system user is not counted, as in the member list.
        assert_eq!(body["member_count"], json!(2));
        assert_eq!(body["premium_tier"], json!(0));
        assert!(body["joined_at"].is_string(), "the viewer's joined_at");

        // The sweep removes the temporary member nobody is connected as.
        let bus = Arc::new(InProcessBus::new());
        let joiner = Arc::new(sr_api::routes::settings::InviteMemberJoiner::new(
            Arc::new(sr_db::invite_join::PgInviteJoinRepo::new(pool.clone())),
            Arc::new(PgChatRepo::new(pool.clone())),
            bus,
        ));
        let tm = TemporaryMembers::new(joiner, std::time::Duration::from_secs(60));
        assert_eq!(tm.sweep(&pool).await, 1);
        let left: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM guild_members WHERE guild_id = $1 AND user_id = $2",
        )
        .bind(guild.get() as i64)
        .bind(guest.get() as i64)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(left, 0);
    }
}
