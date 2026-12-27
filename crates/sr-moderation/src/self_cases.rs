//! "Nobody can open or act on a case about themselves" (D-1063). A case is about the viewer when its subject
//! is the viewer's account or Person. Such a case is missing from their lists and counts and every case route
//! answers 404. The one exception is the sole platform staff member, who would otherwise leave a report nobody
//! knows exists: they see the category and the reported content, never the reporter, and cannot act.

use sqlx::{PgConnection, Row};
use sr_core::PlatformPermissions as P;
use sr_core::permissions::Permissions;

use crate::error::{ModError, ModResult};
use crate::model::Who;
use crate::service::Moderation;

/// SQL that is true for a row of `moderation_cases c` that is **not** about `viewer`. The only value put into
/// the text is an `i64`.
pub(crate) fn not_about(viewer: i64) -> String {
    format!(
        "NOT COALESCE(c.subject_account_id = {viewer} \
         OR c.subject_person_id = (SELECT person_id FROM accounts WHERE id = {viewer}), FALSE)"
    )
}

/// Whether the case with these subject columns is about `viewer`.
pub(crate) async fn is_about(
    conn: &mut PgConnection,
    viewer: i64,
    subject_person: Option<i64>,
    subject_account: Option<i64>,
) -> ModResult<bool> {
    if subject_account == Some(viewer) {
        return Ok(true);
    }
    let Some(person) = subject_person else {
        return Ok(false);
    };
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM accounts WHERE id = $1 AND person_id = $2)",
    )
    .bind(viewer)
    .bind(person)
    .fetch_one(&mut *conn)
    .await?)
}

/// Whether `who` is platform staff with `MANAGE_CASES` and no other Person on the staff holds it.
pub(crate) async fn sole_case_staff(conn: &mut PgConnection, who: &Who<'_>) -> ModResult<bool> {
    let Who::Staff(c) = who else {
        return Ok(false);
    };
    if !c.permissions.has(P::MANAGE_CASES) {
        return Ok(false);
    }
    // The same people as the staff list: the Staff Server's owner, and appointed members by their roles.
    let another: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM guilds g JOIN accounts a ON a.state = 'active' \
         WHERE g.is_staff_guild \
           AND a.person_id IS DISTINCT FROM (SELECT person_id FROM accounts WHERE id = $1) \
           AND (g.owner_id = a.id OR (EXISTS (SELECT 1 FROM staff_appointments ap \
                    WHERE ap.account_id = a.id AND ap.revoked_at IS NULL) \
                AND EXISTS (SELECT 1 FROM member_roles mr JOIN roles r ON r.id = mr.role_id \
                    WHERE mr.guild_id = g.id AND mr.user_id = a.id \
                      AND (r.platform_permissions & $2) <> 0))))",
    )
    .bind(c.user_id)
    .bind((P::MANAGE_CASES | P::OWNER).bits() as i64)
    .fetch_one(&mut *conn)
    .await?;
    Ok(!another)
}

/// The filter a case list or count applies for `who`: `TRUE` for the sole platform staff member, otherwise
/// [`not_about`].
pub(crate) async fn list_filter(conn: &mut PgConnection, who: &Who<'_>) -> ModResult<String> {
    Ok(if sole_case_staff(conn, who).await? {
        "TRUE".to_owned()
    } else {
        not_about(who.user_id())
    })
}

impl Moderation {
    /// Refuse an action on a case about the caller: 404 for them, or `Forbidden` for the sole platform staff
    /// member, who already knows the case exists. A case that does not exist passes; the action answers for it.
    pub async fn refuse_own_case(&self, who: &Who<'_>, case_id: i64) -> ModResult<()> {
        let mut conn = self.pool.acquire().await?;
        let Some(row) = sqlx::query(
            "SELECT subject_person_id, subject_account_id FROM moderation_cases WHERE id = $1",
        )
        .bind(case_id)
        .fetch_optional(&mut *conn)
        .await?
        else {
            return Ok(());
        };
        let person = row.try_get("subject_person_id")?;
        let account = row.try_get("subject_account_id")?;
        if !is_about(&mut conn, who.user_id(), person, account).await? {
            return Ok(());
        }
        Err(if sole_case_staff(&mut conn, who).await? {
            ModError::Forbidden
        } else {
            ModError::NotFound("case")
        })
    }

    /// [`Self::refuse_own_case`] for the case a hold belongs to.
    pub async fn refuse_own_hold(&self, who: &Who<'_>, hold_id: i64) -> ModResult<()> {
        let case: Option<Option<i64>> =
            sqlx::query_scalar("SELECT case_id FROM moderation_holds WHERE id = $1")
                .bind(hold_id)
                .fetch_optional(&self.pool)
                .await?;
        match case.flatten() {
            Some(c) => self.refuse_own_case(who, c).await.map_err(|e| match e {
                ModError::NotFound(_) => ModError::NotFound("hold"),
                other => other,
            }),
            None => Ok(()),
        }
    }

    /// Every case about `viewer`, so lists owned elsewhere (holds, signals, the suspicion panel) can leave
    /// them out. Never part of an answer.
    pub async fn own_case_ids(&self, viewer: i64) -> ModResult<Vec<i64>> {
        let sql = format!(
            "SELECT c.id FROM moderation_cases c WHERE NOT ({})",
            not_about(viewer)
        );
        Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .fetch_all(&self.pool)
            .await?)
    }
}

/// Whether a server case about this subject has anybody left in the server to work it: the owner or a member
/// with a moderating permission, as another Person. If not, the case goes to platform staff (D-1063).
pub(crate) async fn another_server_moderator(
    conn: &mut PgConnection,
    guild: i64,
    subject_person: Option<i64>,
    subject_account: Option<i64>,
) -> ModResult<bool> {
    let moderates = (Permissions::ADMINISTRATOR | Permissions::MANAGE_MESSAGES).bits() as i64;
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM guilds g JOIN accounts a ON a.state = 'active' AND NOT a.is_bot \
         WHERE g.id = $1 \
           AND a.id IS DISTINCT FROM $2 AND a.person_id IS DISTINCT FROM $3 \
           AND (g.owner_id = a.id OR (EXISTS (SELECT 1 FROM guild_members m \
                    WHERE m.guild_id = g.id AND m.user_id = a.id) \
                AND EXISTS (SELECT 1 FROM roles r WHERE r.guild_id = g.id AND (r.permissions & $4) <> 0 \
                    AND (r.id = g.id OR EXISTS (SELECT 1 FROM member_roles mr \
                        WHERE mr.guild_id = g.id AND mr.user_id = a.id AND mr.role_id = r.id))))))",
    )
    .bind(guild)
    .bind(subject_account)
    .bind(subject_person)
    .bind(moderates)
    .fetch_one(&mut *conn)
    .await?)
}
