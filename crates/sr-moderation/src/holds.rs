//! Holds (spec 4.3; D-122, D-212, D-213). `moderation_holds` is the one hold implementation: a hold row names its
//! case and scope. A frozen row carries one hold's id in `hold_id` (messages, attachments, submissions, catalogue
//! rows), and `moderation_hold_rows` records every active hold that covers it, so holds stack.
//! The retention jobs never delete a row with a non-null `hold_id`.
//!
//! This is the API the takedown step (and any later step) calls:
//!
//! * [`Moderation::place_hold`] / [`Moderation::release_hold`] for platform staff (`MANAGE_CASES`), in their own
//!   transaction, with the access-log row.
//! * [`place_hold_in`] / [`release_hold_in`] for a caller that composes the hold into a transaction of its own
//!   (a takedown that also unpublishes an item). They do not check permissions: the caller already did, and says
//!   who acted (`None` = the system, as when a report freezes the reported message).

use serde_json::json;
use sqlx::{PgConnection, Row};
use sr_admin::AccessKind;
use sr_core::PlatformPermissions as P;

use crate::error::{ModError, ModResult, conflict};
use crate::model::{HoldView, Limits, Who};
use crate::rules;
use crate::service::{IdSource, Moderation, log_staff, push_event, require_staff};

/// What a hold freezes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldScope {
    /// A message, its attachments and its edit history.
    Message(i64),
    /// One attachment (the message around it is not frozen).
    Attachment(i64),
    /// A library or cinema submission.
    Submission(i64),
    /// A library series and all its chapters (a takedown; the rows are not deleted while held).
    LibrarySeries(i64),
    /// One library chapter and its pages.
    LibraryChapter(i64),
    /// A 24-hour status ring (PRF-RNG-001): row and object stay while the hold lasts.
    StatusRing(i64),
    /// A cinema title and all its episodes.
    CinemaTitle(i64),
    /// One cinema episode.
    CinemaEpisode(i64),
    /// Every message of an account inside a window (Unix ms, `since` inclusive, `until` exclusive), with their
    /// attachments.
    UserMessages {
        account_id: i64,
        since_ms: i64,
        until_ms: i64,
    },
}

impl HoldScope {
    fn parts(self) -> (&'static str, i64) {
        match self {
            HoldScope::Message(id) => ("message", id),
            HoldScope::Attachment(id) => ("attachment", id),
            HoldScope::Submission(id) => ("submission", id),
            HoldScope::LibrarySeries(id) => ("library_series", id),
            HoldScope::LibraryChapter(id) => ("library_chapter", id),
            HoldScope::StatusRing(id) => ("status_ring", id),
            HoldScope::CinemaTitle(id) => ("cinema_title", id),
            HoldScope::CinemaEpisode(id) => ("cinema_episode", id),
            HoldScope::UserMessages { account_id, .. } => ("user_messages", account_id),
        }
    }
}

/// A request to freeze something for a case.
#[derive(Debug, Clone)]
pub struct HoldRequest {
    pub case_id: i64,
    pub scope: HoldScope,
    pub reason: String,
    /// The staff member, or `None` for the system.
    pub actor: Option<i64>,
}

/// What a placed hold froze.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldOutcome {
    /// `None` when there was nothing in scope, so no hold was made.
    pub hold_id: Option<i64>,
    pub messages: i64,
    pub attachments: i64,
    pub submissions: i64,
    /// Library and cinema rows frozen (series, chapters, titles, episodes).
    pub catalog_rows: i64,
    /// Rows in scope that were already frozen; this hold covers them too.
    pub already_held: i64,
}

/// Freeze `req.scope` for `req.case_id` on this transaction. Does not check permissions and writes no access
/// log (see the module docs); it does write the case event.
///
/// Holds stack: every row in scope is recorded against this hold, also a row an earlier hold already freezes,
/// so it stays frozen until the last of them is released. The system reuses its own active hold on the same
/// scope of the same case (a second report of one message).
pub async fn place_hold_in(
    conn: &mut PgConnection,
    ids: &IdSource,
    req: &HoldRequest,
) -> ModResult<HoldOutcome> {
    let reason = rules::required_text("reason", &req.reason, rules::MAX_REASON_CHARS)?;
    lock_holds(conn).await?;
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM moderation_cases WHERE id = $1")
        .bind(req.case_id)
        .fetch_optional(&mut *conn)
        .await?;
    if exists.is_none() {
        return Err(ModError::NotFound("case"));
    }
    let (scope_kind, scope_id) = req.scope.parts();
    let reused: Option<i64> = if req.actor.is_none() {
        sqlx::query_scalar(
            "SELECT id FROM moderation_holds WHERE case_id = $1 AND scope_kind = $2 AND scope_id = $3 \
             AND reason = $4 AND created_by IS NULL AND released_at IS NULL ORDER BY id LIMIT 1",
        )
        .bind(req.case_id)
        .bind(scope_kind)
        .bind(scope_id)
        .bind(&reason)
        .fetch_optional(&mut *conn)
        .await?
    } else {
        None
    };
    let hold_id = match reused {
        Some(id) => id,
        None => {
            let id = ids();
            sqlx::query(
                "INSERT INTO moderation_holds (id, reason, created_by, case_id, case_ref, scope_kind, scope_id) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind(id)
            .bind(&reason)
            .bind(req.actor)
            .bind(req.case_id)
            .bind(req.case_id.to_string())
            .bind(scope_kind)
            .bind(scope_id)
            .execute(&mut *conn)
            .await?;
            id
        }
    };

    let mut out = HoldOutcome {
        hold_id: Some(hold_id),
        messages: 0,
        attachments: 0,
        submissions: 0,
        catalog_rows: 0,
        already_held: 0,
    };
    // Rows in scope, whether this hold froze them or an earlier one had.
    let covered: i64;
    match req.scope {
        HoldScope::Message(id) => {
            let m = freeze(conn, "messages", "id", id, hold_id).await?;
            if m.covered == 0 {
                return Err(ModError::NotFound("message"));
            }
            out.messages = m.frozen;
            let a = freeze(conn, "attachments", "message_id", id, hold_id).await?;
            out.attachments = a.frozen;
            covered = m.covered + a.covered;
        }
        HoldScope::Attachment(id) => {
            let a = freeze(conn, "attachments", "id", id, hold_id).await?;
            if a.covered == 0 {
                return Err(ModError::NotFound("attachment"));
            }
            out.attachments = a.frozen;
            covered = a.covered;
        }
        HoldScope::Submission(id) => {
            let s = freeze(conn, "submissions", "id", id, hold_id).await?;
            if s.covered == 0 {
                return Err(ModError::NotFound("submission"));
            }
            out.submissions = s.frozen;
            covered = s.covered;
        }
        HoldScope::LibrarySeries(id) => {
            let s = freeze(conn, "reading_series", "id", id, hold_id).await?;
            if s.covered == 0 {
                return Err(ModError::NotFound("series"));
            }
            let c = freeze(conn, "reading_chapters", "series_id", id, hold_id).await?;
            out.catalog_rows = s.frozen + c.frozen;
            covered = s.covered + c.covered;
        }
        HoldScope::LibraryChapter(id) => {
            let c = freeze(conn, "reading_chapters", "id", id, hold_id).await?;
            if c.covered == 0 {
                return Err(ModError::NotFound("chapter"));
            }
            out.catalog_rows = c.frozen;
            covered = c.covered;
        }
        HoldScope::StatusRing(id) => {
            let r = freeze(conn, "status_rings", "id", id, hold_id).await?;
            if r.covered == 0 {
                return Err(ModError::NotFound("ring"));
            }
            out.catalog_rows = r.frozen;
            covered = r.covered;
        }
        HoldScope::CinemaTitle(id) => {
            let t = freeze(conn, "video_titles", "id", id, hold_id).await?;
            if t.covered == 0 {
                return Err(ModError::NotFound("title"));
            }
            let e = freeze(conn, "video_episodes", "title_id", id, hold_id).await?;
            out.catalog_rows = t.frozen + e.frozen;
            covered = t.covered + e.covered;
        }
        HoldScope::CinemaEpisode(id) => {
            let e = freeze(conn, "video_episodes", "id", id, hold_id).await?;
            if e.covered == 0 {
                return Err(ModError::NotFound("episode"));
            }
            out.catalog_rows = e.frozen;
            covered = e.covered;
        }
        HoldScope::UserMessages {
            account_id,
            since_ms,
            until_ms,
        } => {
            if until_ms <= since_ms {
                return Err(ModError::Invalid(
                    "the window must end after it starts".into(),
                ));
            }
            // The id bound prunes message partitions; created_at keeps the window exact.
            let m = sqlx::query(
                "INSERT INTO moderation_hold_rows (hold_id, kind, row_id) \
                 SELECT $1, 'messages', id FROM messages WHERE author_id = $2 \
                 AND id >= sr_snowflake_floor(to_timestamp($3::double precision / 1000.0)) \
                 AND created_at >= to_timestamp($3::double precision / 1000.0) \
                 AND created_at < to_timestamp($4::double precision / 1000.0) \
                 ON CONFLICT (hold_id, kind, row_id) DO UPDATE SET row_id = EXCLUDED.row_id",
            )
            .bind(hold_id)
            .bind(account_id)
            .bind(since_ms)
            .bind(until_ms)
            .execute(&mut *conn)
            .await?
            .rows_affected();
            let n = sqlx::query(
                "UPDATE messages SET hold_id = $1 WHERE author_id = $2 AND hold_id IS NULL \
                 AND id >= sr_snowflake_floor(to_timestamp($3::double precision / 1000.0)) \
                 AND created_at >= to_timestamp($3::double precision / 1000.0) \
                 AND created_at < to_timestamp($4::double precision / 1000.0)",
            )
            .bind(hold_id)
            .bind(account_id)
            .bind(since_ms)
            .bind(until_ms)
            .execute(&mut *conn)
            .await?
            .rows_affected();
            out.messages = i64::try_from(n).unwrap_or(0);
            let am = sqlx::query(
                "INSERT INTO moderation_hold_rows (hold_id, kind, row_id) \
                 SELECT $1, 'attachments', a.id FROM attachments a JOIN messages m ON a.message_id = m.id \
                 WHERE m.author_id = $2 \
                 AND m.id >= sr_snowflake_floor(to_timestamp($3::double precision / 1000.0)) \
                 AND m.created_at >= to_timestamp($3::double precision / 1000.0) \
                 AND m.created_at < to_timestamp($4::double precision / 1000.0) \
                 ON CONFLICT (hold_id, kind, row_id) DO UPDATE SET row_id = EXCLUDED.row_id",
            )
            .bind(hold_id)
            .bind(account_id)
            .bind(since_ms)
            .bind(until_ms)
            .execute(&mut *conn)
            .await?
            .rows_affected();
            let a = sqlx::query(
                "UPDATE attachments a SET hold_id = $1 FROM messages m \
                 WHERE a.message_id = m.id AND m.author_id = $2 AND a.hold_id IS NULL \
                 AND m.id >= sr_snowflake_floor(to_timestamp($3::double precision / 1000.0)) \
                 AND m.created_at >= to_timestamp($3::double precision / 1000.0) \
                 AND m.created_at < to_timestamp($4::double precision / 1000.0)",
            )
            .bind(hold_id)
            .bind(account_id)
            .bind(since_ms)
            .bind(until_ms)
            .execute(&mut *conn)
            .await?
            .rows_affected();
            out.attachments = i64::try_from(a).unwrap_or(0);
            covered = i64::try_from(m + am).unwrap_or(0);
        }
    }

    let frozen = out.messages + out.attachments + out.submissions + out.catalog_rows;
    out.already_held = (covered - frozen).max(0);
    if reused.is_some() {
        // The case already has this hold on its timeline.
        if frozen == 0 {
            return Ok(out);
        }
    } else if covered == 0 {
        // Nothing in scope: do not leave an empty hold behind.
        sqlx::query("DELETE FROM moderation_holds WHERE id = $1")
            .bind(hold_id)
            .execute(&mut *conn)
            .await?;
        out.hold_id = None;
        return Ok(out);
    }
    push_event(
        conn,
        ids(),
        req.case_id,
        req.actor,
        "hold_placed",
        json!({
            "hold_id": hold_id.to_string(),
            "scope_kind": scope_kind,
            "scope_id": scope_id.to_string(),
            "reason": reason,
            "messages": out.messages,
            "attachments": out.attachments,
            "submissions": out.submissions,
            "catalog_rows": out.catalog_rows,
            "already_held": out.already_held,
        }),
    )
    .await?;
    Ok(out)
}

/// Placing and releasing take turns until the transaction ends. A release that read the covering holds while
/// another was being placed could otherwise unfreeze a row the new one covers.
///
/// LOCK ORDER: this lock comes first. A transaction that places or releases a hold takes it before it locks an
/// account, notice, case, message or ring row (report, case state change, takedown hold, uphold, reject and
/// restore, staff place and release). Taking it again inside [`place_hold_in`] or [`release_hold_in`] is free.
pub(crate) async fn lock_holds(conn: &mut PgConnection) -> ModResult<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('sr.moderation.holds')::bigint)")
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Every table a hold can freeze; each has `id` and `hold_id`.
const HELD_TABLES: [&str; 8] = [
    "messages",
    "attachments",
    "submissions",
    "reading_series",
    "reading_chapters",
    "video_titles",
    "video_episodes",
    "status_rings",
];

/// What [`freeze`] did: the rows in scope, and those of them no hold froze before.
struct Frozen {
    covered: i64,
    frozen: i64,
}

/// Record the rows of `table` whose `col` is `value` against the hold, and set `hold_id` on those no hold
/// freezes yet. Both names are literals of this module, never input.
async fn freeze(
    conn: &mut PgConnection,
    table: &'static str,
    col: &'static str,
    value: i64,
    hold_id: i64,
) -> ModResult<Frozen> {
    let sql = format!(
        "INSERT INTO moderation_hold_rows (hold_id, kind, row_id) \
         SELECT $1, '{table}', id FROM {table} WHERE {col} = $2 \
         ON CONFLICT (hold_id, kind, row_id) DO UPDATE SET row_id = EXCLUDED.row_id"
    );
    let in_scope = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(hold_id)
        .bind(value)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    let sql = format!("UPDATE {table} SET hold_id = $1 WHERE {col} = $2 AND hold_id IS NULL");
    let frozen = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(hold_id)
        .bind(value)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    Ok(Frozen {
        covered: i64::try_from(in_scope).unwrap_or(0),
        frozen: i64::try_from(frozen).unwrap_or(0),
    })
}

/// What releasing a hold did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseOutcome {
    pub messages: i64,
    pub attachments: i64,
    pub submissions: i64,
    pub catalog_rows: i64,
    /// Released messages that were already deleted from user view: the next purge run takes them.
    pub purgeable_messages: i64,
}

/// The other active hold that covers row `x` of `table`, or NULL. `$1` is the hold being released.
fn next_hold(table: &'static str) -> String {
    format!(
        "(SELECT r.hold_id FROM moderation_hold_rows r JOIN moderation_holds h ON h.id = r.hold_id \
          WHERE r.kind = '{table}' AND r.row_id = x.id AND r.hold_id <> $1 AND h.released_at IS NULL \
          ORDER BY r.hold_id LIMIT 1)"
    )
}

/// Release a hold on this transaction: every row it froze passes to another active hold that covers it, or has
/// `hold_id` cleared, and the hold is stamped. A deleted message that never got a `purge_after` (a delete while
/// held clears it, D-122) and is now free gets one, from its deletion time and the retention window, so it is
/// purgeable at the next job run. No permission check, no access log (see the module docs); it writes the case
/// event.
pub async fn release_hold_in(
    conn: &mut PgConnection,
    ids: &IdSource,
    hold_id: i64,
    actor: Option<i64>,
    reason: &str,
    limits: &Limits,
) -> ModResult<ReleaseOutcome> {
    let reason = rules::required_text("reason", reason, rules::MAX_REASON_CHARS)?;
    lock_holds(conn).await?;
    let row = sqlx::query(
        "SELECT case_id, released_at IS NOT NULL AS released FROM moderation_holds WHERE id = $1 FOR UPDATE",
    )
    .bind(hold_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(ModError::NotFound("hold"))?;
    if row.try_get::<bool, _>("released")? {
        return Err(conflict("The hold is already released"));
    }
    let case_id: Option<i64> = row.try_get("case_id")?;

    // Group DMs this hold may be keeping alive: their last member can have left while it held rows (wave 53,
    // SEC-AUD-006). Looked up before the rows are cleared; whether they go is decided after (D-559).
    let groups: Vec<i64> = sqlx::query_scalar(
        "SELECT c.id FROM channels c WHERE c.type = 3 AND c.id IN ( \
             SELECT channel_id FROM messages WHERE hold_id = $1 \
             UNION SELECT m.channel_id FROM attachments a JOIN messages m ON m.id = a.message_id \
                   WHERE a.hold_id = $1)",
    )
    .bind(hold_id)
    .fetch_all(&mut *conn)
    .await?;

    let other = next_hold("messages");
    let sql = format!(
        "UPDATE messages x SET hold_id = {other}, \
         purge_after = CASE WHEN x.visibility <> 'visible' AND x.purge_after IS NULL AND {other} IS NULL \
             THEN x.deleted_at + make_interval(days => $2) ELSE x.purge_after END \
         WHERE x.hold_id = $1 RETURNING (x.hold_id IS NULL AND x.visibility <> 'visible') AS purgeable"
    );
    let freed = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(hold_id)
        .bind(i32::try_from(limits.deleted_message_days).unwrap_or(30))
        .fetch_all(&mut *conn)
        .await?;
    let messages = i64::try_from(freed.len()).unwrap_or(0);
    let purgeable_messages = i64::try_from(
        freed
            .iter()
            .filter(|r| r.try_get::<bool, _>("purgeable").unwrap_or(false))
            .count(),
    )
    .unwrap_or(0);
    let (mut attachments, mut submissions, mut catalog_rows) = (0_i64, 0_i64, 0_i64);
    for table in HELD_TABLES.into_iter().skip(1) {
        let other = next_hold(table);
        let sql = format!("UPDATE {table} x SET hold_id = {other} WHERE x.hold_id = $1");
        let n = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(hold_id)
            .execute(&mut *conn)
            .await?
            .rows_affected();
        let n = i64::try_from(n).unwrap_or(0);
        match table {
            "attachments" => attachments = n,
            "submissions" => submissions = n,
            _ => catalog_rows += n,
        }
    }
    sqlx::query("DELETE FROM moderation_hold_rows WHERE hold_id = $1")
        .bind(hold_id)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "UPDATE moderation_holds SET released_at = now(), released_by = $2, release_reason = $3 WHERE id = $1",
    )
    .bind(hold_id)
    .bind(actor)
    .bind(&reason)
    .execute(&mut *conn)
    .await?;
    // D-559: a group DM left with no recipients and nothing else held is retired now, in this transaction. The
    // release is the one moment that knows; nobody can see such a group, so no gateway event is owed. Deleting
    // through `channels` keeps its messages for the 30-day window (migration 3060).
    let empty_groups_deleted = if groups.is_empty() {
        0
    } else {
        sqlx::query(
            "DELETE FROM channels c WHERE c.id = ANY($1) AND c.type = 3 \
               AND NOT EXISTS (SELECT 1 FROM channel_recipients r WHERE r.channel_id = c.id) \
               AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.channel_id = c.id AND m.hold_id IS NOT NULL) \
               AND NOT EXISTS (SELECT 1 FROM attachments a JOIN messages m ON m.id = a.message_id \
                               WHERE m.channel_id = c.id AND a.hold_id IS NOT NULL)",
        )
        .bind(&groups)
        .execute(&mut *conn)
        .await?
        .rows_affected()
    };
    let out = ReleaseOutcome {
        messages,
        attachments,
        submissions,
        catalog_rows,
        purgeable_messages,
    };
    if let Some(case_id) = case_id {
        push_event(
            conn,
            ids(),
            case_id,
            actor,
            "hold_released",
            json!({
                "hold_id": hold_id.to_string(),
                "reason": reason,
                "messages": out.messages,
                "attachments": out.attachments,
                "submissions": out.submissions,
                "catalog_rows": out.catalog_rows,
                "purgeable_messages": out.purgeable_messages,
                "empty_groups_deleted": empty_groups_deleted,
            }),
        )
        .await?;
    }
    if out.purgeable_messages > 0 {
        tracing::info!(
            hold = hold_id,
            purgeable = out.purgeable_messages,
            "hold released; deleted messages become purgeable at the next job run"
        );
    }
    Ok(out)
}

const HOLD_SELECT: &str = "SELECT h.id, h.case_id, h.scope_kind, h.scope_id, h.reason, h.created_by, \
    (extract(epoch FROM h.created_at) * 1000)::bigint AS created_ms, \
    (extract(epoch FROM h.released_at) * 1000)::bigint AS released_ms, h.release_reason, \
    (SELECT count(*) FROM moderation_hold_rows r WHERE r.hold_id = h.id AND r.kind = 'messages') AS messages, \
    (SELECT count(*) FROM moderation_hold_rows r WHERE r.hold_id = h.id AND r.kind = 'attachments') AS attachments, \
    (SELECT count(*) FROM moderation_hold_rows r WHERE r.hold_id = h.id AND r.kind = 'submissions') AS submissions, \
    (SELECT count(*) FROM moderation_hold_rows r WHERE r.hold_id = h.id \
       AND r.kind NOT IN ('messages', 'attachments', 'submissions')) AS catalog_rows, \
    (h.released_at IS NULL AND coalesce(h.reviewed_at, h.created_at) < now() - make_interval(days => $1)) AS review_due, \
    (h.erasure_flagged_at IS NOT NULL AND h.erasure_decision IS NULL AND h.released_at IS NULL) AS erasure_flagged, \
    h.erasure_request_id, h.erasure_basis \
    FROM moderation_holds h";

fn hold_from(r: &sqlx::postgres::PgRow) -> Result<HoldView, sqlx::Error> {
    Ok(HoldView {
        id: r.try_get("id")?,
        case_id: r.try_get("case_id")?,
        scope_kind: r.try_get("scope_kind")?,
        scope_id: r.try_get("scope_id")?,
        reason: r.try_get("reason")?,
        created_by: r.try_get("created_by")?,
        created_at_ms: r.try_get("created_ms")?,
        released_at_ms: r.try_get("released_ms")?,
        release_reason: r.try_get("release_reason")?,
        messages: r.try_get("messages")?,
        attachments: r.try_get("attachments")?,
        submissions: r.try_get("submissions")?,
        catalog_rows: r.try_get("catalog_rows")?,
        review_due: r.try_get("review_due")?,
        erasure_flagged: r.try_get("erasure_flagged")?,
        erasure_request_id: r.try_get("erasure_request_id")?,
        erasure_retained_basis: r.try_get("erasure_basis")?,
    })
}

pub(crate) async fn holds_of_case(
    conn: &mut PgConnection,
    case_id: i64,
    review_days: i64,
) -> ModResult<Vec<HoldView>> {
    let sql = format!("{HOLD_SELECT} WHERE h.case_id = $2 ORDER BY h.id");
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(i32::try_from(review_days).unwrap_or(90))
        .bind(case_id)
        .fetch_all(&mut *conn)
        .await?;
    rows.iter()
        .map(hold_from)
        .collect::<Result<_, _>>()
        .map_err(Into::into)
}

impl Moderation {
    /// Place a hold as platform staff (D-213): `MANAGE_CASES`, a reason, a case. Writes the case event and the
    /// access-log row in one transaction. `Conflict` when everything in scope was already held.
    pub async fn place_hold(
        &self,
        who: &Who<'_>,
        case_id: i64,
        scope: HoldScope,
        reason: Option<&str>,
    ) -> ModResult<HoldOutcome> {
        require_staff(who, P::MANAGE_CASES, "MANAGE_CASES")?;
        let reason = rules::reason(reason)?;
        let mut tx = self.pool.begin().await?;
        let out = place_hold_in(
            &mut tx,
            &self.ids,
            &HoldRequest {
                case_id,
                scope,
                reason: reason.clone(),
                actor: Some(who.user_id()),
            },
        )
        .await?;
        let Some(hold_id) = out.hold_id else {
            return Err(conflict("There is nothing in that scope to hold"));
        };
        let (kind, sid) = scope.parts();
        log_staff(
            &mut tx,
            who,
            AccessKind::AdminAction,
            "moderation.hold.place",
            ("case", case_id),
            &reason,
            json!({ "hold_id": hold_id.to_string(), "scope_kind": kind, "scope_id": sid.to_string(),
                    "messages": out.messages, "attachments": out.attachments, "submissions": out.submissions }),
        )
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    /// Release a hold as platform staff (`MANAGE_CASES`, a reason). Both directions are logged.
    pub async fn release_hold(
        &self,
        who: &Who<'_>,
        hold_id: i64,
        reason: Option<&str>,
    ) -> ModResult<ReleaseOutcome> {
        require_staff(who, P::MANAGE_CASES, "MANAGE_CASES")?;
        let reason = rules::reason(reason)?;
        let limits = self.limits().await?;
        let mut tx = self.pool.begin().await?;
        let out = release_hold_in(
            &mut tx,
            &self.ids,
            hold_id,
            Some(who.user_id()),
            &reason,
            &limits,
        )
        .await?;
        log_staff(
            &mut tx,
            who,
            AccessKind::AdminAction,
            "moderation.hold.release",
            ("hold", hold_id),
            &reason,
            json!({ "messages": out.messages, "attachments": out.attachments, "submissions": out.submissions,
                    "purgeable_messages": out.purgeable_messages }),
        )
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    /// Every hold, newest first, with the size of what it freezes and the review flag (spec 9, item 4).
    /// Platform staff with `MANAGE_CASES` only.
    pub async fn list_holds(
        &self,
        who: &Who<'_>,
        active_only: bool,
        limit: i64,
    ) -> ModResult<Vec<HoldView>> {
        require_staff(who, P::MANAGE_CASES, "MANAGE_CASES")?;
        let limits = self.limits().await?;
        let sql = format!(
            "{HOLD_SELECT} WHERE ($2 = FALSE OR h.released_at IS NULL) ORDER BY h.id DESC LIMIT $3"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(i32::try_from(limits.hold_review_days).unwrap_or(90))
            .bind(active_only)
            .bind(limit.clamp(1, 200))
            .fetch_all(&self.pool)
            .await?;
        rows.iter()
            .map(hold_from)
            .collect::<Result<_, _>>()
            .map_err(Into::into)
    }

    /// Mark a hold as looked at, so it leaves the review list until the next window (D-212). A decision to
    /// keep it, not a release.
    pub async fn mark_hold_reviewed(&self, who: &Who<'_>, hold_id: i64) -> ModResult<()> {
        require_staff(who, P::MANAGE_CASES, "MANAGE_CASES")?;
        // One transaction (SEC-AUD-083): the change, the case's timeline entry and the staff access-log row.
        let mut tx = self.pool.begin().await?;
        let case_id: Option<i64> = sqlx::query_scalar(
            "UPDATE moderation_holds SET reviewed_at = now() WHERE id = $1 AND released_at IS NULL RETURNING case_id",
        )
        .bind(hold_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(ModError::NotFound("hold"))?;
        if let Some(case_id) = case_id {
            push_event(
                &mut tx,
                self.next_id(),
                case_id,
                Some(who.user_id()),
                "hold_reviewed",
                json!({ "hold_id": hold_id.to_string() }),
            )
            .await?;
        }
        log_staff(
            &mut tx,
            who,
            AccessKind::AdminAction,
            "moderation.hold.reviewed",
            ("hold", hold_id),
            "",
            json!({ "case_id": case_id.map(|c| c.to_string()) }),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// The decision on a hold a deletion request met (MOD-DSR-005, spec section 6): keep the held rows, with a
    /// stated legal basis. The other answer is [`Self::release_hold`]. Staff decide, never the system. The
    /// basis is required (up to 500 characters); the flag is cleared; the case gets a timeline entry and the
    /// access log a row. `Conflict` when the hold is not flagged, was released, or was decided already.
    pub async fn retain_hold_after_erasure(
        &self,
        who: &Who<'_>,
        hold_id: i64,
        basis: Option<&str>,
    ) -> ModResult<()> {
        require_staff(who, P::MANAGE_CASES, "MANAGE_CASES")?;
        let basis = rules::reason(basis)?;
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "SELECT case_id, erasure_flagged_at IS NOT NULL AS flagged, erasure_decision IS NOT NULL AS decided, \
             released_at IS NOT NULL AS released FROM moderation_holds WHERE id = $1 FOR UPDATE",
        )
        .bind(hold_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(ModError::NotFound("hold"))?;
        let flagged: bool = row.try_get("flagged")?;
        let decided: bool = row.try_get("decided")?;
        let released: bool = row.try_get("released")?;
        if released {
            return Err(conflict("The hold was released"));
        }
        if !flagged {
            return Err(conflict("No deletion request has met this hold"));
        }
        if decided {
            return Err(conflict("This hold was already decided"));
        }
        let case_id: Option<i64> = row.try_get("case_id")?;
        sqlx::query(
            "UPDATE moderation_holds SET erasure_decision = 'retained', erasure_basis = $2, \
             erasure_decided_by = $3, erasure_decided_at = now() WHERE id = $1",
        )
        .bind(hold_id)
        .bind(&basis)
        .bind(who.user_id())
        .execute(&mut *tx)
        .await?;
        if let Some(case) = case_id {
            push_event(
                &mut tx,
                self.next_id(),
                case,
                Some(who.user_id()),
                "erasure_hold_retained",
                json!({ "hold_id": hold_id.to_string(), "basis": basis }),
            )
            .await?;
        }
        log_staff(
            &mut tx,
            who,
            AccessKind::AdminAction,
            "moderation.hold.retain_after_erasure",
            ("hold", hold_id),
            &basis,
            json!({}),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

/// Release the holds the system placed for a case (a report froze the message; `created_by` is empty), leaving
/// staff-placed holds alone. Used when the case is dismissed (D-328). Returns how many holds were released.
pub async fn release_system_holds_in(
    conn: &mut PgConnection,
    ids: &IdSource,
    case_id: i64,
    actor: Option<i64>,
    reason: &str,
    limits: &Limits,
) -> ModResult<usize> {
    let holds: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM moderation_holds WHERE case_id = $1 AND created_by IS NULL AND released_at IS NULL ORDER BY id",
    )
    .bind(case_id)
    .fetch_all(&mut *conn)
    .await?;
    for h in &holds {
        release_hold_in(conn, ids, *h, actor, reason, limits).await?;
    }
    Ok(holds.len())
}

/// Put the report hold back on a reopened case (D-328): the reported message, when it still exists and no
/// system hold of this case is in force. `None` when nothing was left to freeze.
pub async fn replace_system_hold_in(
    conn: &mut PgConnection,
    ids: &IdSource,
    case_id: i64,
) -> ModResult<Option<HoldOutcome>> {
    let row = sqlx::query(
        "SELECT target_kind, target_id, opened_by_kind FROM moderation_cases WHERE id = $1",
    )
    .bind(case_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(ModError::NotFound("case"))?;
    let kind: String = row.try_get("target_kind")?;
    let target: Option<i64> = row.try_get("target_id")?;
    let by: String = row.try_get("opened_by_kind")?;
    let (true, Some(msg), "report") = (kind == "message", target, by.as_str()) else {
        return Ok(None);
    };
    let active: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM moderation_holds WHERE case_id = $1 AND created_by IS NULL AND released_at IS NULL)",
    )
    .bind(case_id)
    .fetch_one(&mut *conn)
    .await?;
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM messages WHERE id = $1)")
        .bind(msg)
        .fetch_one(&mut *conn)
        .await?;
    if active || !exists {
        return Ok(None);
    }
    let out = place_hold_in(
        conn,
        ids,
        &HoldRequest {
            case_id,
            scope: HoldScope::Message(msg),
            reason: "Reported by a member".to_owned(),
            actor: None,
        },
    )
    .await?;
    Ok(out.hold_id.map(|_| out))
}
