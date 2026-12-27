//! Postgres implementation of the Entrance [`AuthStore`] (open question 141).
//!
//! Sessions, TOTP, recovery codes and email tokens delegate to
//! [`PgAuthRepo`]. Accounts, invites, registration, trusted devices and the
//! platform audit log are SQL here. Times cross the boundary as Unix seconds.

use std::{fmt::Display, net::IpAddr};

use async_trait::async_trait;
use sqlx::{PgPool, Row};
use sr_auth::{
    email_token::EmailTokenPurpose,
    invite::InviteCode,
    repo::{
        EmailTokenRepository, RecoveryCodeRepository, SessionRecord, SessionRepository, TotpRecord,
        TotpRepository,
    },
    session::TokenHash,
    store::{
        AccountRecord, AccountState, AuthStore, DeleteRefusal, DeletedAccount, DiscordLink,
        EmailChangeApplied, EmailChangeRequest, EmailRevert, EmailRevertOutcome, InviteState,
        PasskeyRecord, RegisterRejection, RegisterTx, Registered, StoreError, StoreResult,
        TrustedDeviceRecord, UndoLinks, held_address, is_held_address,
    },
};

use crate::{
    auth_repo::{IdSource, PgAuthRepo},
    registration::{self, NewRegistration, Rejection},
};

fn store_err(e: impl Display) -> StoreError {
    StoreError(e.to_string())
}

/// Postgres-backed [`AuthStore`].
#[derive(Clone)]
pub struct PgAuthStore {
    pool: PgPool,
    repo: PgAuthRepo,
    ids: IdSource,
}

impl std::fmt::Debug for PgAuthStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgAuthStore").finish_non_exhaustive()
    }
}

impl PgAuthStore {
    /// `repo` must share `pool` (it does the session, TOTP and token work).
    pub fn new(pool: PgPool, repo: PgAuthRepo, ids: IdSource) -> Self {
        Self { pool, repo, ids }
    }

    fn next_id(&self) -> i64 {
        (self.ids)()
    }

    /// The platform audit row of a Discord link or unlink, written in the caller's transaction so the change
    /// and its audit row stand or fall together (D-608).
    async fn audit_discord(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        account_id: i64,
        action: &str,
        now: i64,
    ) -> StoreResult<()> {
        sqlx::query(
            "INSERT INTO platform_audit_log (id, actor_id, action, target_id, note, created_at) \n             VALUES ($1, $2, $3, $2, '', to_timestamp($4::float8))",
        )
        .bind(self.next_id())
        .bind(account_id)
        .bind(action)
        .bind(now as f64)
        .execute(&mut **tx)
        .await
        .map_err(store_err)?;
        Ok(())
    }
}

/// `true` when a write changed a row, `false` on a unique violation (the value
/// is taken), an error otherwise.
fn unique_to_false(r: Result<sqlx::postgres::PgQueryResult, sqlx::Error>) -> StoreResult<bool> {
    match r {
        Ok(done) => Ok(done.rows_affected() > 0),
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => Ok(false),
        Err(e) => Err(store_err(e)),
    }
}
const ACCOUNT_COLS: &str = "id, person_id, username::text AS username, display_name, \
    email::text AS email, email_verified_at IS NOT NULL AS email_verified, password_hash, \
    state::text AS state, age_confirmed, \
    EXTRACT(EPOCH FROM age_confirmed_at)::bigint AS age_confirmed_at, locale, flags";

fn account_from_row(r: &sqlx::postgres::PgRow) -> StoreResult<AccountRecord> {
    let state: String = r.try_get("state").map_err(store_err)?;
    Ok(AccountRecord {
        id: r.try_get("id").map_err(store_err)?,
        person_id: r.try_get("person_id").map_err(store_err)?,
        username: r.try_get("username").map_err(store_err)?,
        display_name: r.try_get("display_name").map_err(store_err)?,
        email: r.try_get("email").map_err(store_err)?,
        email_verified: r.try_get("email_verified").map_err(store_err)?,
        password_hash: r.try_get("password_hash").map_err(store_err)?,
        state: match state.as_str() {
            "active" => AccountState::Active,
            "deactivated" => AccountState::Deactivated,
            "deleted" => AccountState::Deleted,
            "platform_banned" => AccountState::PlatformBanned,
            other => return Err(StoreError(format!("unknown account state {other}"))),
        },
        age_confirmed: r.try_get("age_confirmed").map_err(store_err)?,
        age_confirmed_at: r.try_get("age_confirmed_at").map_err(store_err)?,
        locale: r.try_get("locale").map_err(store_err)?,
        flags: r.try_get("flags").map_err(store_err)?,
    })
}

macro_rules! passkey_select {
    ($tail:literal) => {
        concat!(
            "SELECT id, account_id, credential_id, cose_key, alg, sign_count, ",
            "backup_eligible, backup_state, aaguid, name, ",
            "EXTRACT(EPOCH FROM created_at)::BIGINT AS created_at, ",
            "EXTRACT(EPOCH FROM last_used_at)::BIGINT AS last_used_at ",
            $tail
        )
    };
}

fn passkey_from_row(r: &sqlx::postgres::PgRow) -> StoreResult<PasskeyRecord> {
    let aaguid: Option<Vec<u8>> = r.try_get("aaguid").map_err(store_err)?;
    Ok(PasskeyRecord {
        id: r.try_get("id").map_err(store_err)?,
        account_id: r.try_get("account_id").map_err(store_err)?,
        credential_id: r.try_get("credential_id").map_err(store_err)?,
        cose_key: r.try_get("cose_key").map_err(store_err)?,
        alg: r.try_get("alg").map_err(store_err)?,
        sign_count: r.try_get("sign_count").map_err(store_err)?,
        backup_eligible: r.try_get("backup_eligible").map_err(store_err)?,
        backup_state: r.try_get("backup_state").map_err(store_err)?,
        aaguid: aaguid.unwrap_or_default(),
        name: r.try_get("name").map_err(store_err)?,
        created_at: r.try_get("created_at").map_err(store_err)?,
        last_used_at: r.try_get("last_used_at").map_err(store_err)?,
    })
}

/// Move the account to `email`, verified, inside `tx`. `false` when another account has the
/// address; the transaction stays usable.
async fn set_email_in(
    tx: &mut sqlx::PgConnection,
    account_id: i64,
    email: &str,
) -> StoreResult<bool> {
    let mut sp = sqlx::Connection::begin(tx).await.map_err(store_err)?;
    let set = sqlx::query(
        "UPDATE accounts SET email = $2::citext, email_verified_at = now(), updated_at = now() \
         WHERE id = $1",
    )
    .bind(account_id)
    .bind(email)
    .execute(&mut *sp)
    .await;
    match set {
        Ok(_) => {
            sp.commit().await.map_err(store_err)?;
            Ok(true)
        }
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
            sp.rollback().await.map_err(store_err)?;
            Ok(false)
        }
        Err(e) => Err(store_err(e)),
    }
}

/// Remove every way of acting as the member that whoever held the account could have added
/// (D-1110). The Discord identity record stays (doc 09): only its sign-in link ends. Bots and
/// applications the member owns are untouched. Authenticator and recovery codes go only when
/// made after the change behind revert link `token_id` was requested.
async fn remove_sign_in_methods(
    tx: &mut sqlx::PgConnection,
    account_id: i64,
    token_id: i64,
) -> StoreResult<()> {
    for sql in [
        "DELETE FROM passkey_credentials WHERE account_id = $1",
        "UPDATE external_identities SET unlinked_at = now(), updated_at = now() \
         WHERE account_id = $1 AND provider = 'discord' AND unlinked_at IS NULL",
        "UPDATE oauth2_tokens SET revoked_at = now() WHERE revoked_at IS NULL \
         AND grant_id IN (SELECT id FROM oauth2_grants WHERE user_id = $1)",
        "DELETE FROM oauth2_codes \
         WHERE grant_id IN (SELECT id FROM oauth2_grants WHERE user_id = $1)",
        "UPDATE oauth2_grants SET revoked_at = now(), updated_at = now() \
         WHERE user_id = $1 AND revoked_at IS NULL",
        "DELETE FROM activity_proxy_tokens WHERE user_id = $1",
        "DELETE FROM push_subscriptions WHERE user_id = $1",
    ] {
        sqlx::query(sql)
            .bind(account_id)
            .execute(&mut *tx)
            .await
            .map_err(store_err)?;
    }
    for sql in [
        "DELETE FROM mfa_totp WHERE account_id = $1 AND (confirmed_at IS NULL \
         OR confirmed_at > (SELECT created_at FROM email_tokens WHERE id = $2))",
        "DELETE FROM recovery_codes WHERE account_id = $1 \
         AND created_at > (SELECT created_at FROM email_tokens WHERE id = $2)",
    ] {
        sqlx::query(sql)
            .bind(account_id)
            .bind(token_id)
            .execute(&mut *tx)
            .await
            .map_err(store_err)?;
    }
    Ok(())
}

#[async_trait]
impl AuthStore for PgAuthStore {
    async fn invite_issuer_person(&self, code: &InviteCode) -> StoreResult<Option<i64>> {
        sqlx::query_scalar(
            "SELECT a.person_id FROM platform_invites pi JOIN accounts a ON a.id = pi.issuer_account_id \n             WHERE pi.code = $1",
        )
        .bind(code.canonical())
        .fetch_optional(&self.pool)
        .await
        .map_err(store_err)
    }

    async fn invite_state(&self, code: &InviteCode) -> StoreResult<Option<InviteState>> {
        let state: Option<String> =
            sqlx::query_scalar("SELECT state::text FROM platform_invites WHERE code = $1")
                .bind(code.canonical())
                .fetch_optional(&self.pool)
                .await
                .map_err(store_err)?;
        Ok(match state.as_deref() {
            None => None,
            Some("open") => Some(InviteState::Open),
            Some("redeemed") => Some(InviteState::Redeemed),
            Some("revoked") => Some(InviteState::Revoked),
            Some(other) => return Err(StoreError(format!("unknown invite state {other}"))),
        })
    }

    async fn account_cap_override(&self) -> StoreResult<Option<u64>> {
        let v: Option<i64> = sqlx::query_scalar(
            "SELECT floor((value #>> '{}')::numeric)::bigint FROM platform_settings              WHERE key = 'accounts.cap' AND jsonb_typeof(value) = 'number'",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(store_err)?;
        Ok(v.and_then(|v| u64::try_from(v).ok()).filter(|v| *v > 0))
    }

    async fn invite_controls(&self) -> StoreResult<sr_auth::store::InviteControls> {
        let mut conn = self.pool.acquire().await.map_err(store_err)?;
        let locked = crate::registration::setting_bool(&mut conn, "invites.locked")
            .await
            .map_err(store_err)?;
        let credits: Option<i64> = sqlx::query_scalar(
            "SELECT floor((value #>> '{}')::numeric)::bigint FROM platform_settings \n             WHERE key = 'invites.default_credits' AND jsonb_typeof(value) = 'number'",
        )
        .fetch_optional(&mut *conn)
        .await
        .map_err(store_err)?;
        Ok(sr_auth::store::InviteControls {
            locked,
            default_credits: credits
                .and_then(|c| i32::try_from(c).ok())
                .filter(|c| *c >= 0),
        })
    }

    async fn counted_accounts(&self) -> StoreResult<u64> {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM accounts WHERE state = 'active' AND NOT is_bot",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(store_err)?;
        Ok(u64::try_from(n).unwrap_or(0))
    }

    async fn register(&self, tx: RegisterTx) -> StoreResult<Result<Registered, RegisterRejection>> {
        let outcome = registration::register_with_invite(
            &self.pool,
            &NewRegistration {
                account_id: tx.account_id,
                person_id: tx.new_person_id,
                ledger_ids: tx.ledger_ids,
                code: tx.code.canonical().to_owned(),
                username: tx.username,
                display_name: tx.display_name,
                email: tx.email,
                password_hash: tx.password_hash,
                discord_id: tx.discord_id,
                identity_id: tx.identity_id,
                account_cap: i64::try_from(tx.account_cap).unwrap_or(i64::MAX),
                initial_credits: tx.initial_credits,
            },
        )
        .await
        .map_err(store_err)?;
        Ok(match outcome {
            Ok(r) => Ok(Registered {
                account_id: r.account_id,
                issuer_id: r.issuer_id,
            }),
            Err(rej) => Err(match rej {
                Rejection::InviteUnavailable => RegisterRejection::InviteUnavailable,
                Rejection::AtCap => RegisterRejection::AtCap,
                Rejection::IssuerOutOfCredits => RegisterRejection::IssuerOutOfCredits,
                Rejection::PersonBanned => RegisterRejection::PersonBanned,
                Rejection::UsernameTaken => RegisterRejection::UsernameTaken,
                Rejection::EmailTaken => RegisterRejection::EmailTaken,
                Rejection::Locked => RegisterRejection::Locked,
            }),
        })
    }

    async fn username_exists(&self, username: &str) -> StoreResult<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM accounts WHERE username = $1) \n             OR EXISTS(SELECT 1 FROM deleted_accounts WHERE username = $1 AND username_release_at > now())",
        )
            .bind(username)
            .fetch_one(&self.pool)
            .await
            .map_err(store_err)
    }

    async fn find_by_login(&self, login: &str) -> StoreResult<Option<AccountRecord>> {
        if is_held_address(login) {
            return Ok(None);
        }
        let sql = format!(
            "SELECT {ACCOUNT_COLS} FROM accounts WHERE username = $1 OR email = $1 LIMIT 1"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(login)
            .fetch_optional(&self.pool)
            .await
            .map_err(store_err)?;
        row.as_ref().map(account_from_row).transpose()
    }

    async fn find_by_email(&self, email: &str) -> StoreResult<Option<AccountRecord>> {
        if is_held_address(email) {
            return Ok(None);
        }
        let sql = format!("SELECT {ACCOUNT_COLS} FROM accounts WHERE email = $1 LIMIT 1");
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(email)
            .fetch_optional(&self.pool)
            .await
            .map_err(store_err)?;
        row.as_ref().map(account_from_row).transpose()
    }

    async fn find_by_id(&self, id: i64) -> StoreResult<Option<AccountRecord>> {
        let sql = format!("SELECT {ACCOUNT_COLS} FROM accounts WHERE id = $1");
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(store_err)?;
        row.as_ref().map(account_from_row).transpose()
    }

    async fn find_by_discord(&self, provider_user_id: &str) -> StoreResult<Option<AccountRecord>> {
        let sql = format!(
            "SELECT {ACCOUNT_COLS} FROM accounts WHERE id = (SELECT account_id FROM \
             external_identities WHERE provider = 'discord' AND provider_user_id = $1 \
             AND unlinked_at IS NULL)"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(provider_user_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(store_err)?;
        row.as_ref().map(account_from_row).transpose()
    }

    async fn discord_linked(&self, account_id: i64) -> StoreResult<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM external_identities WHERE account_id = $1 \
             AND provider = 'discord' AND unlinked_at IS NULL)",
        )
        .bind(account_id)
        .fetch_one(&self.pool)
        .await
        .map_err(store_err)
    }

    async fn link_discord(
        &self,
        account_id: i64,
        identity_id: i64,
        provider_user_id: &str,
        now: i64,
    ) -> StoreResult<DiscordLink> {
        let mut tx = self.pool.begin().await.map_err(store_err)?;
        // Serialise the checks per account so two callbacks cannot link two identities.
        sqlx::query("SELECT id FROM accounts WHERE id = $1 FOR UPDATE")
            .bind(account_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(store_err)?;
        // The identity's holder: its live row, or else the newest row its person unlinked (a soft
        // unlink never frees the identity, D-030). Rows a staff move left behind (K-20,
        // `moved_to_account_id`) are history and never the holder.
        let owner: Option<(i64, i64)> = sqlx::query_as(
            "SELECT id, account_id FROM external_identities \
             WHERE provider = 'discord' AND provider_user_id = $1 \
             AND moved_to_account_id IS NULL \
             ORDER BY (unlinked_at IS NULL) DESC, id DESC LIMIT 1",
        )
        .bind(provider_user_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_err)?;
        if let Some((row_id, owner)) = owner {
            if owner != account_id {
                return Ok(DiscordLink::TakenByOther);
            }
            sqlx::query(
                "UPDATE external_identities SET unlinked_at = NULL, updated_at = now() \
                 WHERE id = $1",
            )
            .bind(row_id)
            .execute(&mut *tx)
            .await
            .map_err(store_err)?;
            self.audit_discord(&mut tx, account_id, "auth.discord_link", now)
                .await?;
            tx.commit().await.map_err(store_err)?;
            return Ok(DiscordLink::Linked);
        }
        let has_one: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM external_identities WHERE account_id = $1 \
             AND provider = 'discord' AND unlinked_at IS NULL)",
        )
        .bind(account_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(store_err)?;
        if has_one {
            return Ok(DiscordLink::AlreadyLinked);
        }
        sqlx::query(
            "INSERT INTO external_identities (id, account_id, provider, provider_user_id) \
             VALUES ($1, $2, 'discord', $3)",
        )
        .bind(identity_id)
        .bind(account_id)
        .bind(provider_user_id)
        .execute(&mut *tx)
        .await
        .map_err(store_err)?;
        self.audit_discord(&mut tx, account_id, "auth.discord_link", now)
            .await?;
        tx.commit().await.map_err(store_err)?;
        Ok(DiscordLink::Linked)
    }

    async fn unlink_discord(&self, account_id: i64, now: i64) -> StoreResult<bool> {
        let mut tx = self.pool.begin().await.map_err(store_err)?;
        let n = sqlx::query(
            "UPDATE external_identities SET unlinked_at = now(), updated_at = now() \
             WHERE account_id = $1 AND provider = 'discord' AND unlinked_at IS NULL",
        )
        .bind(account_id)
        .execute(&mut *tx)
        .await
        .map_err(store_err)?
        .rows_affected();
        if n > 0 {
            self.audit_discord(&mut tx, account_id, "auth.discord_unlink", now)
                .await?;
        }
        tx.commit().await.map_err(store_err)?;
        Ok(n > 0)
    }

    async fn set_password_hash(&self, id: i64, hash: &str) -> StoreResult<()> {
        sqlx::query("UPDATE accounts SET password_hash = $2, updated_at = now() WHERE id = $1")
            .bind(id)
            .bind(hash)
            .execute(&self.pool)
            .await
            .map_err(store_err)?;
        Ok(())
    }

    async fn mark_email_verified(&self, id: i64) -> StoreResult<()> {
        sqlx::query(
            "UPDATE accounts SET email_verified_at = COALESCE(email_verified_at, now()), \
             updated_at = now() WHERE id = $1",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(store_err)?;
        Ok(())
    }

    async fn set_declared_min_age(&self, account_id: i64, age: u8) -> StoreResult<()> {
        sqlx::query("UPDATE accounts SET age_declared = $2 WHERE id = $1")
            .bind(account_id)
            .bind(i16::from(age))
            .execute(&self.pool)
            .await
            .map_err(store_err)?;
        Ok(())
    }

    async fn set_age_confirmed(&self, id: i64, confirmed: bool, now: i64) -> StoreResult<()> {
        // An account staff found to be underage (MOD-AGE-003) cannot answer "yes" until the lock is lifted;
        // its "no" is still recorded.
        sqlx::query(
            "UPDATE accounts SET age_confirmed = $2, \
             age_confirmed_at = CASE WHEN $2 THEN COALESCE(age_confirmed_at, to_timestamp($3::float8)) \
             ELSE NULL END, updated_at = now() WHERE id = $1 AND (NOT $2 OR age_locked_at IS NULL)",
        )
        .bind(id)
        .bind(confirmed)
        .bind(now as f64)
        .execute(&self.pool)
        .await
        .map_err(store_err)?;
        Ok(())
    }

    async fn reset_age_confirmed(&self, id: i64) -> StoreResult<()> {
        // The reset is counted in the same statement, without the account (staff dashboard, spec 7).
        sqlx::query(
            "WITH u AS (UPDATE accounts SET age_confirmed = NULL, age_confirmed_at = NULL, \
             updated_at = now() WHERE id = $1 RETURNING 1) \
             INSERT INTO age_gate_resets (source) SELECT 'self' FROM u",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(store_err)?;
        Ok(())
    }

    async fn set_locale(&self, id: i64, locale: &str) -> StoreResult<()> {
        sqlx::query("UPDATE accounts SET locale = $2, updated_at = now() WHERE id = $1")
            .bind(id)
            .bind(locale)
            .execute(&self.pool)
            .await
            .map_err(store_err)?;
        Ok(())
    }

    async fn set_display_name(&self, id: i64, display_name: Option<&str>) -> StoreResult<()> {
        sqlx::query("UPDATE accounts SET display_name = $2, updated_at = now() WHERE id = $1")
            .bind(id)
            .bind(display_name)
            .execute(&self.pool)
            .await
            .map_err(store_err)?;
        Ok(())
    }

    async fn set_username(&self, id: i64, username: &str) -> StoreResult<bool> {
        let r = sqlx::query("UPDATE accounts SET username = $2, updated_at = now() WHERE id = $1")
            .bind(id)
            .bind(username)
            .execute(&self.pool)
            .await;
        unique_to_false(r)
    }

    async fn email_change_request(&self, req: &EmailChangeRequest<'_>) -> StoreResult<bool> {
        let mut tx = self.pool.begin().await.map_err(store_err)?;
        // The account row is the lock shared with confirm, revert and cancel.
        let Some((email, verified)) = sqlx::query_as::<_, (String, bool)>(
            "SELECT email::text, email_verified_at IS NOT NULL FROM accounts \
             WHERE id = $1 FOR UPDATE",
        )
        .bind(req.user_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_err)?
        else {
            return Ok(false);
        };
        let live: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM sessions WHERE id = $1 AND account_id = $2 \
             AND revoked_at IS NULL)",
        )
        .bind(req.session_id)
        .bind(req.user_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(store_err)?;
        if !live || !email.eq_ignore_ascii_case(req.old_email) || verified != req.old_verified {
            return Ok(false);
        }
        sqlx::query(
            "DELETE FROM email_tokens WHERE account_id = $1 \
             AND purpose = 'change_email'::email_token_purpose AND used_at IS NULL",
        )
        .bind(req.user_id)
        .execute(&mut *tx)
        .await
        .map_err(store_err)?;
        let undo_purpose = if verified {
            "revert_email_change"
        } else {
            "cancel_email_change"
        };
        for (purpose, address, hash, expires_at) in [
            ("change_email", req.new_email, &req.hash, req.expires_at),
            (
                undo_purpose,
                email.as_str(),
                &req.undo_hash,
                req.undo_expires_at,
            ),
        ] {
            sqlx::query(
                "INSERT INTO email_tokens (id, account_id, purpose, email, token_hash, expires_at) \
                 VALUES ($1, $2, $3::email_token_purpose, $4, $5, to_timestamp($6::float8))",
            )
            .bind(self.next_id())
            .bind(req.user_id)
            .bind(purpose)
            .bind(address)
            .bind(hash.as_bytes().as_slice())
            .bind(expires_at as f64)
            .execute(&mut *tx)
            .await
            .map_err(store_err)?;
        }
        tx.commit().await.map_err(store_err)?;
        Ok(true)
    }

    async fn email_change_apply(
        &self,
        hash: &TokenHash,
        now: i64,
        undo: &UndoLinks,
    ) -> StoreResult<Option<EmailChangeApplied>> {
        let mut tx = self.pool.begin().await.map_err(store_err)?;
        let owner: Option<i64> = sqlx::query_scalar(
            "SELECT account_id FROM email_tokens WHERE token_hash = $1 \
             AND purpose = 'change_email'::email_token_purpose",
        )
        .bind(hash.as_bytes().as_slice())
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_err)?;
        let Some(account_id) = owner else {
            return Ok(None);
        };
        let account: Option<(String, bool, String)> = sqlx::query_as(
            "SELECT email::text, email_verified_at IS NOT NULL, locale FROM accounts \
             WHERE id = $1 FOR UPDATE",
        )
        .bind(account_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_err)?;
        let Some((old_email, old_verified, locale)) = account else {
            return Ok(None);
        };
        // Checked after the lock: a revert or reset that committed first has deleted the row.
        let used: Option<(i64, String)> = sqlx::query_as(
            "UPDATE email_tokens SET used_at = to_timestamp($2::float8), updated_at = now() \
             WHERE token_hash = $1 AND purpose = 'change_email'::email_token_purpose \
             AND used_at IS NULL AND expires_at > to_timestamp($2::float8) \
             RETURNING id, email::text",
        )
        .bind(hash.as_bytes().as_slice())
        .bind(now as f64)
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_err)?;
        let Some((token_id, new_email)) = used else {
            return Ok(None);
        };
        let taken = !set_email_in(&mut tx, account_id, &new_email).await?;
        if !taken {
            let (purpose, undo_hash) = if old_verified {
                ("revert_email_change", &undo.restore)
            } else {
                ("cancel_email_change", &undo.cancel)
            };
            // Dated as the request, not the confirmation: a revert through this link removes
            // the two-factor methods enrolled since the change was asked for (D-1110).
            sqlx::query(
                "INSERT INTO email_tokens \
                 (id, account_id, purpose, email, token_hash, expires_at, created_at) \
                 SELECT $1, $2, $3::email_token_purpose, $4, $5, to_timestamp($6::float8), \
                 created_at FROM email_tokens WHERE id = $7",
            )
            .bind(self.next_id())
            .bind(account_id)
            .bind(purpose)
            .bind(&old_email)
            .bind(undo_hash.as_bytes().as_slice())
            .bind(undo.expires_at as f64)
            .bind(token_id)
            .execute(&mut *tx)
            .await
            .map_err(store_err)?;
        }
        tx.commit().await.map_err(store_err)?;
        Ok(Some(EmailChangeApplied {
            account_id,
            old_email,
            old_verified,
            locale,
            taken,
        }))
    }

    async fn email_change_cancel(&self, user_id: i64) -> StoreResult<bool> {
        let mut tx = self.pool.begin().await.map_err(store_err)?;
        // Waits for a request in flight, so its row is visible to the delete.
        sqlx::query("SELECT id FROM accounts WHERE id = $1 FOR UPDATE")
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(store_err)?;
        let r = sqlx::query(
            "DELETE FROM email_tokens WHERE account_id = $1 \
             AND purpose = 'change_email'::email_token_purpose AND used_at IS NULL",
        )
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(store_err)?;
        tx.commit().await.map_err(store_err)?;
        Ok(r.rows_affected() > 0)
    }

    async fn email_revert(&self, hash: &TokenHash, now: i64) -> StoreResult<Option<EmailRevert>> {
        let mut tx = self.pool.begin().await.map_err(store_err)?;
        let owner: Option<i64> = sqlx::query_scalar(
            "SELECT account_id FROM email_tokens WHERE token_hash = $1 \
             AND purpose = 'revert_email_change'::email_token_purpose",
        )
        .bind(hash.as_bytes().as_slice())
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_err)?;
        let Some(account_id) = owner else {
            return Ok(None);
        };
        // The account row is the lock: two links of one account are used one after the other.
        let account: Option<(String, String, String)> = sqlx::query_as(
            "SELECT email::text, state::text, locale FROM accounts WHERE id = $1 FOR UPDATE",
        )
        .bind(account_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_err)?;
        let Some((current, state, locale)) = account else {
            return Ok(None);
        };
        if state != "active" && state != "deactivated" {
            return Ok(None);
        }
        // Single use: only one caller sees the row come back.
        let used: Option<(i64, String, bool)> = sqlx::query_as(
            "UPDATE email_tokens SET used_at = to_timestamp($2::float8), updated_at = now() \
             WHERE token_hash = $1 AND purpose = 'revert_email_change'::email_token_purpose \
             AND used_at IS NULL AND expires_at > to_timestamp($2::float8) \
             RETURNING id, email::text, email = $3::citext",
        )
        .bind(hash.as_bytes().as_slice())
        .bind(now as f64)
        .bind(&current)
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_err)?;
        let Some((token_id, old, unchanged)) = used else {
            return Ok(None);
        };
        // Newer links belong to whoever held the account later; older ones stay usable.
        sqlx::query(
            "UPDATE email_tokens SET used_at = to_timestamp($3::float8), updated_at = now() \
             WHERE account_id = $1 AND purpose = 'revert_email_change'::email_token_purpose \
             AND used_at IS NULL AND id > $2",
        )
        .bind(account_id)
        .bind(token_id)
        .bind(now as f64)
        .execute(&mut *tx)
        .await
        .map_err(store_err)?;
        let pending = sqlx::query(
            "DELETE FROM email_tokens WHERE account_id = $1 \
             AND purpose = 'change_email'::email_token_purpose AND used_at IS NULL",
        )
        .bind(account_id)
        .execute(&mut *tx)
        .await
        .map_err(store_err)?
        .rows_affected()
            > 0;

        let outcome = if unchanged && pending {
            EmailRevertOutcome::Cancelled
        } else {
            let outcome = if unchanged {
                EmailRevertOutcome::SignedOut
            } else {
                // A savepoint, so an address now held elsewhere does not abort the rest.
                let restored = set_email_in(&mut tx, account_id, &old).await?;
                if !restored {
                    // The attacker's address must not stay usable (D-1110): no mail reaches
                    // the placeholder, and only staff can give the account a real address.
                    sqlx::query(
                        "UPDATE accounts SET email = $2::citext, email_verified_at = NULL, \
                         updated_at = now() WHERE id = $1",
                    )
                    .bind(account_id)
                    .bind(held_address(account_id))
                    .execute(&mut *tx)
                    .await
                    .map_err(store_err)?;
                }
                // An unusable hash, as a forced reset sets: only "Forgot password" gets back in.
                sqlx::query(
                    "UPDATE accounts SET password_hash = '!', updated_at = now() WHERE id = $1",
                )
                .bind(account_id)
                .execute(&mut *tx)
                .await
                .map_err(store_err)?;
                sqlx::query(
                    "UPDATE email_tokens SET used_at = to_timestamp($2::float8), \
                     updated_at = now() WHERE account_id = $1 AND used_at IS NULL \
                     AND purpose IN ('reset_password'::email_token_purpose, \
                     'login_link'::email_token_purpose, 'verify_email'::email_token_purpose)",
                )
                .bind(account_id)
                .bind(now as f64)
                .execute(&mut *tx)
                .await
                .map_err(store_err)?;
                remove_sign_in_methods(&mut tx, account_id, token_id).await?;
                if restored {
                    EmailRevertOutcome::Restored {
                        removed: current,
                        restored: old,
                    }
                } else {
                    EmailRevertOutcome::AddressTaken
                }
            };
            sqlx::query(
                "UPDATE sessions SET revoked_at = now(), updated_at = now() \
                 WHERE account_id = $1 AND revoked_at IS NULL",
            )
            .bind(account_id)
            .execute(&mut *tx)
            .await
            .map_err(store_err)?;
            sqlx::query(
                "UPDATE trusted_devices SET revoked_at = now(), updated_at = now() \
                 WHERE account_id = $1 AND revoked_at IS NULL",
            )
            .bind(account_id)
            .execute(&mut *tx)
            .await
            .map_err(store_err)?;
            outcome
        };
        tx.commit().await.map_err(store_err)?;
        Ok(Some(EmailRevert {
            account_id,
            locale,
            outcome,
        }))
    }

    async fn record_login(
        &self,
        account_id: i64,
        ip: Option<IpAddr>,
        success: bool,
        now: i64,
    ) -> StoreResult<()> {
        sqlx::query(
            "INSERT INTO login_events (id, account_id, ip, success, created_at) \
             VALUES ($1, $2, $3::inet, $4, to_timestamp($5::float8))",
        )
        .bind(self.next_id())
        .bind(account_id)
        .bind(ip.map(|a| a.to_string()))
        .bind(success)
        .bind(now as f64)
        .execute(&self.pool)
        .await
        .map_err(store_err)?;
        Ok(())
    }

    async fn session_mfa_verified_at(&self, session_id: i64) -> StoreResult<Option<i64>> {
        sqlx::query_scalar(
            "SELECT EXTRACT(EPOCH FROM mfa_verified_at)::BIGINT FROM sessions              WHERE id = $1 AND revoked_at IS NULL",
        )
        .bind(session_id)
        .fetch_optional(&self.pool)
        .await
        .map(Option::flatten)
        .map_err(store_err)
    }

    async fn session_mark_mfa_verified(&self, session_id: i64, at: i64) -> StoreResult<()> {
        sqlx::query("UPDATE sessions SET mfa_verified_at = to_timestamp($2::float8) WHERE id = $1")
            .bind(session_id)
            .bind(at as f64)
            .execute(&self.pool)
            .await
            .map_err(store_err)?;
        Ok(())
    }

    async fn set_email(&self, id: i64, email: &str) -> StoreResult<bool> {
        let r = sqlx::query(
            "UPDATE accounts SET email = $2, email_verified_at = now(), updated_at = now() \
             WHERE id = $1",
        )
        .bind(id)
        .bind(email)
        .execute(&self.pool)
        .await;
        unique_to_false(r)
    }
    async fn create_session(&self, rec: SessionRecord) -> StoreResult<()> {
        SessionRepository::create(&self.repo, rec)
            .await
            .map_err(store_err)
    }

    async fn list_sessions(&self, user_id: i64, now: i64) -> StoreResult<Vec<SessionRecord>> {
        SessionRepository::list_for_user(&self.repo, user_id, now)
            .await
            .map_err(store_err)
    }

    async fn revoke_session(&self, user_id: i64, session_id: i64) -> StoreResult<bool> {
        SessionRepository::revoke(&self.repo, user_id, session_id)
            .await
            .map_err(store_err)
    }

    async fn revoke_sessions_except(&self, user_id: i64, keep: Option<i64>) -> StoreResult<u64> {
        SessionRepository::revoke_all_except(&self.repo, user_id, keep)
            .await
            .map_err(store_err)
    }

    async fn trusted_device_put(
        &self,
        user_id: i64,
        hash: &TokenHash,
        device_name: Option<&str>,
        expires_at: i64,
    ) -> StoreResult<()> {
        sqlx::query(
            "INSERT INTO trusted_devices (id, account_id, token_hash, device_name, expires_at) \
             VALUES ($1, $2, $3, $4, to_timestamp($5::float8))",
        )
        .bind(self.next_id())
        .bind(user_id)
        .bind(hash.as_bytes().as_slice())
        .bind(device_name)
        .bind(expires_at as f64)
        .execute(&self.pool)
        .await
        .map_err(store_err)?;
        Ok(())
    }

    async fn trusted_device_matches(
        &self,
        user_id: i64,
        hash: &TokenHash,
        now: i64,
    ) -> StoreResult<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM trusted_devices WHERE account_id = $1 \
             AND token_hash = $2 AND revoked_at IS NULL AND expires_at > to_timestamp($3::float8))",
        )
        .bind(user_id)
        .bind(hash.as_bytes().as_slice())
        .bind(now as f64)
        .fetch_one(&self.pool)
        .await
        .map_err(store_err)
    }

    async fn trusted_devices_list(
        &self,
        user_id: i64,
        now: i64,
    ) -> StoreResult<Vec<TrustedDeviceRecord>> {
        let rows = sqlx::query(
            "SELECT id, device_name, EXTRACT(EPOCH FROM created_at)::BIGINT AS created_at, \
             EXTRACT(EPOCH FROM expires_at)::BIGINT AS expires_at FROM trusted_devices \
             WHERE account_id = $1 AND revoked_at IS NULL AND expires_at > to_timestamp($2::float8) \
             ORDER BY created_at DESC",
        )
        .bind(user_id)
        .bind(now as f64)
        .fetch_all(&self.pool)
        .await
        .map_err(store_err)?;
        rows.iter()
            .map(|r| {
                Ok(TrustedDeviceRecord {
                    id: r.try_get("id").map_err(store_err)?,
                    device_name: r.try_get("device_name").map_err(store_err)?,
                    created_at: r.try_get("created_at").map_err(store_err)?,
                    expires_at: r.try_get("expires_at").map_err(store_err)?,
                })
            })
            .collect()
    }

    async fn trusted_device_revoke(&self, user_id: i64, id: i64) -> StoreResult<bool> {
        let r = sqlx::query(
            "UPDATE trusted_devices SET revoked_at = now(), updated_at = now() \
             WHERE id = $1 AND account_id = $2 AND revoked_at IS NULL",
        )
        .bind(id)
        .bind(user_id)
        .execute(&self.pool)
        .await
        .map_err(store_err)?;
        Ok(r.rows_affected() > 0)
    }

    async fn trusted_devices_revoke_all(&self, user_id: i64) -> StoreResult<u64> {
        let r = sqlx::query(
            "UPDATE trusted_devices SET revoked_at = now(), updated_at = now() \
             WHERE account_id = $1 AND revoked_at IS NULL",
        )
        .bind(user_id)
        .execute(&self.pool)
        .await
        .map_err(store_err)?;
        Ok(r.rows_affected())
    }

    async fn totp_get(&self, user_id: i64) -> StoreResult<Option<TotpRecord>> {
        TotpRepository::get(&self.repo, user_id)
            .await
            .map_err(store_err)
    }

    async fn totp_put_pending(&self, user_id: i64, secret: &[u8]) -> StoreResult<()> {
        TotpRepository::put_pending(&self.repo, user_id, secret)
            .await
            .map_err(store_err)
    }

    async fn totp_confirm(&self, user_id: i64, step: u64) -> StoreResult<()> {
        TotpRepository::confirm(&self.repo, user_id, step)
            .await
            .map_err(store_err)
    }

    async fn totp_consume_step(&self, user_id: i64, step: u64) -> StoreResult<bool> {
        TotpRepository::consume_step(&self.repo, user_id, step)
            .await
            .map_err(store_err)
    }

    async fn totp_delete(&self, user_id: i64) -> StoreResult<()> {
        TotpRepository::delete(&self.repo, user_id)
            .await
            .map_err(store_err)
    }

    async fn recovery_replace_all(&self, user_id: i64, hashes: &[TokenHash]) -> StoreResult<()> {
        RecoveryCodeRepository::replace_all(&self.repo, user_id, hashes)
            .await
            .map_err(store_err)
    }

    async fn recovery_list_unused(&self, user_id: i64) -> StoreResult<Vec<(i64, TokenHash)>> {
        RecoveryCodeRepository::list_unused(&self.repo, user_id)
            .await
            .map_err(store_err)
    }

    async fn recovery_consume(&self, user_id: i64, row_id: i64, now: i64) -> StoreResult<bool> {
        RecoveryCodeRepository::consume(&self.repo, user_id, row_id, now)
            .await
            .map_err(store_err)
    }

    async fn email_token_put(
        &self,
        user_id: i64,
        purpose: EmailTokenPurpose,
        hash: &TokenHash,
        expires_at: i64,
    ) -> StoreResult<()> {
        EmailTokenRepository::put(&self.repo, user_id, purpose, hash, expires_at)
            .await
            .map_err(store_err)
    }

    async fn email_token_consume(
        &self,
        purpose: EmailTokenPurpose,
        hash: &TokenHash,
        now: i64,
    ) -> StoreResult<Option<i64>> {
        EmailTokenRepository::consume(&self.repo, purpose, hash, now)
            .await
            .map_err(store_err)
    }

    async fn passkey_user_handle(&self, account_id: i64, candidate: &[u8]) -> StoreResult<Vec<u8>> {
        sqlx::query_scalar(
            "UPDATE accounts SET user_handle = COALESCE(user_handle, $2) WHERE id = $1 \
             RETURNING user_handle",
        )
        .bind(account_id)
        .bind(candidate)
        .fetch_one(&self.pool)
        .await
        .map_err(store_err)
    }

    async fn passkey_insert(&self, rec: PasskeyRecord) -> StoreResult<bool> {
        unique_to_false(
            sqlx::query(
                "INSERT INTO passkey_credentials (id, account_id, credential_id, cose_key, alg, \
                 sign_count, backup_eligible, backup_state, aaguid, name, created_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, to_timestamp($11::float8))",
            )
            .bind(rec.id)
            .bind(rec.account_id)
            .bind(&rec.credential_id)
            .bind(&rec.cose_key)
            .bind(rec.alg)
            .bind(rec.sign_count)
            .bind(rec.backup_eligible)
            .bind(rec.backup_state)
            .bind(&rec.aaguid)
            .bind(&rec.name)
            .bind(rec.created_at as f64)
            .execute(&self.pool)
            .await,
        )
    }

    async fn passkey_list(&self, account_id: i64) -> StoreResult<Vec<PasskeyRecord>> {
        let rows = sqlx::query(passkey_select!(
            "FROM passkey_credentials WHERE account_id = $1 ORDER BY created_at, id"
        ))
        .bind(account_id)
        .fetch_all(&self.pool)
        .await
        .map_err(store_err)?;
        rows.iter().map(passkey_from_row).collect()
    }

    async fn passkey_find(&self, credential_id: &[u8]) -> StoreResult<Option<PasskeyRecord>> {
        let row = sqlx::query(passkey_select!(
            "FROM passkey_credentials WHERE credential_id = $1"
        ))
        .bind(credential_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(store_err)?;
        row.as_ref().map(passkey_from_row).transpose()
    }

    async fn passkey_rename(&self, account_id: i64, id: i64, name: &str) -> StoreResult<bool> {
        let r = sqlx::query(
            "UPDATE passkey_credentials SET name = $3, updated_at = now() \
             WHERE id = $1 AND account_id = $2",
        )
        .bind(id)
        .bind(account_id)
        .bind(name)
        .execute(&self.pool)
        .await
        .map_err(store_err)?;
        Ok(r.rows_affected() > 0)
    }

    async fn passkey_delete(&self, account_id: i64, id: i64) -> StoreResult<bool> {
        let r = sqlx::query("DELETE FROM passkey_credentials WHERE id = $1 AND account_id = $2")
            .bind(id)
            .bind(account_id)
            .execute(&self.pool)
            .await
            .map_err(store_err)?;
        Ok(r.rows_affected() > 0)
    }

    async fn passkey_record_use(
        &self,
        id: i64,
        expected_sign_count: i64,
        sign_count: i64,
        backup_state: bool,
        now: i64,
    ) -> StoreResult<bool> {
        let r = sqlx::query(
            "UPDATE passkey_credentials SET sign_count = $3, backup_state = $4, \
             last_used_at = to_timestamp($5::float8), updated_at = now() \
             WHERE id = $1 AND sign_count = $2",
        )
        .bind(id)
        .bind(expected_sign_count)
        .bind(sign_count)
        .bind(backup_state)
        .bind(now as f64)
        .execute(&self.pool)
        .await
        .map_err(store_err)?;
        Ok(r.rows_affected() > 0)
    }

    async fn note_login_device(
        &self,
        account: i64,
        key: &str,
        name: &str,
        now: i64,
    ) -> StoreResult<sr_auth::store::DeviceSighting> {
        use sr_auth::store::DeviceSighting;
        let mut tx = self.pool.begin().await.map_err(store_err)?;
        let had_any: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM account_known_devices WHERE account_id = $1)",
        )
        .bind(account)
        .fetch_one(&mut *tx)
        .await
        .map_err(store_err)?;
        let inserted = sqlx::query(
            "INSERT INTO account_known_devices (account_id, device_key, device_name, first_seen_at, last_seen_at)              VALUES ($1, $2, $3, to_timestamp($4), to_timestamp($4))              ON CONFLICT (account_id, device_key) DO NOTHING",
        )
        .bind(account)
        .bind(key)
        .bind(name)
        .bind(now as f64)
        .execute(&mut *tx)
        .await
        .map_err(store_err)?
        .rows_affected();
        if inserted == 0 {
            sqlx::query(
                "UPDATE account_known_devices SET last_seen_at = to_timestamp($3)                  WHERE account_id = $1 AND device_key = $2",
            )
            .bind(account)
            .bind(key)
            .bind(now as f64)
            .execute(&mut *tx)
            .await
            .map_err(store_err)?;
        }
        tx.commit().await.map_err(store_err)?;
        Ok(match (inserted, had_any) {
            (0, _) => DeviceSighting::Known,
            (_, false) => DeviceSighting::First,
            (_, true) => DeviceSighting::New,
        })
    }

    async fn login_alerts_enabled(&self, account: i64) -> StoreResult<bool> {
        let on: Option<bool> =
            sqlx::query_scalar("SELECT login_alerts FROM accounts WHERE id = $1")
                .bind(account)
                .fetch_optional(&self.pool)
                .await
                .map_err(store_err)?;
        Ok(on.unwrap_or(true))
    }

    async fn first_run_done(&self, account: i64) -> StoreResult<bool> {
        let done: Option<bool> =
            sqlx::query_scalar("SELECT first_run_done FROM accounts WHERE id = $1")
                .bind(account)
                .fetch_optional(&self.pool)
                .await
                .map_err(store_err)?;
        Ok(done.unwrap_or(true))
    }

    async fn set_first_run_done(&self, account: i64, done: bool) -> StoreResult<()> {
        sqlx::query("UPDATE accounts SET first_run_done = $2, updated_at = now() WHERE id = $1")
            .bind(account)
            .bind(done)
            .execute(&self.pool)
            .await
            .map_err(store_err)?;
        Ok(())
    }

    async fn set_login_alerts(&self, account: i64, enabled: bool) -> StoreResult<()> {
        sqlx::query("UPDATE accounts SET login_alerts = $2, updated_at = now() WHERE id = $1")
            .bind(account)
            .bind(enabled)
            .execute(&self.pool)
            .await
            .map_err(store_err)?;
        Ok(())
    }

    async fn invite_credit_balance(&self, account: i64) -> StoreResult<Option<i64>> {
        sqlx::query_scalar::<_, i64>(
            "SELECT COALESCE(SUM(delta), 0)::BIGINT FROM invite_credits_ledger WHERE account_id = $1",
        )
        .bind(account)
        .fetch_one(&self.pool)
        .await
        .map(Some)
        .map_err(store_err)
    }

    async fn member_invites(
        &self,
        account: i64,
        now: i64,
    ) -> StoreResult<sr_auth::store::MemberInvites> {
        crate::member_invites::overview(&self.pool, account, now)
            .await
            .map_err(store_err)
    }

    async fn create_member_invite(
        &self,
        account: i64,
        invite_id: i64,
        code: &InviteCode,
        note: &str,
        now: i64,
    ) -> StoreResult<Result<(), sr_auth::store::InviteBlock>> {
        crate::member_invites::create(&self.pool, account, invite_id, code.canonical(), note, now)
            .await
            .map_err(store_err)
    }

    async fn revoke_member_invite(&self, account: i64, code: &InviteCode) -> StoreResult<bool> {
        crate::member_invites::revoke(&self.pool, account, code.canonical())
            .await
            .map_err(store_err)
    }

    async fn delete_account(
        &self,
        id: i64,
        ledger_id: i64,
    ) -> StoreResult<Result<DeletedAccount, DeleteRefusal>> {
        let done = crate::account_deletion::delete_account(&self.pool, id, ledger_id)
            .await
            .map_err(store_err)?;
        Ok(match done {
            Ok(r) => Ok(DeletedAccount {
                guilds_left: r.guilds_left,
                friends: r.friends,
                other_relations: r.other_relations,
                credits_forfeited: r.credits_forfeited,
                invites_revoked: r.invites_revoked,
                avatar_key: r.avatar_key,
                banner_key: r.banner_key,
                profile_media_keys: r.profile_media_keys,
            }),
            Err(crate::account_deletion::Blocked::NotActive) => Err(DeleteRefusal::NotActive),
            Err(crate::account_deletion::Blocked::OwnsGuilds(g)) => {
                Err(DeleteRefusal::OwnsGuilds(g))
            }
            Err(crate::account_deletion::Blocked::Staff) => Err(DeleteRefusal::Staff),
            Err(crate::account_deletion::Blocked::Owner) => Err(DeleteRefusal::Owner),
        })
    }

    async fn audit(
        &self,
        actor_id: i64,
        action: &str,
        target_id: Option<i64>,
        note: &str,
        now: i64,
    ) -> StoreResult<()> {
        sqlx::query(
            "INSERT INTO platform_audit_log (id, actor_id, action, target_id, note, created_at) \
             VALUES ($1, $2, $3, $4, $5, to_timestamp($6::float8))",
        )
        .bind(self.next_id())
        .bind(actor_id)
        .bind(action)
        .bind(target_id)
        .bind(note)
        .bind(now as f64)
        .execute(&self.pool)
        .await
        .map_err(store_err)?;
        Ok(())
    }
}
