//! Collaborators of the message endpoints. Registered on the composition root as
//! an [`AppState`](crate::AppState) extension and read with [`crate::routes::Ext`].

use super::error::{MsgError, MsgResult};
use super::store::MessageStore;
use crate::routes::settings::{
    AutoModGate, AutoModVerdict, MessageCheck, SettingsDeps, alert_execution_payload,
};
use async_trait::async_trait;
use moka::future::Cache;
use sr_chat::message_hooks::MessageHooks;
use sr_chat::message_rules::{DeletePlan, EditMessageInput, EditPlan, RestorePlan};
use sr_chat::perms::dm_permissions;
use sr_chat::repo::{ChatRepository, UserLookup};
use sr_chat::{
    Channel, ChatError, ChatLimits, ChatResult, ChatService, Message, Role, SendMessage,
};
use sr_core::permissions::Permissions;
use sr_core::snowflake::SnowflakeError;
use sr_core::{
    ApiError, AttachmentId, ChannelId, Clock, ErrorCode, GuildId, MessageId, Snowflake,
    SnowflakeGenerator, UserId,
};
use sr_events::{DomainEvent, EventBus, Topic};
use sr_storage::ObjectStorage;
use sr_storage::cdn::CdnSigner;
use sr_storage::upload::SizePolicy;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// Upload size entitlement (donor perks and server level, doc 08, D-238). `guild` is the server
/// of the channel, `None` in DMs and groups (the member's perk alone). The result is clamped
/// to `SizePolicy` bounds by the caller.
#[async_trait]
pub trait UploadEntitlements: Send + Sync {
    async fn max_upload_bytes(&self, user: UserId, guild: Option<GuildId>) -> u64;
}

/// The size policy the two upload settings in a list of platform settings give (`GET /admin/settings`, D-662):
/// a missing, non-numeric or out-of-range entry keeps the default.
pub fn size_policy_from_settings(views: &[sr_admin::SettingView]) -> SizePolicy {
    use sr_admin::settings as k;
    let get = |key: &str| {
        views
            .iter()
            .find(|v| v.key == key)
            .and_then(|v| v.value.as_i64())
    };
    SizePolicy::from_settings(
        get(k::UPLOADS_STANDARD_LIMIT),
        get(k::RETENTION_LARGE_FILE_DAYS),
    )
}

/// What the message pipeline needs to know about a viewer to apply their safety settings
/// (D-230): the `sensitive_media` preferences and who their friends are. Implemented by the
/// social routes so the message path need not know about `SocialService`.
#[async_trait]
pub trait ViewerSafety: Send + Sync {
    async fn sensitive_view(
        &self,
        viewer: UserId,
    ) -> (
        sr_chat::social::safety::SensitiveMedia,
        std::collections::HashSet<UserId>,
    );
}

/// The same limit for everyone.
#[derive(Debug, Clone, Copy)]
pub struct FixedEntitlements(pub u64);

#[async_trait]
impl UploadEntitlements for FixedEntitlements {
    async fn max_upload_bytes(&self, _user: UserId, _guild: Option<GuildId>) -> u64 {
        self.0
    }
}

/// Tells DM recipients about a conversation the first time it reaches them (a
/// user-scoped `CHANNEL_CREATE`), implemented by the social routes so the message
/// path need not know about `SocialService`.
#[async_trait]
pub trait DmAnnouncer: Send + Sync {
    /// Recipients (never `author`) who must be told, decided BEFORE the message is
    /// stored because storing it reopens closed DMs. `first_message` is true when
    /// the channel has no messages yet.
    async fn plan(&self, channel: ChannelId, author: UserId, first_message: bool) -> Vec<UserId>;
    /// Send each of `users` the channel object as they see it.
    async fn announce(&self, channel: ChannelId, users: &[UserId]);
}

/// Whether a 1:1 DM is closed to `user` by a block in either direction (SEC-AUD-003),
/// implemented by the social routes. Group DMs are never closed by a block (Discord).
#[async_trait]
pub trait DmSendGate: Send + Sync {
    /// True when `user` may not act (send, react, vote, ring) in 1:1 DM `channel`.
    async fn dm_closed(&self, channel: ChannelId, user: UserId) -> bool;

    /// [`Self::dm_closed`] that tells a failed read apart from a block, so a scheduled send can try again
    /// (D-1054). The default cannot, and answers what `dm_closed` answers.
    async fn try_dm_closed(&self, channel: ChannelId, user: UserId) -> Result<bool, String> {
        Ok(self.dm_closed(channel, user).await)
    }
}

/// What posting needs to know about an account (D-1054, D-1070).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PosterFacts {
    /// The account is `active`: not banned, deactivated or deleted.
    pub active: bool,
    /// A platform timeout or a case freeze is in force (MOD-GRD-001).
    pub restricted: bool,
    pub email_verified: bool,
    pub created_at_ms: i64,
    /// A confirmed authenticator app or a passkey.
    pub two_factor: bool,
}

/// Where [`PosterFacts`] come from: the database in the server, a table in tests.
#[async_trait]
pub trait PosterStanding: Send + Sync {
    async fn facts(&self, user: UserId) -> Result<PosterFacts, String>;
}

/// Why a member may not post.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostRefusal {
    AccountInactive,
    Restricted,
    DmClosed,
    EmailUnverified,
    AccountTooNew,
    MembershipTooNew,
    TwoFactorMissing,
    /// A check could not be read: nothing is posted, and a scheduled send is tried again.
    Unavailable(String),
}

impl PostRefusal {
    fn code(&self) -> ErrorCode {
        match self {
            Self::AccountInactive => ErrorCode::MissingAccess,
            Self::Restricted => ErrorCode::SrAccountRestricted,
            Self::DmClosed => ErrorCode::CannotSendMessagesToUser,
            Self::EmailUnverified | Self::AccountTooNew | Self::MembershipTooNew => {
                ErrorCode::VerifyAccount
            }
            Self::TwoFactorMissing => ErrorCode::TwoFactorRequired,
            Self::Unavailable(_) => ErrorCode::ApiResourceOverloaded,
        }
    }

    /// The text the composer shows.
    pub fn message(&self) -> &'static str {
        match self {
            Self::EmailUnverified => "This server needs a verified email before you can post.",
            Self::AccountTooNew => {
                "Your account is too new to post here. Try again in a few minutes."
            }
            Self::MembershipTooNew => {
                "You can post here after you have been a member for 10 minutes."
            }
            Self::TwoFactorMissing => {
                "This server needs two-factor authentication before you can post."
            }
            other => other.code().message(),
        }
    }
}

impl From<PostRefusal> for MsgError {
    fn from(r: PostRefusal) -> Self {
        if let PostRefusal::Unavailable(e) = &r {
            tracing::error!(error = %e, "a posting check failed; refusing the post");
        }
        Self::Api(ApiError::with_message(r.code(), r.message()))
    }
}

/// Verification Level Medium: how old an account must be (D-1070).
const MIN_ACCOUNT_AGE_MS: i64 = 5 * 60 * 1000;
/// Verification Level High: how long ago the member must have joined.
const MIN_MEMBERSHIP_MS: i64 = 10 * 60 * 1000;

/// Object-safe view of the `ChatService` operations used here.
#[async_trait]
trait ChatOps: Send + Sync {
    async fn send(&self, a: UserId, c: ChannelId, r: SendMessage) -> ChatResult<Message>;
    async fn send_resolved(
        &self,
        a: UserId,
        c: sr_chat::ResolvedChannel,
        r: SendMessage,
    ) -> ChatResult<Message>;
    async fn edit(
        &self,
        u: UserId,
        c: ChannelId,
        m: MessageId,
        i: EditMessageInput,
    ) -> ChatResult<EditPlan>;
    async fn delete(&self, u: UserId, c: ChannelId, m: MessageId) -> ChatResult<DeletePlan>;
    async fn bulk(&self, u: UserId, c: ChannelId, ids: &[MessageId])
    -> ChatResult<Vec<DeletePlan>>;
    async fn restore(
        &self,
        u: UserId,
        c: ChannelId,
        m: MessageId,
        platform: bool,
    ) -> ChatResult<RestorePlan>;
    async fn moderate(&self, u: UserId, c: ChannelId, m: MessageId) -> ChatResult<Message>;
    async fn pin(&self, u: UserId, c: ChannelId, m: MessageId) -> ChatResult<()>;
    async fn unpin(&self, u: UserId, c: ChannelId, m: MessageId) -> ChatResult<()>;
}

#[async_trait]
impl<R: ChatRepository + 'static> ChatOps for ChatService<R> {
    async fn send(&self, a: UserId, c: ChannelId, r: SendMessage) -> ChatResult<Message> {
        self.send_message(a, c, r).await
    }
    async fn send_resolved(
        &self,
        a: UserId,
        c: sr_chat::ResolvedChannel,
        r: SendMessage,
    ) -> ChatResult<Message> {
        ChatService::send_resolved(self, a, c, r).await
    }
    async fn edit(
        &self,
        u: UserId,
        c: ChannelId,
        m: MessageId,
        i: EditMessageInput,
    ) -> ChatResult<EditPlan> {
        self.edit_message(u, c, m, i).await
    }
    async fn delete(&self, u: UserId, c: ChannelId, m: MessageId) -> ChatResult<DeletePlan> {
        self.delete_message(u, c, m).await
    }
    async fn bulk(
        &self,
        u: UserId,
        c: ChannelId,
        ids: &[MessageId],
    ) -> ChatResult<Vec<DeletePlan>> {
        self.bulk_delete(u, c, ids).await
    }
    async fn restore(
        &self,
        u: UserId,
        c: ChannelId,
        m: MessageId,
        platform: bool,
    ) -> ChatResult<RestorePlan> {
        self.restore_message(u, c, m, platform).await
    }
    async fn moderate(&self, u: UserId, c: ChannelId, m: MessageId) -> ChatResult<Message> {
        self.authorize_moderation(u, c, m).await
    }
    async fn pin(&self, u: UserId, c: ChannelId, m: MessageId) -> ChatResult<()> {
        self.pin_message(u, c, m).await
    }
    async fn unpin(&self, u: UserId, c: ChannelId, m: MessageId) -> ChatResult<()> {
        self.unpin_message(u, c, m).await
    }
}

/// A channel resolved for one user.
pub struct Access {
    pub channel: Channel,
    pub perms: Permissions,
    pub roles: Vec<Role>,
    /// The guild row of a guild channel (read for the permissions anyway; the send reuses it).
    pub guild: Option<sr_chat::domain::Guild>,
}

impl Access {
    /// 403 `Missing Access` unless the channel is visible.
    pub fn require_view(&self) -> MsgResult<()> {
        if self.perms.has(Permissions::VIEW_CHANNEL) {
            Ok(())
        } else {
            Err(ChatError::MissingAccess.into())
        }
    }

    pub fn require(&self, needed: Permissions) -> MsgResult<()> {
        self.require_view()?;
        if self.perms.has(needed) {
            Ok(())
        } else {
            Err(ChatError::MissingPermissions.into())
        }
    }
}

/// Lifetime of a signed attachment URL (open question 153).
pub const ATTACHMENT_URL_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// How long a nonce keeps deduplicating (open question 97: a 5-minute window).
pub const NONCE_WINDOW: Duration = Duration::from_secs(5 * 60);

/// Cached `(channel, author, nonce) -> message` lookups for the nonce window.
type NonceCache = Cache<(u64, u64, String), u64>;

pub struct MessagesDeps {
    chat: Arc<dyn ChatOps>,
    pub repo: Arc<dyn ChatRepository>,
    pub store: Arc<dyn MessageStore>,
    pub storage: Arc<dyn ObjectStorage>,
    /// Display fields for message authors and mentions (open question 157).
    pub users: Arc<dyn UserLookup>,
    bus: Arc<dyn EventBus>,
    clock: Arc<dyn Clock>,
    ids: SnowflakeGenerator<Arc<dyn Clock>>,
    entitlements: Arc<dyn UploadEntitlements>,
    nonces: NonceCache,
    cdn: Option<CdnSigner>,
    dm_announcer: Option<Arc<dyn DmAnnouncer>>,
    dm_gate: Option<Arc<dyn DmSendGate>>,
    /// Account facts for the Verification Level and unattended sends; set once by the composition root.
    standing: OnceLock<Arc<dyn PosterStanding>>,
    /// Source of the 18+ confirmation for age-restricted channels (D-032).
    age: Option<Arc<dyn crate::routes::search::AgeGate>>,
    safety: Option<Arc<dyn ViewerSafety>>,
    audit: Option<Arc<dyn crate::routes::guilds::backend::AuditSink>>,
    pub limits: ChatLimits,
    /// The size policy at startup; the live one (below) replaces it when the operator edits the settings.
    pub size_policy: SizePolicy,
    /// The size policy the operator's `uploads.standard_limit_bytes` and `retention.large_file_days` settings
    /// give, following edits without a restart (D-662). Read through [`MessagesDeps::policy`].
    live_size_policy: Option<tokio::sync::watch::Receiver<SizePolicy>>,
    /// How long a nonce keeps deduplicating (Discord: a few minutes).
    pub nonce_window_ms: i64,
    pub upload_url_ttl: Duration,
    /// Resumable multipart uploads for files above the multipart threshold (LNG-CMP-007);
    /// without it every file is one presigned PUT.
    pub multipart: Option<sr_library::MultipartWiring>,
    /// Polls, stickers and link previews (see [`super::rich`]).
    pub rich: super::rich::RichDeps,
}

impl MessagesDeps {
    /// `repo` must be a cheap handle (`Clone`) because the chat service owns one copy
    /// and the routes keep another. `worker`/`process` identify this node's snowflake
    /// generator; attachment ids use `process + 1 (mod 32)` so they never collide with
    /// message ids minted by the chat service. `hooks` run after each stored message
    /// (open questions 114 and 117).
    #[allow(clippy::too_many_arguments)]
    pub fn new<R: ChatRepository + Clone + 'static>(
        repo: R,
        store: Arc<dyn MessageStore>,
        storage: Arc<dyn ObjectStorage>,
        bus: Arc<dyn EventBus>,
        entitlements: Arc<dyn UploadEntitlements>,
        users: Arc<dyn UserLookup>,
        hooks: Option<Arc<dyn MessageHooks>>,
        clock: Arc<dyn Clock>,
        worker: u8,
        process: u8,
    ) -> Result<Self, SnowflakeError> {
        let limits = ChatLimits::default();
        let chat_ids = SnowflakeGenerator::new(clock.clone(), worker, process)?;
        let ids = SnowflakeGenerator::new(clock.clone(), worker, (process + 1) % 32)?;
        let mut chat = ChatService::new(repo.clone(), clock.clone(), chat_ids, limits);
        if let Some(h) = hooks {
            chat = chat.with_hooks(h);
        }
        Ok(Self {
            chat: Arc::new(chat),
            repo: Arc::new(repo),
            store,
            storage,
            users,
            bus,
            clock,
            ids,
            entitlements,
            nonces: Cache::builder().time_to_live(NONCE_WINDOW).build(),
            cdn: None,
            dm_announcer: None,
            dm_gate: None,
            standing: OnceLock::new(),
            age: None,
            safety: None,
            audit: None,
            limits,
            size_policy: SizePolicy::default(),
            live_size_policy: None,
            nonce_window_ms: i64::try_from(NONCE_WINDOW.as_millis()).unwrap_or(i64::MAX),
            upload_url_ttl: Duration::from_secs(15 * 60),
            multipart: None,
            rich: super::rich::RichDeps::default(),
        })
    }

    /// Sign attachment URLs with the server secret (open question 153). Without a
    /// signer the relative paths are returned unchanged.
    pub fn with_cdn_signer(mut self, signer: CdnSigner) -> Self {
        self.cdn = Some(signer);
        self
    }

    /// Write moderator message actions (pin, unpin, delete, bulk delete) to the guild
    /// audit log (LNG-SSET-056).
    pub fn with_audit(mut self, sink: Arc<dyn crate::routes::guilds::backend::AuditSink>) -> Self {
        self.audit = Some(sink);
        self
    }

    /// Record `action` in `guild`'s audit log; a no-op for DMs or without a sink.
    pub async fn audit(
        &self,
        guild: Option<sr_core::GuildId>,
        actor: UserId,
        action: sr_chat::settings::audit::AuditAction,
        target_id: Option<u64>,
        options: serde_json::Value,
    ) {
        if let (Some(sink), Some(guild)) = (&self.audit, guild) {
            sink.record_with_options(guild, actor, action, target_id, options)
                .await;
        }
    }

    /// [`Self::audit`] with changes and a reason (a moderation case writes `case:<id>`, N-21).
    pub async fn audit_with_reason(
        &self,
        guild: Option<sr_core::GuildId>,
        actor: UserId,
        action: sr_chat::settings::audit::AuditAction,
        target_id: Option<u64>,
        changes: Vec<sr_chat::settings::audit::AuditChange>,
        reason: &str,
    ) {
        if let (Some(sink), Some(guild)) = (&self.audit, guild) {
            sink.record(guild, actor, action, target_id, changes, Some(reason))
                .await;
        }
    }

    /// Announce DMs to recipients who have not heard of them (see [`DmAnnouncer`]).
    pub fn with_dm_announcer(mut self, announcer: Arc<dyn DmAnnouncer>) -> Self {
        self.dm_announcer = Some(announcer);
        self
    }

    /// Refuse writes into a 1:1 DM that a block closes (SEC-AUD-003).
    pub fn with_dm_gate(mut self, gate: Arc<dyn DmSendGate>) -> Self {
        self.dm_gate = Some(gate);
        self
    }

    /// Discord's 50007 when `acc` is a 1:1 DM closed to `user` by a block in either
    /// direction. Guild channels and group DMs always pass. Editing or deleting one's own
    /// old messages does not call this, as on Discord.
    pub async fn require_dm_open(&self, acc: &Access, user: UserId) -> MsgResult<()> {
        if acc.channel.guild_id.is_none()
            && let Some(g) = &self.dm_gate
            && g.dm_closed(acc.channel.id, user).await
        {
            return Err(ErrorCode::CannotSendMessagesToUser.into());
        }
        Ok(())
    }

    /// Where the Verification Level (D-1070) and unattended sends (D-1054) read account facts. Callable on a
    /// shared handle; only the first call counts. Without one, neither check applies.
    pub fn set_poster_standing(&self, standing: Arc<dyn PosterStanding>) {
        if self.standing.set(standing).is_err() {
            tracing::warn!("the poster standing was already set");
        }
    }

    /// The account half of "may this member post": what authentication and the posting-route gate check for a
    /// live request, for a send made without one (a scheduled message).
    pub async fn require_account_may_post(&self, user: UserId) -> Result<(), PostRefusal> {
        let Some(standing) = self.standing.get() else {
            return Ok(());
        };
        let facts = standing
            .facts(user)
            .await
            .map_err(PostRefusal::Unavailable)?;
        if !facts.active {
            return Err(PostRefusal::AccountInactive);
        }
        if facts.restricted {
            return Err(PostRefusal::Restricted);
        }
        Ok(())
    }

    /// The one "may this member post here" check of every way to post (D-1070): a block in a 1:1 DM, and the
    /// server's Verification Level. The owner, members with a role and bots are exempt from the level.
    pub async fn may_post(&self, acc: &Access, user: UserId) -> Result<(), PostRefusal> {
        let Some(gid) = acc.channel.guild_id else {
            if let Some(g) = &self.dm_gate {
                let closed = g
                    .try_dm_closed(acc.channel.id, user)
                    .await
                    .map_err(PostRefusal::Unavailable)?;
                if closed {
                    return Err(PostRefusal::DmClosed);
                }
            }
            return Ok(());
        };
        let Some(guild) = &acc.guild else {
            return Ok(());
        };
        let level = guild.verification_level;
        if level == 0 || guild.owner_id == user {
            return Ok(());
        }
        let Some(standing) = self.standing.get() else {
            return Ok(());
        };
        let Some(member) = self
            .repo
            .get_member(gid, user)
            .await
            .map_err(|e| PostRefusal::Unavailable(e.to_string()))?
        else {
            // Not a member: the permission check refuses the send.
            return Ok(());
        };
        if !member.role_ids.is_empty() {
            return Ok(());
        }
        let users = self
            .users
            .users(&[user])
            .await
            .map_err(|e| PostRefusal::Unavailable(e.to_string()))?;
        if users.iter().any(|u| u.bot) {
            return Ok(());
        }
        let facts = standing
            .facts(user)
            .await
            .map_err(PostRefusal::Unavailable)?;
        let now = self.now_ms();
        if !facts.email_verified {
            return Err(PostRefusal::EmailUnverified);
        }
        if level >= 2 && now.saturating_sub(facts.created_at_ms) < MIN_ACCOUNT_AGE_MS {
            return Err(PostRefusal::AccountTooNew);
        }
        if level >= 3 && now.saturating_sub(member.joined_at_ms) < MIN_MEMBERSHIP_MS {
            return Err(PostRefusal::MembershipTooNew);
        }
        if level >= 4 && !facts.two_factor {
            return Err(PostRefusal::TwoFactorMissing);
        }
        Ok(())
    }

    /// AutoMod (LNG-SSET-059/060) for anything a person publishes: a new or edited message, a thread name, a
    /// forum post, a suggestion, a scheduled send. A blocking rule answers Discord's 200000 and its alerts go
    /// out; the caller publishes the alerts of an allowed text with [`Self::publish_automod_alerts`] once it is
    /// stored. A failing check lets the text through and is logged: AutoMod is a filter, not a security
    /// boundary.
    pub async fn screen_automod(
        &self,
        gate: &dyn AutoModGate,
        settings: Option<&SettingsDeps>,
        check: &MessageCheck,
    ) -> MsgResult<Option<AutoModVerdict>> {
        match gate.evaluate(check).await {
            Ok(v) if v.block.is_some() => {
                self.publish_automod_alerts(settings, check.guild, &v, None)
                    .await;
                Err(ErrorCode::AutoModBlocked.into())
            }
            Ok(v) => Ok(Some(v)),
            Err(e) => {
                tracing::warn!(status = e.0.status(), "AutoMod check failed; allowing");
                Ok(None)
            }
        }
    }

    /// Announce each `send_alert_message` action of `verdict` as an `AUTO_MODERATION_ACTION_EXECUTION` event
    /// (blocks are announced by the gate). `message` is `None` when the text was blocked.
    pub async fn publish_automod_alerts(
        &self,
        settings: Option<&SettingsDeps>,
        guild: GuildId,
        verdict: &AutoModVerdict,
        message: Option<MessageId>,
    ) {
        for alert in &verdict.alerts {
            self.publish(DomainEvent::AutoModActionExecuted {
                guild,
                payload: alert_execution_payload(guild, alert, message),
            })
            .await;
            // D-244: the alert is also a message with moderation buttons in the alert channel.
            if let Some(s) = settings {
                crate::routes::settings::alerts::post_automod_alert(
                    s,
                    self,
                    guild,
                    alert,
                    message.is_none(),
                    message,
                )
                .await;
            }
        }
    }

    /// Gate age-restricted (NSFW) guild channels behind the account's 18+ answer
    /// (D-032, LNG-CHN-006). Without a gate every channel is open.
    pub fn with_age_gate(mut self, age: Arc<dyn crate::routes::search::AgeGate>) -> Self {
        self.age = Some(age);
        self
    }

    /// Recipients that need a `CHANNEL_CREATE` for this send; call before storing.
    pub async fn plan_dm_announce(&self, channel: &Channel, author: UserId) -> Vec<UserId> {
        match &self.dm_announcer {
            Some(a) if channel.guild_id.is_none() => {
                a.plan(channel.id, author, channel.last_message_id.is_none())
                    .await
            }
            _ => Vec::new(),
        }
    }

    /// Deliver the announcements planned by [`Self::plan_dm_announce`].
    pub async fn announce_dm(&self, channel: ChannelId, users: &[UserId]) {
        if let Some(a) = &self.dm_announcer
            && !users.is_empty()
        {
            a.announce(channel, users).await;
        }
    }

    /// Give the third-party images of embed JSON a `proxy_url` (D-176, F-09). A
    /// no-op without a signer. Applied when a message is rendered, so a rotated
    /// key or a changed proxy needs no data migration.
    pub fn proxy_embed_images(&self, embeds: &mut [serde_json::Value]) {
        if let Some(signer) = &self.cdn {
            crate::routes::cdn::external::proxy_embed_images(embeds, signer);
        }
    }

    /// The image-proxy path of a third-party image URL, or `None` without a signer or for a
    /// URL that is not absolute http(s). The viewer never fetches the original directly.
    pub fn proxy_external_image(&self, url: &str) -> Option<String> {
        self.cdn.as_ref().and_then(|s| s.external_path(url))
    }

    /// `path?ex=..&sig=..` valid for 24 hours from now, when a signer is installed.
    pub fn sign_attachment_url(&self, path: &str) -> String {
        self.sign_url_for(path, ATTACHMENT_URL_TTL)
    }

    /// `path?ex=..&sig=..` valid for `ttl` from now, when a signer is installed.
    pub fn sign_url_for(&self, path: &str, ttl: Duration) -> String {
        match &self.cdn {
            Some(signer) => {
                let now_s = u64::try_from(self.now_ms().div_euclid(1000)).unwrap_or(0);
                signer.signed_url(path, now_s + ttl.as_secs())
            }
            None => path.to_owned(),
        }
    }

    /// A message this author sent with `nonce` in the window, if any (open question
    /// 97: the cache answers first, the store index is the fallback). Cache hits are
    /// checked against the injected clock using the message's snowflake time.
    pub async fn find_nonce(
        &self,
        channel: ChannelId,
        author: UserId,
        nonce: &str,
    ) -> MsgResult<Option<MessageId>> {
        let key = (channel.get(), author.get(), nonce.to_owned());
        let now = self.now_ms();
        if let Some(id) = self.nonces.get(&key).await {
            let id = MessageId::new(id);
            if now - id.snowflake().unix_ms() < self.nonce_window_ms {
                return Ok(Some(id));
            }
        }
        let found = self
            .store
            .find_nonce(channel, author, nonce, now - self.nonce_window_ms)
            .await?;
        if let Some(id) = found {
            self.nonces.insert(key, id.get()).await;
        }
        Ok(found)
    }

    /// Remember a freshly created message's nonce for the window.
    pub async fn remember_nonce(
        &self,
        channel: ChannelId,
        author: UserId,
        nonce: &str,
        message: MessageId,
    ) -> MsgResult<()> {
        self.store
            .put_nonce(channel, author, nonce, message, self.now_ms())
            .await?;
        self.nonces
            .insert(
                (channel.get(), author.get(), nonce.to_owned()),
                message.get(),
            )
            .await;
        Ok(())
    }

    pub fn now_ms(&self) -> i64 {
        self.clock.now_unix_ms()
    }

    pub fn next_id(&self) -> Snowflake {
        self.ids.generate()
    }

    pub fn next_attachment_id(&self) -> AttachmentId {
        AttachmentId::from(self.ids.generate())
    }

    pub async fn upload_limit(&self, user: UserId, guild: Option<GuildId>) -> u64 {
        self.entitlements.max_upload_bytes(user, guild).await
    }

    /// The largest file `user` may upload in `guild` (`None`: DMs and groups): the same number
    /// the 413 check uses (the entitlement, clamped to the size policy). Sent to clients as
    /// `sr_max_upload_bytes` on `GET /guilds/{id}` and `GET /users/@me/channels` only (D-233,
    /// D-238); a change arrives as `SR_ENTITLEMENT_UPDATE`.
    pub async fn effective_upload_limit(&self, user: UserId, guild: Option<GuildId>) -> u64 {
        self.policy()
            .effective_limit(self.upload_limit(user, guild).await)
    }

    /// The size policy in force now: the live one when the composition root registered it, else the startup one.
    pub fn policy(&self) -> SizePolicy {
        self.live_size_policy
            .as_ref()
            .map_or(self.size_policy, |rx| *rx.borrow())
    }

    /// Follow the operator's upload settings (D-662): a change applies to the next upload.
    pub fn with_live_size_policy(mut self, rx: tokio::sync::watch::Receiver<SizePolicy>) -> Self {
        self.live_size_policy = Some(rx);
        self
    }

    /// The server a channel belongs to (`None` for DMs, groups and unknown channels).
    pub async fn channel_guild(&self, channel: ChannelId) -> Option<GuildId> {
        match self.repo.get_channel(channel).await {
            Ok(Some(c)) => c.guild_id,
            _ => None,
        }
    }

    /// The viewer-safety source (sensitive-media settings and friends, D-230).
    pub fn with_viewer_safety(mut self, s: Arc<dyn ViewerSafety>) -> Self {
        self.safety = Some(s);
        self
    }

    /// Apply the viewer's sensitive-media settings to rendered messages (REST list, get, search,
    /// pins): the same `sr_chat::sensitive::apply` the gateway uses per session.
    pub async fn apply_sensitive(
        &self,
        viewer: UserId,
        msgs: &[sr_chat::Message],
        out: &mut [super::model::MessageObject],
    ) {
        let Some(safety) = &self.safety else { return };
        if !out.iter().any(|o| !o.attachments.is_empty()) {
            return;
        }
        let (prefs, friends) = safety.sensitive_view(viewer).await;
        let mut restricted: std::collections::HashMap<sr_core::ChannelId, bool> =
            std::collections::HashMap::new();
        for (m, o) in msgs.iter().zip(out.iter_mut()) {
            if o.attachments.is_empty() {
                continue;
            }
            let relation = if m.author_id == viewer || o.author.bot {
                sr_chat::sensitive::Relation::Exempt
            } else if friends.contains(&m.author_id) {
                sr_chat::sensitive::Relation::Friend
            } else {
                sr_chat::sensitive::Relation::Other
            };
            let dm = m.guild_id.is_none();
            let age_restricted = if dm {
                false
            } else if let Some(v) = restricted.get(&m.channel_id) {
                *v
            } else {
                let v = self.channel_age_restricted(m.channel_id).await;
                restricted.insert(m.channel_id, v);
                v
            };
            let ctx = sr_chat::sensitive::ChannelCtx { dm, age_restricted };
            sr_chat::sensitive::apply(&prefs, relation, &ctx, &mut o.attachments);
        }
    }

    /// Whether the channel, or a thread's parent, is age-restricted.
    pub(crate) async fn channel_age_restricted(&self, channel: sr_core::ChannelId) -> bool {
        let Ok(Some(c)) = self.repo.get_channel(channel).await else {
            return false;
        };
        if c.nsfw {
            return true;
        }
        match c.parent_id {
            Some(p) if c.kind.is_thread() => matches!(
                self.repo.get_channel(p).await,
                Ok(Some(parent)) if parent.nsfw
            ),
            _ => false,
        }
    }

    /// Turn on resumable multipart uploads of large attachments (LNG-CMP-007).
    pub fn with_multipart(mut self, m: sr_library::MultipartWiring) -> Self {
        self.multipart = Some(m);
        self
    }

    /// Swap in the upload entitlement source (the composition root passes the payments-backed one).
    pub fn with_upload_entitlements(mut self, e: Arc<dyn UploadEntitlements>) -> Self {
        self.entitlements = e;
        self
    }

    /// Publish to every topic the event routes to. Delivery is best effort: the
    /// mutation already happened, so a bus failure is logged, not surfaced.
    pub async fn publish(&self, ev: DomainEvent) {
        // DM and group-DM events go once to each recipient's user topic (open
        // question 50); nothing subscribes to channel topics.
        if let Some(channel) = ev.dm_channel() {
            match self.repo.list_recipients(channel).await {
                Ok(users) => {
                    for user in users {
                        if let Err(e) = self.bus.publish(Topic::User(user), ev.clone()).await {
                            tracing::warn!(error = %e, "failed to publish domain event");
                        }
                    }
                }
                Err(e) => tracing::warn!(error = %e, "resolving DM recipients failed"),
            }
            return;
        }
        for topic in ev.topics() {
            if let Err(e) = self.bus.publish(topic, ev.clone()).await {
                tracing::warn!(error = %e, "failed to publish domain event");
            }
        }
    }

    /// Send `GUILD_MEMBER_UPDATE` with the fresh member object to every server `user` is in
    /// (D-256: a change of the `sr_patron` flag reaches shared servers). Best effort.
    pub async fn refresh_member_objects(&self, user: UserId) {
        let guilds = match self.repo.user_guild_ids(user).await {
            Ok(g) => g,
            Err(e) => {
                tracing::warn!(error = %e, "listing servers for a member refresh failed");
                return;
            }
        };
        if guilds.is_empty() {
            return;
        }
        let users: std::collections::HashMap<UserId, sr_chat::repo::UserSummary> =
            match self.repo.users(&[user]).await {
                Ok(v) => v.into_iter().map(|u| (u.id, u)).collect(),
                Err(e) => {
                    tracing::warn!(error = %e, "user lookup for a member refresh failed");
                    return;
                }
            };
        for guild in guilds {
            let Ok(Some(member)) = self.repo.get_member(guild, user).await else {
                continue;
            };
            let payload = serde_json::to_value(crate::routes::guilds::dto::MemberObject::new(
                &member, true, &users,
            ))
            .unwrap_or_default();
            self.publish(DomainEvent::MemberUpdated {
                guild,
                user,
                payload,
            })
            .await;
        }
    }

    /// Resolve `channel` and the user's effective permissions in it.
    pub async fn access(&self, user: UserId, channel_id: ChannelId) -> MsgResult<Access> {
        let channel = self
            .repo
            .get_channel(channel_id)
            .await?
            .ok_or(ChatError::UnknownChannel)?;
        let Some(gid) = channel.guild_id else {
            if !self.repo.is_recipient(channel.id, user).await? {
                return Err(ChatError::MissingAccess.into());
            }
            return Ok(Access {
                channel,
                perms: dm_permissions(),
                roles: Vec::new(),
                guild: None,
            });
        };
        let guild = self
            .repo
            .get_guild(gid)
            .await?
            .ok_or(ChatError::UnknownGuild)?;
        let member = self
            .repo
            .get_member(gid, user)
            .await?
            .ok_or(ChatError::MissingAccess)?;
        let roles = self.repo.list_roles(gid).await?;
        // Threads inherit the parent channel's overwrites; private ones need membership.
        let perms = sr_chat::threads::access::guild_channel_permissions(
            &*self.repo,
            &guild,
            &member,
            &roles,
            &channel,
            self.now_ms(),
        )
        .await?;
        if perms.has(Permissions::VIEW_CHANNEL) {
            self.require_age(user, &channel).await?;
        }
        Ok(Access {
            channel,
            perms,
            roles,
            guild: Some(guild),
        })
    }

    /// D-032: an age-restricted guild channel (or a thread of one) opens only for
    /// accounts that answered "yes" to "Are you 18 or older?"; otherwise 403 with
    /// code 900011 and the client shows the dialog, posts `/sr/age-gate` and retries.
    async fn require_age(&self, user: UserId, channel: &Channel) -> MsgResult<()> {
        let Some(age) = &self.age else {
            return Ok(());
        };
        let restricted = if channel.nsfw {
            true
        } else if channel.kind.is_thread()
            && let Some(parent) = channel.parent_id
        {
            self.repo.get_channel(parent).await?.is_some_and(|p| p.nsfw)
        } else {
            false
        };
        if restricted && !age.age_confirmed(user).await {
            return Err(ErrorCode::SrAgeConfirmationRequired.into());
        }
        Ok(())
    }

    /// A visible message of `channel`, or 404 10008.
    pub async fn visible_message(&self, channel: ChannelId, id: MessageId) -> MsgResult<Message> {
        self.repo
            .get_message(channel, id)
            .await?
            .filter(Message::is_visible)
            .ok_or_else(|| MsgError::from(ErrorCode::UnknownMessage))
    }

    pub async fn send(&self, a: UserId, c: ChannelId, r: SendMessage) -> ChatResult<Message> {
        self.chat.send(a, c, r).await
    }
    /// [`Self::send`] into the channel [`Self::access`] resolved for `a`, without resolving it again
    /// (RDY-PERF-002).
    pub async fn send_in(&self, a: UserId, acc: &Access, r: SendMessage) -> ChatResult<Message> {
        let resolved = sr_chat::ResolvedChannel {
            channel: acc.channel.clone(),
            perms: acc.perms,
            roles: acc.roles.clone(),
            guild: acc.guild.clone(),
        };
        self.chat.send_resolved(a, resolved, r).await
    }
    pub async fn edit(
        &self,
        u: UserId,
        c: ChannelId,
        m: MessageId,
        i: EditMessageInput,
    ) -> ChatResult<EditPlan> {
        self.chat.edit(u, c, m, i).await
    }
    pub async fn delete(&self, u: UserId, c: ChannelId, m: MessageId) -> ChatResult<DeletePlan> {
        self.chat.delete(u, c, m).await
    }
    pub async fn bulk_delete(
        &self,
        u: UserId,
        c: ChannelId,
        ids: &[MessageId],
    ) -> ChatResult<Vec<DeletePlan>> {
        self.chat.bulk(u, c, ids).await
    }
    /// Restore a deleted message for a moderation case (N-21); `platform` is a platform member acting, who
    /// alone may restore a message a platform member removed.
    pub async fn restore(
        &self,
        u: UserId,
        c: ChannelId,
        m: MessageId,
        platform: bool,
    ) -> ChatResult<RestorePlan> {
        self.chat.restore(u, c, m, platform).await
    }
    /// The message, if `u` may moderate it (`MANAGE_MESSAGES` in its channel).
    pub async fn moderate(&self, u: UserId, c: ChannelId, m: MessageId) -> ChatResult<Message> {
        self.chat.moderate(u, c, m).await
    }
    pub async fn pin(&self, u: UserId, c: ChannelId, m: MessageId) -> ChatResult<()> {
        self.chat.pin(u, c, m).await
    }
    pub async fn unpin(&self, u: UserId, c: ChannelId, m: MessageId) -> ChatResult<()> {
        self.chat.unpin(u, c, m).await
    }
}

impl MessagesDeps {
    /// Second-factor requirement of the server (D-223) for an elevated action in `guild`
    /// (`MANAGE_MESSAGES`: deleting another member's message, bulk delete, pins). Direct
    /// messages have no server and pass.
    pub(super) async fn require_mfa(
        &self,
        gate: &crate::routes::guilds::safety::MfaGate,
        user: UserId,
        guild: Option<sr_core::GuildId>,
    ) -> super::error::MsgResult<()> {
        let (true, Some(guild)) = (gate.applies(), guild) else {
            return Ok(());
        };
        if let Some(g) = self.repo.get_guild(guild).await? {
            gate.check_level(user, g.mfa_level).await?;
        }
        Ok(())
    }
}
