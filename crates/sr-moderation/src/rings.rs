//! Reports about status rings (PRF-RNG-001).
//!
//! A ring is reported like any other target (`target_kind = "status_ring"`). The reporter must be able to see the
//! ring right now (the audience rule `status_ring_visible_to`), so a ring that is hidden from them answers like
//! one that does not exist. Filing the report
//!
//! * snapshots what the ring says (kind, text, track, audience, times, file facts) into the case as private
//!   evidence, so the case can still act after the ring is gone;
//! * freezes the ring with a system hold (`HoldScope::StatusRing`): the `rings.expire` job and the author's
//!   delete leave row and object alone until the hold ends, and a photo or clip on the author's own mount is
//!   copied to the instance bucket by the job.
//!
//! Staff read the held file through [`Moderation::read_held_ring`], which writes the access-log row first.
//! A report alone does not hide a ring: it stays up until staff remove it from the case
//! ([`Moderation::remove_reported_ring`], D-1095) or it expires for its audience.

use serde_json::{Value, json};
use sqlx::{PgConnection, Row};
use sr_admin::AccessKind;
use sr_core::PlatformPermissions as P;

use crate::cases::load;
use crate::error::{ModError, ModResult, conflict};
use crate::holds::{HoldRequest, HoldScope, place_hold_in};
use crate::model::{Access, CaseState, CaseSummary, TargetKind, Who};
use crate::rules;
use crate::self_cases::list_filter;
use crate::service::{Moderation, log_staff, push_event, require_staff};

/// What the author is told (D-1095).
pub const RING_REMOVED_DM: &str = "Your status ring was removed by the SIDE ROOM staff.";

/// The author of a ring `reporter` can see, or `None` when the ring is hidden from them or not there.
pub(crate) async fn visible_author(
    conn: &mut PgConnection,
    ring: i64,
    reporter: i64,
) -> ModResult<Option<i64>> {
    Ok(sqlx::query_scalar(
        "SELECT r.author_id FROM status_rings r WHERE r.id = $1 AND status_ring_visible_to(r.id, $2)",
    )
    .bind(ring)
    .bind(reporter)
    .fetch_optional(&mut *conn)
    .await?)
}

/// The evidence payload of a ring, taken at report time. It never carries the viewer list.
pub(crate) async fn ring_snapshot(conn: &mut PgConnection, ring: i64) -> ModResult<Value> {
    let r = sqlx::query(
        "SELECT r.author_id, r.kind, r.body, r.track, r.audience, r.content_type, r.bytes, r.duration_ms, \
                r.mount_id, (r.object_key IS NOT NULL) AS has_object, \
                (extract(epoch FROM r.created_at) * 1000)::bigint AS created_ms, \
                (extract(epoch FROM r.expires_at) * 1000)::bigint AS expires_ms \
         FROM status_rings r WHERE r.id = $1",
    )
    .bind(ring)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(ModError::NotFound("ring"))?;
    Ok(json!({
        "kind": "status_ring",
        "id": ring.to_string(),
        "author_id": r.try_get::<i64, _>("author_id")?.to_string(),
        "ring_kind": r.try_get::<String, _>("kind")?,
        "text": r.try_get::<String, _>("body")?,
        "track": r.try_get::<Option<Value>, _>("track")?,
        "audience": r.try_get::<String, _>("audience")?,
        "content_type": r.try_get::<Option<String>, _>("content_type")?,
        "bytes": r.try_get::<Option<i64>, _>("bytes")?,
        "duration_ms": r.try_get::<Option<i32>, _>("duration_ms")?,
        "stored_on": if r.try_get::<bool, _>("has_object")? {
            Some(if r.try_get::<Option<i64>, _>("mount_id")? == Some(1) { "instance_bucket" } else { "author_mount" })
        } else {
            None
        },
        "created_at_ms": r.try_get::<i64, _>("created_ms")?,
        "expires_at_ms": r.try_get::<i64, _>("expires_ms")?,
    }))
}

/// Where a held ring's file is, for the logged read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldRing {
    /// The storage mount; 1 for the instance bucket (also for an evidence copy).
    pub mount_id: i64,
    /// Mount-relative key.
    pub object_key: String,
    pub content_type: String,
}

impl Moderation {
    /// Staff read the file of a held ring (platform staff with `MANAGE_CASES`; a reason is required). The access
    /// log row is written before the pointer is handed out. `NotFound` when the ring is not under a hold, so a
    /// ring nobody reported stays unreadable to staff too: a hold is the only way in.
    pub async fn read_held_ring(
        &self,
        who: &Who<'_>,
        ring: i64,
        reason: &str,
    ) -> ModResult<HeldRing> {
        require_staff(who, P::MANAGE_CASES, "MANAGE_CASES")?;
        let reason = rules::required_text("reason", reason, rules::MAX_REASON_CHARS)?;
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "SELECT CASE WHEN evidence_key IS NOT NULL THEN 1 ELSE mount_id END AS mount_id, \
                    COALESCE(evidence_key, object_key) AS object_key, content_type, hold_id \
             FROM status_rings WHERE id = $1 AND hold_id IS NOT NULL AND object_key IS NOT NULL",
        )
        .bind(ring)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(ModError::NotFound("ring"))?;
        // D-1063: not through the hold of a case about the viewer either.
        let not_own = list_filter(&mut tx, who).await?;
        let own: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT EXISTS(SELECT 1 FROM moderation_holds h JOIN moderation_cases c ON c.id = h.case_id \
             WHERE h.id = $1 AND NOT ({not_own}))"
        )))
        .bind(row.try_get::<i64, _>("hold_id")?)
        .fetch_one(&mut *tx)
        .await?;
        if own {
            return Err(ModError::NotFound("ring"));
        }
        log_staff(
            &mut tx,
            who,
            AccessKind::PrivateRead,
            "moderation.ring.read",
            ("status_ring", ring),
            &reason,
            json!({ "hold_id": row.try_get::<i64, _>("hold_id")?.to_string() }),
        )
        .await?;
        let out = HeldRing {
            mount_id: row.try_get("mount_id")?,
            object_key: row.try_get("object_key")?,
            content_type: row.try_get("content_type")?,
        };
        tx.commit().await?;
        Ok(out)
    }

    /// Staff remove a reported status ring from its case (D-1095, platform staff with `MANAGE_CASES`, a
    /// reason). The ring stops being served to everybody at once (`deleted_at`); row and file stay under the
    /// case's hold as evidence. The author gets the usual notice, which never names the reporter.
    pub async fn remove_reported_ring(
        &self,
        who: &Who<'_>,
        case_id: i64,
        reason: &str,
    ) -> ModResult<CaseSummary> {
        require_staff(who, P::MANAGE_CASES, "MANAGE_CASES")?;
        let reason = rules::reason(Some(reason))?;
        let mut tx = self.pool.begin().await?;
        crate::holds::lock_holds(&mut tx).await?;
        let case = load(&mut tx, who, case_id, Access::Manage, true).await?;
        let (TargetKind::StatusRing, Some(ring)) =
            (case.summary.target_kind, case.summary.target_id)
        else {
            return Err(conflict("This case is not about a status ring"));
        };
        let (author, hold, removed): (i64, Option<i64>, bool) = sqlx::query_as(
            "SELECT author_id, hold_id, deleted_at IS NOT NULL FROM status_rings \
             WHERE id = $1 FOR UPDATE",
        )
        .bind(ring)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| conflict("The ring is already gone"))?;
        if removed {
            return Err(conflict("The ring was already removed"));
        }
        // Removing never loses the evidence: a ring whose hold was released is frozen again first.
        if hold.is_none() {
            place_hold_in(
                &mut tx,
                &self.ids,
                &HoldRequest {
                    case_id,
                    scope: HoldScope::StatusRing(ring),
                    reason: "Reported by a member".to_owned(),
                    actor: None,
                },
            )
            .await?;
        }
        sqlx::query("UPDATE status_rings SET deleted_at = now() WHERE id = $1")
            .bind(ring)
            .execute(&mut *tx)
            .await?;
        push_event(
            &mut tx,
            self.next_id(),
            case_id,
            Some(who.user_id()),
            "action_performed",
            json!({ "action": "remove_ring", "note": reason }),
        )
        .await?;
        if rules::can_transition(case.summary.state, CaseState::Actioned) {
            sqlx::query(
                "UPDATE moderation_cases SET state = 'actioned', updated_at = now(), \
                 first_action_at = COALESCE(first_action_at, now()) WHERE id = $1",
            )
            .bind(case_id)
            .execute(&mut *tx)
            .await?;
            push_event(
                &mut tx,
                self.next_id(),
                case_id,
                Some(who.user_id()),
                "state_changed",
                json!({ "from": case.summary.state.as_str(), "to": "actioned" }),
            )
            .await?;
        }
        log_staff(
            &mut tx,
            who,
            AccessKind::AdminAction,
            "moderation.case.ring_remove",
            ("case", case_id),
            &reason,
            json!({ "ring_id": ring.to_string() }),
        )
        .await?;
        tx.commit().await?;
        self.dm_subject(author, RING_REMOVED_DM).await;
        self.case_summary_for(who, case_id).await
    }
}
