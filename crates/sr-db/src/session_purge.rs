//! D-1061: session rows, with their network address and browser string, are deleted 7 days after they
//! expire or are revoked. The sign-in history (`login_events`, 180 days) is separate and untouched.
//! A session's push subscriptions cascade with it.

use sqlx::PgPool;

use crate::DbResult;

/// Days a session row outlives its expiry or revocation.
pub const KEEP_DAYS: i32 = 7;
/// Rows deleted per statement.
const BATCH: i64 = 1_000;
/// Statements per run, so one run stays bounded; the next run takes the rest.
const MAX_BATCHES: u32 = 100;

/// Delete the sessions that ended more than [`KEEP_DAYS`] ago. Returns how many.
pub async fn purge_ended_sessions(pool: &PgPool) -> DbResult<u64> {
    let mut total = 0;
    for _ in 0..MAX_BATCHES {
        let n = sqlx::query(
            "DELETE FROM sessions WHERE id IN (SELECT id FROM sessions \
             WHERE revoked_at < now() - make_interval(days => $1) \
             OR expires_at < now() - make_interval(days => $1) LIMIT $2)",
        )
        .bind(KEEP_DAYS)
        .bind(BATCH)
        .execute(pool)
        .await?
        .rows_affected();
        total += n;
        if n < BATCH.unsigned_abs() {
            break;
        }
    }
    Ok(total)
}
