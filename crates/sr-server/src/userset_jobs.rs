//! Background work of the user-settings backend (phase 11):
//!
//! * `user.data_export` builds a member's data package (LNG-USET-020, doc 09 section 4) into
//!   a temporary file, stores the zip under `exports/<user>/<id>.zip` and offers it for
//!   7 days. Retried with backoff; after the last attempt the request is marked failed so the
//!   member can ask again at once.
//! * `user.messages_self_delete` hides a member's own messages (N-05, D-324): `sr_db::self_delete`,
//!   then one `MESSAGE_DELETE_BULK` per channel, an access-log row, a `member_self_delete` event on the
//!   member's open moderation cases (D-324) and a system DM with the count.
//! * `user.data_export.sweep` (hourly singleton) deletes packages whose link lapsed.
//! * `user.connections.refresh` (hourly singleton) re-reads the public stats of GitHub and
//!   Reddit connections older than a day (LNG-USET-024); no token is stored, so other
//!   providers keep the numbers read when the account was linked.
//! * `profile.media.sweep` (daily singleton, D-302) deletes profile pictures older than a day
//!   that the owner's saved profile document does not name, with their files.
//! * `user.sessions.purge` (daily singleton, D-1061) deletes session rows 7 days after they expired
//!   or were revoked.

use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::Bytes;
use serde_json::json;
use sr_api::routes::auth::{
    SelfDeleteCounts, SelfDeleteRefusal, SelfDeleteRun, SelfDeleteScope, SelfDeleteStore,
};
use sr_api::routes::social::SocialDeps;
use sr_api::routes::userset::connections::{REFRESHABLE, refresh_stats};
use sr_api::routes::userset::data_export::{DataExportStore, ExportRecord, Refusal};
use sr_db::data_export as db;
use sr_db::jobs::{self, Job};
use sr_db::runner::{HandlerError, JobRunner};
use sr_db::{DbResult, PgPool};
use sr_net::SafeClient;
use sr_storage::ObjectStorage;

/// Reserved singleton id of the export sweep.
pub const EXPORT_SWEEP_JOB_ID: i64 = 660;
/// Kind of the export sweep.
pub const EXPORT_SWEEP_KIND: &str = "user.data_export.sweep";
/// Reserved singleton id of the stats refresh.
pub const CONNECTIONS_JOB_ID: i64 = 661;
/// Kind of the stats refresh.
pub const CONNECTIONS_KIND: &str = "user.connections.refresh";
/// Reserved singleton id of the profile media sweep (M-12, D-302).
pub const PROFILE_MEDIA_JOB_ID: i64 = 662;
/// Kind of the profile media sweep.
pub const PROFILE_MEDIA_KIND: &str = "profile.media.sweep";
/// Reserved singleton id of the ended-session purge (D-1061).
pub const SESSION_PURGE_JOB_ID: i64 = 663;
/// Kind of the ended-session purge.
pub const SESSION_PURGE_KIND: &str = "user.sessions.purge";
/// Run interval of the ended-session purge.
const SESSION_PURGE_INTERVAL: Duration = Duration::from_secs(24 * 3600);
/// Run interval of the profile media sweep.
const PROFILE_MEDIA_INTERVAL: Duration = Duration::from_secs(24 * 3600);
/// Pictures younger than this are never swept (a document may still be in the editor).
pub const PROFILE_MEDIA_MIN_AGE_SECS: i64 = 24 * 3600;
/// Accounts handled per run of the profile media sweep.
const PROFILE_MEDIA_BATCH: i64 = 200;
const SWEEP_INTERVAL: Duration = Duration::from_secs(3600);
/// Stats older than this are re-read.
const STATS_MAX_AGE_MS: i64 = 24 * 3_600_000;
/// Connections refreshed per run (GitHub allows 60 anonymous requests an hour).
const REFRESH_BATCH: usize = 30;
/// Pause between two provider requests.
const REFRESH_PAUSE: Duration = Duration::from_millis(500);
/// Part size of the multipart upload of a large package.
const PART: usize = 8 * 1024 * 1024;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn to_record(r: db::ExportRecord) -> ExportRecord {
    ExportRecord {
        id: r.id,
        state: r.state,
        requested_ms: r.requested_ms,
        ready_ms: r.ready_ms,
        expires_ms: r.expires_ms,
        storage_key: r.storage_key,
        size_bytes: r.size_bytes,
    }
}

/// Postgres behind the export routes.
pub struct PgExportStore {
    pool: PgPool,
    ids: sr_db::auth_repo::IdSource,
}

impl PgExportStore {
    pub fn new(pool: PgPool, ids: sr_db::auth_repo::IdSource) -> Self {
        Self { pool, ids }
    }
}

#[async_trait]
impl DataExportStore for PgExportStore {
    async fn latest(&self, user: i64) -> Result<Option<ExportRecord>, String> {
        db::latest(&self.pool, user)
            .await
            .map(|r| r.map(to_record))
            .map_err(|e| e.to_string())
    }

    async fn get(&self, user: i64, id: i64) -> Result<Option<ExportRecord>, String> {
        db::get(&self.pool, user, id)
            .await
            .map(|r| r.map(to_record))
            .map_err(|e| e.to_string())
    }

    async fn request(&self, user: i64) -> Result<Result<ExportRecord, Refusal>, String> {
        let done = db::request(&self.pool, (self.ids)(), (self.ids)(), user)
            .await
            .map_err(|e| e.to_string())?;
        Ok(match done {
            Ok(r) => Ok(to_record(r)),
            Err(db::RequestRefusal::InProgress(r)) => Err(Refusal::InProgress(to_record(r))),
            Err(db::RequestRefusal::TooSoon { retry_after_secs }) => {
                Err(Refusal::TooSoon { retry_after_secs })
            }
        })
    }
}

fn scope_in(s: SelfDeleteScope) -> sr_db::self_delete::Scope {
    sr_db::self_delete::Scope {
        servers: s.servers,
        dms: s.dms,
        before_ms: s.before_ms,
    }
}

fn run_out(r: sr_db::self_delete::Run) -> SelfDeleteRun {
    SelfDeleteRun {
        id: r.id,
        state: r.state,
        scope: SelfDeleteScope {
            servers: r.scope.servers,
            dms: r.scope.dms,
            before_ms: r.scope.before_ms,
        },
        requested_ms: r.requested_ms,
        finished_ms: r.finished_ms,
        hidden_count: r.hidden_count,
    }
}

/// Postgres behind the self-delete routes.
pub struct PgSelfDeleteStore {
    pool: PgPool,
    ids: sr_db::auth_repo::IdSource,
}

impl PgSelfDeleteStore {
    pub fn new(pool: PgPool, ids: sr_db::auth_repo::IdSource) -> Self {
        Self { pool, ids }
    }
}

#[async_trait]
impl SelfDeleteStore for PgSelfDeleteStore {
    async fn count(&self, user: i64, scope: SelfDeleteScope) -> Result<SelfDeleteCounts, String> {
        sr_db::self_delete::counts(&self.pool, user, scope_in(scope))
            .await
            .map(|c| SelfDeleteCounts {
                messages: c.messages,
                reactions: c.reactions,
                poll_votes: c.poll_votes,
            })
            .map_err(|e| e.to_string())
    }

    async fn latest(&self, user: i64) -> Result<Option<SelfDeleteRun>, String> {
        sr_db::self_delete::latest(&self.pool, user)
            .await
            .map(|r| r.map(run_out))
            .map_err(|e| e.to_string())
    }

    async fn request(
        &self,
        user: i64,
        scope: SelfDeleteScope,
    ) -> Result<Result<SelfDeleteRun, SelfDeleteRefusal>, String> {
        let done = sr_db::self_delete::request(
            &self.pool,
            (self.ids)(),
            (self.ids)(),
            user,
            scope_in(scope),
            sr_db::self_delete::Via::Member,
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(match done {
            Ok(r) => Ok(run_out(r)),
            Err(sr_db::self_delete::Refusal::InProgress(_)) => Err(SelfDeleteRefusal::InProgress),
            Err(sr_db::self_delete::Refusal::TooSoon { retry_after_secs }) => {
                Err(SelfDeleteRefusal::TooSoon { retry_after_secs })
            }
        })
    }
}

/// What the self-delete job needs besides the pool.
#[derive(Clone)]
pub struct SelfDeleteEnv {
    pub bus: Arc<dyn sr_events::EventBus>,
    pub notifier: Option<Arc<dyn sr_admin::StaffNotifier>>,
    pub ids: sr_db::auth_repo::IdSource,
    /// For the export README (invoice retention years).
    pub features: sr_features::FeatureService,
}

/// The self-delete job (N-05). Hides the rows, tells the open clients, writes the access-log row
/// `messages.self_delete` on the account and DMs the count to a member who asked themselves.
pub(crate) async fn run_self_delete(
    pool: &PgPool,
    env: &SelfDeleteEnv,
    job: &Job,
) -> Result<(), HandlerError> {
    use sr_core::{ChannelId, GuildId};
    use sr_events::DomainEvent;
    let id: i64 = job.payload["run_id"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .ok_or("self-delete job without a run id")?;
    let Some(run) = sr_db::self_delete::begin(pool, id).await? else {
        return Ok(());
    };
    match sr_db::self_delete::hide(pool, run.account_id, run.scope, now_ms()).await {
        Ok(out) => {
            let mut total = 0_i64;
            for h in &out.hidden {
                total += i64::try_from(h.message_ids.len()).unwrap_or(0);
                let ev = DomainEvent::MessagesBulkDeleted {
                    guild: h
                        .guild_id
                        .and_then(|g| u64::try_from(g).ok())
                        .map(GuildId::new),
                    channel: ChannelId::new(u64::try_from(h.channel_id).unwrap_or(0)),
                    message_ids: h
                        .message_ids
                        .iter()
                        .filter_map(|m| u64::try_from(*m).ok())
                        .collect(),
                };
                for topic in ev.topics() {
                    if let Err(e) = env.bus.publish(topic, ev.clone()).await {
                        tracing::warn!(error = %e, "failed to publish a bulk delete");
                    }
                }
            }
            // The usual MESSAGE_REACTION_REMOVE per reaction, after the bulk delete, so clients and the
            // starboard module see what a manual un-react produces (D-332). Votes have no live event.
            for r in &out.reactions {
                let (Ok(channel), Ok(message), Ok(account)) = (
                    u64::try_from(r.channel_id),
                    u64::try_from(r.message_id),
                    u64::try_from(run.account_id),
                ) else {
                    continue;
                };
                let emoji = sr_chat::repo::EmojiKey::parse(&r.emoji_key)
                    .map_or_else(|| json!({ "id": null, "name": r.emoji_key }), |k| k.json());
                let ev = DomainEvent::ReactionRemoved {
                    guild: r
                        .guild_id
                        .and_then(|g| u64::try_from(g).ok())
                        .map(GuildId::new),
                    channel: ChannelId::new(channel),
                    message_id: message,
                    user: sr_core::UserId::new(account),
                    emoji,
                };
                for topic in ev.topics() {
                    if let Err(e) = env.bus.publish(topic, ev.clone()).await {
                        tracing::warn!(error = %e, "failed to publish a reaction removal");
                    }
                }
            }
            let (reactions, votes) = (
                i64::try_from(out.reactions.len()).unwrap_or(0),
                out.poll_votes,
            );
            sr_db::self_delete::finish(pool, id, total).await?;
            let repo = sr_db::admin_repo::PgAdminRepo::new(pool.clone(), env.ids.clone());
            let entry = sr_admin::AuditEntry {
                actor_id: run.account_id,
                kind: sr_admin::AccessKind::AdminAction,
                action: "messages.self_delete".into(),
                target_kind: Some("account".into()),
                target_id: Some(run.account_id),
                reason: String::new(),
                ip: None,
                detail: json!({
                    "count": total,
                    "reactions": reactions,
                    "poll_votes": votes,
                    "servers": run.scope.servers,
                    "dms": run.scope.dms,
                    "before_ms": run.scope.before_ms,
                    "via": run.via,
                })
                .to_string(),
            };
            if let Err(e) = sr_admin::AdminRepository::append_log(&repo, &entry).await {
                tracing::warn!(error = %e, "could not log a message self-delete");
            }
            // D-324: a note on any open case about the member (and on their active ban's case), so staff can
            // place a hold while the rows are still visible to them. Best effort, like the access-log row.
            let cases = sr_moderation::Moderation::new(pool.clone(), env.ids.clone())
                .note_member_self_delete(
                    run.account_id,
                    sr_moderation::SelfDeleteNote {
                        run_id: id,
                        messages: total,
                        reactions,
                        poll_votes: votes,
                        by_staff: run.via != "member",
                    },
                )
                .await;
            if let Err(e) = cases {
                tracing::warn!(error = %e, "could not note a message self-delete on the member's cases");
            }
            if run.via == "member"
                && let Some(n) = &env.notifier
            {
                n.system_dm(
                    run.account_id,
                    &format!(
                        "Your messages were deleted: {total} messages, {reactions} reactions and {votes} poll votes are gone for everyone now, and the messages are purged in 30 days. Messages, reactions and votes under a moderation hold are kept for staff."
                    ),
                )
                .await;
            }
            tracing::info!(run = id, hidden = total, "member messages deleted");
            Ok(())
        }
        Err(e) => {
            tracing::warn!(run = id, error = %e, "message self-delete failed");
            if job.attempts >= job.max_attempts {
                sr_db::self_delete::fail(pool, id, &e.to_string()).await?;
                return Ok(());
            }
            Err(e.into())
        }
    }
}

/// Build the package for `export` and store it; returns the object key and size.
async fn build_and_store(
    pool: &PgPool,
    storage: &dyn ObjectStorage,
    export: i64,
    user: i64,
    invoice_years: u8,
) -> Result<(String, i64), HandlerError> {
    let mut file = tempfile::tempfile()?;
    db::build_package(pool, user, &mut file, now_ms(), invoice_years).await?;
    let size = file.seek(SeekFrom::End(0))?;
    file.seek(SeekFrom::Start(0))?;
    let key = format!("exports/{user}/{export}.zip");
    if size as usize <= PART {
        let mut buf = Vec::with_capacity(size as usize);
        file.read_to_end(&mut buf)?;
        storage.put(&key, Bytes::from(buf)).await?;
    } else {
        let mut upload = storage.multipart_create(&key).await?;
        let mut buf = vec![0_u8; PART];
        loop {
            let mut filled = 0;
            while filled < PART {
                let n = file.read(&mut buf[filled..])?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            if filled == 0 {
                break;
            }
            if let Err(e) = upload
                .put_part(Bytes::copy_from_slice(&buf[..filled]))
                .await
            {
                let _ = upload.abort().await;
                return Err(e.into());
            }
            if filled < PART {
                break;
            }
        }
        upload.complete().await?;
    }
    Ok((key, i64::try_from(size).unwrap_or(i64::MAX)))
}

/// The build job.
#[cfg(test)]
pub(crate) async fn run_export(
    pool: &PgPool,
    storage: &dyn ObjectStorage,
    features: &sr_features::FeatureService,
    job: &Job,
) -> Result<(), HandlerError> {
    run_export_notifying(pool, storage, features, None, job).await
}

/// [`run_export`], telling the requester when the finished export ended a restriction of their activity (D-343).
pub(crate) async fn run_export_notifying(
    pool: &PgPool,
    storage: &dyn ObjectStorage,
    features: &sr_features::FeatureService,
    notifier: Option<&Arc<dyn sr_admin::StaffNotifier>>,
    job: &Job,
) -> Result<(), HandlerError> {
    let id: i64 = job.payload["export_id"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .ok_or("export job without an id")?;
    // Gone or already finished: nothing to do.
    let Some(user) = db::begin(pool, id).await? else {
        return Ok(());
    };
    let values = features
        .effective_settings(sr_features::COMPLIANCE_ID, &sr_features::ScopeRef::Platform)
        .await
        .unwrap_or_default();
    let years = sr_features::ComplianceSettings::from_values(&values).invoice_retention_years;
    match build_and_store(pool, storage, id, user, years).await {
        Ok((key, size)) => {
            let ended = db::finish(pool, id, &key, size).await?;
            if let Some(ended) = ended {
                let delivered = match notifier {
                    Some(n) => {
                        n.system_dm(
                            ended.account_id,
                            &format!(
                                "Your data request was completed. {}",
                                sr_admin::data_requests::RESTRICTION_ENDED_DM
                            ),
                        )
                        .await
                    }
                    None => false,
                };
                let audit = sr_admin::AuditEntry {
                    actor_id: ended.hidden_by,
                    kind: sr_admin::AccessKind::AdminAction,
                    action: "data_request.restriction_notice".into(),
                    target_kind: Some("data_request".into()),
                    target_id: Some(ended.request_id),
                    reason: String::new(),
                    ip: None,
                    detail: serde_json::json!({ "member_notified": delivered, "completed": true })
                        .to_string(),
                };
                if let Err(e) =
                    db::record_restriction_notice(pool, ended.request_id, delivered, &audit).await
                {
                    tracing::warn!(error = %e, "could not record a restriction notice");
                }
            }
            tracing::info!(export = id, bytes = size, "data package built");
            Ok(())
        }
        Err(e) => {
            tracing::warn!(export = id, error = %e, "data package build failed");
            if job.attempts >= job.max_attempts {
                db::fail(pool, id, &e.to_string()).await?;
                return Ok(());
            }
            Err(e)
        }
    }
}

/// Delete packages whose 7 days are over.
pub(crate) async fn sweep_exports(pool: &PgPool, storage: &dyn ObjectStorage) -> DbResult<usize> {
    let lapsed = db::lapsed(pool).await?;
    let n = lapsed.len();
    for (id, key) in lapsed {
        match storage.delete(&key).await {
            Ok(()) | Err(sr_storage::StorageError::NotFound(_)) => {
                db::mark_expired(pool, id).await?
            }
            // Try again next hour.
            Err(e) => {
                tracing::warn!(export = id, error = %e, "could not delete an expired package")
            }
        }
    }
    Ok(n)
}

/// Re-read the stats of stale GitHub / Reddit connections.
async fn refresh_connections(social: &SocialDeps, client: &SafeClient) -> usize {
    let stale = match social
        .service
        .stale_connections(now_ms() - STATS_MAX_AGE_MS, REFRESHABLE, REFRESH_BATCH)
        .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "could not list connections to refresh");
            return 0;
        }
    };
    let mut updated = 0;
    for c in &stale {
        // A failure keeps the old numbers but moves the connection to the back of the queue.
        let stats = refresh_stats(client, c).await;
        if stats.is_some() {
            updated += 1;
        }
        let stats = stats.unwrap_or_else(|| c.stats.clone());
        if let Err(e) = social.service.refresh_connection_stats(c, &stats).await {
            tracing::warn!(error = %e, "could not store refreshed connection stats");
        }
        tokio::time::sleep(REFRESH_PAUSE).await;
    }
    updated
}

/// Register the three handlers. Pair with [`schedule`].
pub fn register(
    runner: JobRunner,
    pool: &PgPool,
    storage: Arc<dyn ObjectStorage>,
    social: Arc<SocialDeps>,
    client: SafeClient,
    packages: sr_packages::service::PackageService,
    self_delete: SelfDeleteEnv,
) -> JobRunner {
    let features = self_delete.features.clone();
    let (export_pool, export_storage, export_features, export_notifier) = (
        pool.clone(),
        storage.clone(),
        features.clone(),
        self_delete.notifier.clone(),
    );
    let runner = runner.register(db::JOB_KIND, 1, move |job: Job| {
        let (pool, storage, features, notifier) = (
            export_pool.clone(),
            export_storage.clone(),
            export_features.clone(),
            export_notifier.clone(),
        );
        Box::pin(async move {
            run_export_notifying(&pool, storage.as_ref(), &features, notifier.as_ref(), &job).await
        })
    });
    let sd_pool = pool.clone();
    let runner = runner.register(sr_db::self_delete::JOB_KIND, 1, move |job: Job| {
        let (pool, env) = (sd_pool.clone(), self_delete.clone());
        Box::pin(async move { run_self_delete(&pool, &env, &job).await })
    });
    let (sweep_pool, sweep_storage) = (pool.clone(), storage);
    let runner = runner.register(EXPORT_SWEEP_KIND, 1, move |job: Job| {
        let (pool, storage) = (sweep_pool.clone(), sweep_storage.clone());
        Box::pin(async move {
            match sweep_exports(&pool, storage.as_ref()).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(packages = n, "lapsed data packages handled"),
                Err(e) => tracing::warn!(error = %e, "data package sweep failed"),
            }
            jobs::reschedule_running(&pool, job.id, SWEEP_INTERVAL)
                .await
                .map_err(HandlerError::from)?;
            Ok(())
        })
    });
    let media_pool = pool.clone();
    let runner = runner.register(PROFILE_MEDIA_KIND, 1, move |job: Job| {
        let (pool, packages) = (media_pool.clone(), packages.clone());
        Box::pin(async move {
            match packages
                .sweep_unreferenced_media(PROFILE_MEDIA_MIN_AGE_SECS, PROFILE_MEDIA_BATCH)
                .await
            {
                Ok(0) => {}
                Ok(n) => tracing::info!(pictures = n, "unreferenced profile pictures removed"),
                Err(e) => tracing::warn!(error = %e, "profile picture sweep failed"),
            }
            jobs::reschedule_running(&pool, job.id, PROFILE_MEDIA_INTERVAL)
                .await
                .map_err(HandlerError::from)?;
            Ok(())
        })
    });
    let purge_pool = pool.clone();
    let runner = runner.register(SESSION_PURGE_KIND, 1, move |job: Job| {
        let pool = purge_pool.clone();
        Box::pin(async move {
            match sr_db::session_purge::purge_ended_sessions(&pool).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(sessions = n, "ended sessions purged"),
                Err(e) => tracing::warn!(error = %e, "session purge failed"),
            }
            jobs::reschedule_running(&pool, job.id, SESSION_PURGE_INTERVAL)
                .await
                .map_err(HandlerError::from)?;
            Ok(())
        })
    });
    let refresh_pool = pool.clone();
    runner.register(CONNECTIONS_KIND, 1, move |job: Job| {
        let (pool, social, client) = (refresh_pool.clone(), social.clone(), client.clone());
        Box::pin(async move {
            let n = refresh_connections(&social, &client).await;
            if n > 0 {
                tracing::info!(connections = n, "connection stats refreshed");
            }
            jobs::reschedule_running(&pool, job.id, SWEEP_INTERVAL)
                .await
                .map_err(HandlerError::from)?;
            Ok(())
        })
    })
}

/// Create or re-arm the two recurring singletons. Call only when [`register`] is on the runner.
pub async fn schedule(pool: &PgPool) -> DbResult<()> {
    jobs::schedule_singleton(
        pool,
        EXPORT_SWEEP_JOB_ID,
        EXPORT_SWEEP_KIND,
        &json!({}),
        SWEEP_INTERVAL,
    )
    .await?;
    jobs::schedule_singleton(
        pool,
        CONNECTIONS_JOB_ID,
        CONNECTIONS_KIND,
        &json!({}),
        SWEEP_INTERVAL,
    )
    .await?;
    jobs::schedule_singleton(
        pool,
        PROFILE_MEDIA_JOB_ID,
        PROFILE_MEDIA_KIND,
        &json!({}),
        PROFILE_MEDIA_INTERVAL,
    )
    .await?;
    jobs::schedule_singleton(
        pool,
        SESSION_PURGE_JOB_ID,
        SESSION_PURGE_KIND,
        &json!({}),
        SESSION_PURGE_INTERVAL,
    )
    .await?;
    Ok(())
}
