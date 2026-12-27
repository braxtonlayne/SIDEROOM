//! Wiring of the feature modules of `sr-userfeat` (docs/inventory/09-feature-modules.md): the system user as a
//! [`Poster`] over the message stack, the scheduler job (`userfeat.tick`), the leveling hook on stored messages,
//! and the watch party announcer hook.
//!
//! * Posts by the platform (feed entries, birthday and library cards, suggestion cards) are made by the SIDE ROOM
//!   system user (id 1) through the ordinary message service, so they are real messages with mention rules,
//!   history and gateway events. The system user joins a server the first time a module speaks there, and needs
//!   `Send Messages` in the channel like any bot; a role ping works when the role is mentionable.
//! * A scheduled message is sent as its author through the same service and passes the same checks as a live
//!   send at send time (D-1054): account state and restriction, DM block, Verification Level, channel
//!   permissions, slowmode, emoji and AutoMod.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use sqlx::PgPool;
use sr_admin::SYSTEM_USER_ID;
use sr_api::auth::AccountRestrictions;
use sr_api::routes::guilds::backend::GuildBackend;
use sr_api::routes::messages::deps::{PostRefusal, PosterFacts, PosterStanding};
use sr_api::routes::messages::error::MsgError;
use sr_api::routes::messages::rich_create::gate_external_emoji;
use sr_api::routes::messages::{MessagesDeps, render::event_payload, store::EmojiKey};
use sr_api::routes::settings::{MessageCheck, SettingsDeps};
use sr_chat::message::{Embed, EmbedField, EmbedFooter, EmbedMedia};
use sr_chat::message_hooks::MessageHooks;
use sr_chat::message_rules::AllowedMentions;
use sr_chat::social::repo::DmRepository;
use sr_chat::{ChatError, Message, MessageType, SendMessage};
use sr_core::{ChannelId, ErrorCode, GuildId, MessageId, RoleId, UserId};
use sr_db::DbResult;
use sr_db::jobs::{self, Job};
use sr_db::runner::{HandlerError, JobRunner};
use sr_db::social_repo::PgSocialRepo;
use sr_events::DomainEvent;
use sr_net::SafeClient;
use sr_userfeat::announcers::PartyAnnouncement;
use sr_userfeat::features::LEVELING_ID;
use sr_userfeat::leveling::{pick_xp, roles_between};
use sr_userfeat::tick::{SENDER_GONE, Ticker};
use sr_userfeat::{Card, Poster, SendFailure, UserFeatures};

use crate::graduated_mod::PgRestrictions;

pub const TICK_KIND: &str = "userfeat.tick";
/// Reserved singleton id of the scheduler job.
pub const TICK_JOB_ID: i64 = 760;
const TICK_INTERVAL: Duration = Duration::from_secs(15);

/// Filled once the message stack exists; the hooks that must run while it is being built hold the cell.
pub type PosterCell = Arc<OnceLock<Arc<dyn Poster>>>;

/// The system user speaking, and users speaking later.
pub struct SystemPoster {
    pool: PgPool,
    messages: Arc<MessagesDeps>,
    guilds: Arc<dyn GuildBackend>,
    /// AutoMod and its alert messages.
    settings: Option<Arc<SettingsDeps>>,
    base_url: String,
}

/// The account facts behind the Verification Level and unattended sends (D-1054, D-1070).
pub struct PgPosterStanding(pub PgPool);

#[async_trait]
impl PosterStanding for PgPosterStanding {
    async fn facts(&self, user: UserId) -> Result<PosterFacts, String> {
        let id = raw(user.get());
        let row: Option<(bool, bool, i64, bool)> = sqlx::query_as(
            "SELECT a.state = 'active', a.email_verified_at IS NOT NULL, \
             (extract(epoch from a.created_at) * 1000)::bigint, \
             EXISTS (SELECT 1 FROM mfa_totp t WHERE t.account_id = a.id AND t.confirmed_at IS NOT NULL) \
             OR EXISTS (SELECT 1 FROM passkey_credentials p WHERE p.account_id = a.id) \
             FROM accounts a WHERE a.id = $1",
        )
        .bind(id)
        .fetch_optional(&self.0)
        .await
        .map_err(|e| e.to_string())?;
        let (active, email_verified, created_at_ms, two_factor) =
            row.unwrap_or((false, false, 0, false));
        // The same question the posting routes ask.
        let restricted = PgRestrictions(self.0.clone())
            .restricted_from_posting(id)
            .await?;
        Ok(PosterFacts {
            active,
            restricted,
            email_verified,
            created_at_ms,
            two_factor,
        })
    }
}

/// Why a check of [`MessagesDeps`] ends a scheduled send, or only delays it.
fn refused(r: PostRefusal) -> SendFailure {
    match r {
        PostRefusal::AccountInactive => SendFailure::Permanent(SENDER_GONE.into()),
        PostRefusal::Restricted => SendFailure::Permanent(
            "Your account could not post at the time this was due.".into(),
        ),
        // Says nothing about a block.
        PostRefusal::DmClosed => {
            SendFailure::Permanent("This message could not be delivered to this person.".into())
        }
        PostRefusal::Unavailable(e) => {
            tracing::warn!(error = %e, "a posting check failed; trying again later");
            SendFailure::Retry("The server could not check the message.".into())
        }
        other => SendFailure::Permanent(other.message().into()),
    }
}

/// An API refusal as a send failure: a server fault is tried again, everything else is final.
fn request_failure(e: MsgError) -> SendFailure {
    let api = match e {
        MsgError::Api(api) => api,
        MsgError::RetryAfter { api, .. } => return SendFailure::Retry(api.message),
    };
    match api.code {
        ErrorCode::SrInternal | ErrorCode::ApiResourceOverloaded => {
            SendFailure::Retry("The server could not check the message.".into())
        }
        ErrorCode::MissingAccess | ErrorCode::MissingPermissions => SendFailure::Permanent(
            "You no longer have permission to send messages in that channel.".into(),
        ),
        ErrorCode::UnknownChannel => {
            SendFailure::Permanent("That channel no longer exists.".into())
        }
        _ => SendFailure::Permanent(api.message),
    }
}

fn system() -> UserId {
    UserId::new(SYSTEM_USER_ID as u64)
}

fn cid(v: i64) -> ChannelId {
    ChannelId::new(u64::try_from(v).unwrap_or(0))
}

fn uid(v: i64) -> UserId {
    UserId::new(u64::try_from(v).unwrap_or(0))
}

fn rid(v: i64) -> RoleId {
    RoleId::new(u64::try_from(v).unwrap_or(0))
}

fn raw(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(0)
}

/// A web address for the embed: relative paths get the public URL, anything but http(s) is dropped.
fn absolute(base: &str, url: Option<&str>) -> Option<String> {
    let u = url?.trim();
    if u.starts_with('/') {
        Some(format!("{base}{u}"))
    } else if u.starts_with("https://") || u.starts_with("http://") {
        Some(u.to_owned())
    } else {
        None
    }
}

/// The message a card becomes.
pub fn card_to_send(card: &Card, base: &str) -> SendMessage {
    let has_embed = card.title.is_some()
        || card.description.is_some()
        || !card.fields.is_empty()
        || card.thumbnail.is_some();
    let embed = has_embed.then(|| Embed {
        title: card.title.clone(),
        kind: Some("rich".into()),
        description: card.description.clone(),
        url: absolute(base, card.url.as_deref()),
        color: card.color,
        footer: card.footer.clone().map(|text| EmbedFooter {
            text,
            icon_url: None,
        }),
        thumbnail: card
            .thumbnail
            .as_deref()
            .and_then(|t| absolute(base, Some(t)))
            .map(|url| EmbedMedia {
                url: Some(url),
                ..EmbedMedia::default()
            }),
        fields: card
            .fields
            .iter()
            .map(|f| EmbedField {
                name: f.name.clone(),
                value: f.value.clone(),
                inline: f.inline,
            })
            .collect(),
        ..Embed::default()
    });
    SendMessage {
        content: card.content.clone(),
        embeds: embed.into_iter().collect(),
        allowed_mentions: Some(AllowedMentions {
            users: card.ping_users.iter().map(|u| uid(*u)).collect(),
            roles: card.ping_roles.iter().map(|r| rid(*r)).collect(),
            ..AllowedMentions::default()
        }),
        ..SendMessage::default()
    }
}

/// Whether a failed send is worth trying again.
fn chat_failure(e: &ChatError) -> SendFailure {
    match e {
        ChatError::Slowmode { .. } | ChatError::Repo(_) => SendFailure::Retry(e.to_string()),
        ChatError::MissingAccess | ChatError::MissingPermissions => SendFailure::Permanent(
            "You no longer have permission to send messages in that channel.".into(),
        ),
        ChatError::UnknownChannel => {
            SendFailure::Permanent("That channel no longer exists.".into())
        }
        other => SendFailure::Permanent(other.to_string()),
    }
}

impl SystemPoster {
    pub fn new(
        pool: PgPool,
        messages: Arc<MessagesDeps>,
        guilds: Arc<dyn GuildBackend>,
        settings: Option<Arc<SettingsDeps>>,
        public_url: &str,
    ) -> Self {
        // The message routes hold the same `MessagesDeps`, so this also serves the Verification Level of live
        // sends.
        messages.set_poster_standing(Arc::new(PgPosterStanding(pool.clone())));
        Self {
            pool,
            messages,
            guilds,
            settings,
            base_url: public_url.trim_end_matches('/').to_owned(),
        }
    }

    /// The system user must belong to a server (and a private thread) to speak in it.
    async fn ensure_access(&self, channel: i64) {
        let row: Option<(Option<i64>, i16)> =
            sqlx::query_as("SELECT guild_id, type FROM channels WHERE id = $1")
                .bind(channel)
                .fetch_optional(&self.pool)
                .await
                .ok()
                .flatten();
        let Some((Some(guild), kind)) = row else {
            return;
        };
        let _ = sqlx::query(
            "INSERT INTO guild_members (guild_id, user_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(guild)
        .bind(SYSTEM_USER_ID)
        .execute(&self.pool)
        .await;
        if matches!(kind, 10..=12) {
            let _ = sqlx::query(
                "INSERT INTO thread_members (channel_id, user_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            )
            .bind(channel)
            .bind(SYSTEM_USER_ID)
            .execute(&self.pool)
            .await;
        }
    }

    /// Store `req` as `author` in `channel` and announce it.
    async fn deliver(
        &self,
        author: UserId,
        channel: ChannelId,
        req: SendMessage,
    ) -> Result<MessageId, SendFailure> {
        // The checks are for people, not for the platform's own voice.
        let person = author != system();
        if person {
            self.messages
                .require_account_may_post(author)
                .await
                .map_err(refused)?;
        }
        let acc = self
            .messages
            .access(author, channel)
            .await
            .map_err(request_failure)?;
        let mut req = req;
        let mut verdict = None;
        if person {
            acc.require_view().map_err(request_failure)?;
            self.messages
                .may_post(&acc, author)
                .await
                .map_err(refused)?;
            req.content = gate_external_emoji(
                &self.messages,
                author,
                acc.channel.guild_id,
                acc.perms,
                req.content,
            )
            .await
            .map_err(request_failure)?;
            if let (Some(s), Some(guild)) = (&self.settings, acc.channel.guild_id) {
                let check = MessageCheck {
                    guild,
                    channel,
                    author,
                    content: req.content.clone(),
                    ..MessageCheck::default()
                };
                verdict = self
                    .messages
                    .screen_automod(s.as_ref(), Some(s.as_ref()), &check)
                    .await
                    .map_err(|_| {
                        SendFailure::Permanent(
                            "The message was blocked by this server's AutoMod rules.".into(),
                        )
                    })?;
            }
        }
        let plan = self.messages.plan_dm_announce(&acc.channel, author).await;
        let msg = self
            .messages
            .send(author, channel, req)
            .await
            .map_err(|e| chat_failure(&e))?;
        let data = event_payload(&self.messages, &msg)
            .await
            .unwrap_or_else(|_| json!({}));
        self.messages.announce_dm(channel, &plan).await;
        self.messages
            .publish(DomainEvent::MessageSent {
                guild: msg.guild_id,
                channel,
                message_id: msg.id.get(),
                author,
                data,
            })
            .await;
        if let (Some(v), Some(guild)) = (&verdict, msg.guild_id) {
            self.messages
                .publish_automod_alerts(self.settings.as_deref(), guild, v, Some(msg.id))
                .await;
        }
        if !msg.embeds.is_empty() || msg.content.contains("http") {
            self.messages.schedule_unfurl(&msg).await;
        }
        Ok(msg.id)
    }

    async fn guild_owner(&self, guild: i64) -> Option<UserId> {
        let owner: Option<i64> = sqlx::query_scalar("SELECT owner_id FROM guilds WHERE id = $1")
            .bind(guild)
            .fetch_optional(&self.pool)
            .await
            .ok()
            .flatten();
        owner.map(uid)
    }

    async fn set_role(&self, guild: i64, user: i64, role: i64, add: bool) -> bool {
        // Roles configured by a server's managers are handed out as the owner, who outranks every role.
        let Some(owner) = self.guild_owner(guild).await else {
            return false;
        };
        match self
            .guilds
            .assign_role(
                owner,
                GuildId::new(u64::try_from(guild).unwrap_or(0)),
                uid(user),
                rid(role),
                add,
            )
            .await
        {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(guild, user, role, add, error = %e, "could not change a member's role");
                false
            }
        }
    }
}

#[async_trait]
impl Poster for SystemPoster {
    async fn post(&self, channel: i64, card: Card) -> Result<i64, String> {
        self.ensure_access(channel).await;
        let req = card_to_send(&card, &self.base_url);
        match self.deliver(system(), cid(channel), req).await {
            Ok(id) => Ok(raw(id.get())),
            Err(SendFailure::Permanent(m) | SendFailure::Retry(m)) => Err(m),
        }
    }

    async fn dm(&self, user: i64, card: Card) -> Result<(i64, i64), String> {
        let social = PgSocialRepo::new(self.pool.clone());
        let target = uid(user);
        let channel = match social.find_dm(system(), target).await {
            Ok(Some(c)) => c.id,
            Ok(None) => {
                let id = ChannelId::new(self.messages.next_id().get());
                social
                    .insert_dm(id, system(), target)
                    .await
                    .map_err(|e| e.to_string())?;
                id
            }
            Err(e) => return Err(e.to_string()),
        };
        let req = card_to_send(&card, &self.base_url);
        match self.deliver(system(), channel, req).await {
            Ok(id) => Ok((raw(channel.get()), raw(id.get()))),
            Err(SendFailure::Permanent(m) | SendFailure::Retry(m)) => Err(m),
        }
    }

    async fn send_as(&self, author: i64, channel: i64, content: &str) -> Result<i64, SendFailure> {
        let req = SendMessage {
            content: content.to_owned(),
            ..SendMessage::default()
        };
        self.deliver(uid(author), cid(channel), req)
            .await
            .map(|id| raw(id.get()))
    }

    async fn react(&self, channel: i64, message: i64, emoji: &str) {
        let Some(key) = EmojiKey::parse(emoji) else {
            return;
        };
        let (channel, message) = (
            cid(channel),
            MessageId::new(u64::try_from(message).unwrap_or(0)),
        );
        let msg = match self.messages.repo.get_message(channel, message).await {
            Ok(Some(m)) => m,
            _ => return,
        };
        match self
            .messages
            .store
            .add_reaction(channel, message, system(), &key, self.messages.now_ms())
            .await
        {
            Ok(true) => {
                self.messages
                    .publish(DomainEvent::ReactionAdded {
                        guild: msg.guild_id,
                        channel,
                        message_id: message.get(),
                        user: system(),
                        emoji: key.json(),
                        message_author: Some(msg.author_id),
                    })
                    .await;
            }
            Ok(false) => {}
            Err(e) => tracing::warn!(error = %e, "could not seed a vote reaction"),
        }
    }

    async fn edit(&self, channel: i64, message: i64, card: Card) {
        let (channel, message) = (
            cid(channel),
            MessageId::new(u64::try_from(message).unwrap_or(0)),
        );
        let req = card_to_send(&card, &self.base_url);
        let embeds = serde_json::to_value(&req.embeds).unwrap_or(Value::Null);
        // Embeds are not editable through the message service (people cannot edit embeds), so the system
        // user's own card is rewritten in place.
        let updated = sqlx::query(
            "UPDATE messages SET content = $2, embeds = $3, edited_at = now() \
             WHERE id = $1 AND author_id = $4",
        )
        .bind(raw(message.get()))
        .bind(&req.content)
        .bind(embeds)
        .bind(SYSTEM_USER_ID)
        .execute(&self.pool)
        .await;
        if !matches!(updated, Ok(ref r) if r.rows_affected() == 1) {
            return;
        }
        if let Ok(Some(msg)) = self.messages.repo.get_message(channel, message).await
            && let Ok(data) = event_payload(&self.messages, &msg).await
        {
            self.messages
                .publish(DomainEvent::MessageEdited {
                    guild: msg.guild_id,
                    channel,
                    message_id: msg.id.get(),
                    data,
                })
                .await;
        }
    }

    async fn add_role(&self, guild: i64, user: i64, role: i64) -> bool {
        self.set_role(guild, user, role, true).await
    }

    async fn remove_role(&self, guild: i64, user: i64, role: i64) -> bool {
        self.set_role(guild, user, role, false).await
    }
}

// ------------------------------------------------------------------ the scheduler job

/// Live TV reminders (TV-PLY-005): the same 15 second pass asks the TV service for due reminders and sends
/// each as a DM from the system user. A DM is a notification and a push to the member's devices like any
/// other (LNG-NTF-003), so there is no separate delivery path.
pub struct TvReminders {
    pub tv: Arc<sr_api::routes::tv::TvDeps>,
    pub poster: Arc<dyn Poster>,
    pub base_url: String,
}

#[async_trait]
impl sr_tv::ReminderSink for TvReminders {
    async fn notify(&self, notice: &sr_tv::ReminderNotice) -> Result<(), String> {
        let (user, card) = tv_reminder_card(notice, &self.base_url);
        self.poster.dm(user, card).await.map(|_| ())
    }
}

/// The recipient and the DM for a Live TV reminder notice.
pub fn tv_reminder_card(notice: &sr_tv::ReminderNotice, base: &str) -> (i64, Card) {
    match notice {
        sr_tv::ReminderNotice::Starting {
            account_id,
            channel_number,
            channel_name,
            title,
            start_ms,
            ..
        } => (
            *account_id,
            Card {
                title: Some(format!("Starting soon: {title}")),
                description: Some(format!(
                    "On channel {channel_number}, {channel_name}, <t:{}:R>.",
                    start_ms / 1000
                )),
                url: absolute(base, Some("/cinema/tv")),
                color: 0x3498DB,
                ..Card::default()
            },
        ),
        sr_tv::ReminderNotice::Dropped {
            account_id,
            title,
            start_ms,
            ..
        } => (
            *account_id,
            Card {
                title: Some("Reminder dropped".into()),
                description: Some(format!(
                    "The schedule changed, so {title} is no longer on at <t:{}:t>. Your reminder was removed.",
                    start_ms / 1000
                )),
                url: absolute(base, Some("/cinema/tv")),
                color: 0xE67E22,
                ..Card::default()
            },
        ),
    }
}

/// Register `userfeat.tick`. Pair with [`schedule`].
pub fn register(
    runner: JobRunner,
    pool: &PgPool,
    ticker: Arc<Ticker>,
    tv: Option<Arc<TvReminders>>,
) -> JobRunner {
    let pool = pool.clone();
    runner.register(TICK_KIND, 1, move |job| {
        Box::pin(tick(pool.clone(), ticker.clone(), tv.clone(), job))
    })
}

/// Revalidating imported guides at most every five minutes (the tick itself runs every few seconds).
fn due_for_guide_check() -> bool {
    use std::sync::atomic::{AtomicI64, Ordering};
    static LAST: AtomicI64 = AtomicI64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(0));
    let last = LAST.load(Ordering::Relaxed);
    now - last >= 300_000
        && LAST
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
}

async fn tick(
    pool: PgPool,
    ticker: Arc<Ticker>,
    tv: Option<Arc<TvReminders>>,
    job: Job,
) -> Result<(), HandlerError> {
    if let Some(tv) = &tv {
        match tv.tv.service.fire_reminders(tv.as_ref()).await {
            Ok(n) if n > 0 => tracing::info!(sent = n, "tv reminders sent"),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "tv reminders failed"),
        }
        // Imported guides follow the library (TV-ENG-007): relink slots and regenerate a stale schedule.
        if due_for_guide_check() {
            match tv.tv.service.revalidate_guides().await {
                Ok(ids) if !ids.is_empty() => {
                    tracing::info!(
                        channels = ids.len(),
                        "tv guides regenerated after a library change"
                    );
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "tv guide revalidation failed"),
            }
        }
    }
    let report = ticker.run_once(false).await;
    let busy = report.scheduled_sent
        + report.scheduled_failed
        + report.reminders_sent
        + report.reminders_failed
        + report.feed_posts
        + report.library_posts
        + report.birthdays;
    if busy > 0 {
        tracing::info!(?report, "feature modules dispatched");
    }
    jobs::reschedule_running(&pool, job.id, TICK_INTERVAL).await?;
    Ok(())
}

/// Create or re-arm the scheduler singleton. Call only when [`register`] is on the runner.
pub async fn schedule(pool: &PgPool) -> DbResult<()> {
    jobs::schedule_singleton(
        pool,
        TICK_JOB_ID,
        TICK_KIND,
        &json!({}),
        Duration::from_secs(5),
    )
    .await?;
    Ok(())
}

/// The SSRF-safe client the RSS poster fetches with. `allow_private` follows the unfurl policy knobs.
pub fn feed_client(policy: sr_net::Policy) -> Arc<SafeClient> {
    Arc::new(SafeClient::production(policy, "SIDEROOM-Feeds/1.0"))
}

// ------------------------------------------------------------------ leveling

/// Awards XP for each message a person sends in a server that runs leveling.
pub struct LevelingHook {
    pub uf: UserFeatures,
    pub poster: PosterCell,
}

#[async_trait]
impl MessageHooks for LevelingHook {
    async fn message_sent(&self, m: &Message, _notify: &[UserId]) {
        let Some(guild) = m.guild_id else {
            return;
        };
        if !matches!(m.kind, MessageType::Default | MessageType::Reply) || m.author_id == system() {
            return;
        }
        let guild = raw(guild.get());
        // Cached flag check first: servers without leveling pay nothing more.
        if !self
            .uf
            .enabled(LEVELING_ID, Some(guild))
            .await
            .unwrap_or(false)
        {
            return;
        }
        // Never delay the message: the award happens off the send path.
        let (uf, poster) = (self.uf.clone(), self.poster.clone());
        let (author, channel, message) =
            (raw(m.author_id.get()), raw(m.channel_id.get()), m.id.get());
        tokio::spawn(async move {
            if let Err(e) = award(&uf, poster.get().cloned(), guild, author, channel, message).await
            {
                tracing::debug!(error = %e, "leveling award failed");
            }
        });
    }
}

async fn award(
    uf: &UserFeatures,
    poster: Option<Arc<dyn Poster>>,
    guild: i64,
    author: i64,
    channel: i64,
    message: u64,
) -> Result<(), sr_userfeat::UfError> {
    let cfg = uf.settings(LEVELING_ID, Some(guild)).await?;
    if cfg.ids("ignored_channels").contains(&channel) {
        return Ok(());
    }
    let bot: bool =
        sqlx::query_scalar("SELECT COALESCE(is_bot, FALSE) FROM accounts WHERE id = $1")
            .bind(author)
            .fetch_optional(&uf.pool)
            .await?
            .unwrap_or(true);
    if bot {
        return Ok(());
    }
    let xp = pick_xp(cfg.int("xp_min", 15), cfg.int("xp_max", 25), message);
    let cooldown = cfg.int("cooldown", 60);
    let Some(up) = uf.award_xp(guild, author, xp, cooldown).await? else {
        return Ok(());
    };
    let Some(poster) = poster else {
        return Ok(());
    };
    for role in roles_between(&cfg, up.old, up.new) {
        poster.add_role(guild, author, role).await;
    }
    // The member's own switch (user scope) can only quiet the announcement, never add one.
    let mine = uf
        .user_settings(LEVELING_ID, author)
        .await
        .map(|s| s.flag("announce_mine", true))
        .unwrap_or(true);
    if cfg.flag("announce", true) && mine {
        let target = cfg.id("announce_channel").unwrap_or(channel);
        let card = Card {
            content: format!("<@{author}> reached level {}!", up.new),
            color: 0x9B59B6,
            ping_users: vec![author],
            ..Card::default()
        };
        let _ = poster.post(target, card).await;
    }
    Ok(())
}

// ------------------------------------------------------------------ watch party announcer

/// Tells the announcer module when a watch party starts or ends.
pub struct PartyAnnouncer {
    pub uf: UserFeatures,
    pub poster: PosterCell,
}

#[async_trait]
impl sr_watchparty::ChatHook for PartyAnnouncer {
    async fn announce(&self, a: sr_watchparty::Announcement) {
        // The opt-in announcer says when a party starts and ends; the live card follows the rest.
        if a.kind == sr_watchparty::AnnouncementKind::Updated {
            return;
        }
        let Some(poster) = self.poster.get() else {
            return;
        };
        let party = PartyAnnouncement {
            party_id: a.party_id,
            channel_id: a.channel_id,
            host_id: a.host_id,
            title: a.title,
            episode_label: a.episode_label,
            viewers: a.viewers,
            started: a.kind == sr_watchparty::AnnouncementKind::Started,
        };
        if let Err(e) = self.uf.announce_party(&**poster, &party).await {
            tracing::warn!(error = %e, "watch party announcement failed");
        }
    }
}
