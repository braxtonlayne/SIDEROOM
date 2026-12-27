//! Account provisioning helpers shared by `sr-cli` (bootstrap, seed, recovery)
//! and tests. Registration proper (invite redemption, cap check) is a separate
//! service; these helpers deliberately skip invite rules because they are
//! operator tools.

use sqlx::PgPool;

use crate::DbResult;

/// Id of the system user "SIDE ROOM" (doc 06 section 8).
pub const SYSTEM_USER_ID: i64 = 1;

/// `accounts.flags` bit for the system user (Discord `system: true`; open question 44).
pub const FLAG_SYSTEM: i64 = 1 << 0;

/// SQL condition for a `guild_members gm` row: the member is not the system user (D-188). The
/// system user keeps a membership row where it posts but is no visible member: member lists,
/// counts, prune and mention autocomplete leave it out.
pub const NOT_SYSTEM_MEMBER: &str =
    "NOT EXISTS (SELECT 1 FROM accounts sys WHERE sys.id = gm.user_id AND (sys.flags & 1) <> 0)";

/// Record that these accounts were seen now (gateway IDENTIFY/RESUME and its 10-minute
/// refresh; D-166). One statement for the whole batch.
pub async fn touch_last_seen(pool: &PgPool, ids: &[i64]) -> DbResult<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    let r = sqlx::query("UPDATE accounts SET last_seen_at = now() WHERE id = ANY($1)")
        .bind(ids)
        .execute(pool)
        .await?;
    Ok(r.rows_affected())
}

/// Fields for a new account (and its Person).
#[derive(Debug, Clone)]
pub struct NewAccount<'a> {
    pub id: i64,
    pub person_id: i64,
    pub username: &'a str,
    pub display_name: Option<&'a str>,
    pub email: &'a str,
    /// Argon2id PHC string (or an unusable marker for system accounts).
    pub password_hash: &'a str,
    /// One of the `account_state` enum labels.
    pub state: &'a str,
    pub email_verified: bool,
    /// `initial_grant` invite credits to record in the ledger (0 for none).
    pub initial_credits: i32,
    /// Bit set of `FLAG_*` values stored in `accounts.flags`.
    pub flags: i64,
}

/// Create the Person, account and initial credit grant in one transaction.
/// `ledger_id` is used for the credit row when `initial_credits > 0`.
/// Returns `false` (and writes nothing) if the username or email is taken.
pub async fn create_account(pool: &PgPool, a: &NewAccount<'_>, ledger_id: i64) -> DbResult<bool> {
    let mut tx = pool.begin().await?;
    let taken: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM accounts WHERE username = $1 OR email = $2 OR id = $3)",
    )
    .bind(a.username)
    .bind(a.email)
    .bind(a.id)
    .fetch_one(&mut *tx)
    .await?;
    if taken {
        return Ok(false);
    }
    sqlx::query("INSERT INTO persons (id) VALUES ($1) ON CONFLICT (id) DO NOTHING")
        .bind(a.person_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO accounts (id, person_id, username, display_name, email, email_verified_at, \
         password_hash, state, flags) \
         VALUES ($1, $2, $3, $4, $5, CASE WHEN $6 THEN now() END, $7, $8::account_state, $9)",
    )
    .bind(a.id)
    .bind(a.person_id)
    .bind(a.username)
    .bind(a.display_name)
    .bind(a.email)
    .bind(a.email_verified)
    .bind(a.password_hash)
    .bind(a.state)
    .bind(a.flags)
    .execute(&mut *tx)
    .await?;
    if a.initial_credits > 0 {
        sqlx::query(
            "INSERT INTO invite_credits_ledger (id, account_id, delta, reason) \
             VALUES ($1, $2, $3, 'initial_grant')",
        )
        .bind(ledger_id)
        .bind(a.id)
        .bind(a.initial_credits)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(true)
}

/// Mark an invite as an operator emergency invite: redeeming it neither requires nor
/// spends the issuer's credit (open question 46).
pub async fn mark_invite_emergency(pool: &PgPool, code: &str) -> DbResult<bool> {
    let done = sqlx::query("UPDATE platform_invites SET emergency = true WHERE code = $1")
        .bind(code)
        .execute(pool)
        .await?;
    Ok(done.rows_affected() == 1)
}

/// Find an account id by username or email (case-insensitive).
pub async fn find_account_id(pool: &PgPool, username_or_email: &str) -> DbResult<Option<i64>> {
    Ok(
        sqlx::query_scalar("SELECT id FROM accounts WHERE username = $1 OR email = $1 LIMIT 1")
            .bind(username_or_email)
            .fetch_optional(pool)
            .await?,
    )
}

/// Whether any account other than the system user exists (bootstrap guard).
pub async fn has_real_accounts(pool: &PgPool) -> DbResult<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM accounts WHERE id <> $1)")
            .bind(SYSTEM_USER_ID)
            .fetch_one(pool)
            .await?,
    )
}

/// A real (not system) account as the bootstrap needs to see it (SEC-AUD-255).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RealAccount {
    pub id: i64,
    pub username: String,
    pub email: String,
    pub password_hash: String,
    pub state: String,
}

/// At most `limit` accounts other than the system user, oldest first.
pub async fn real_accounts(pool: &PgPool, limit: i64) -> DbResult<Vec<RealAccount>> {
    let rows: Vec<(i64, String, String, String, String)> = sqlx::query_as(
        "SELECT id, username, email, password_hash, state::text FROM accounts WHERE id <> $1 \
         ORDER BY created_at, id LIMIT $2",
    )
    .bind(SYSTEM_USER_ID)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, username, email, password_hash, state)| RealAccount {
            id,
            username,
            email,
            password_hash,
            state,
        })
        .collect())
}

/// Key of the advisory lock that one `sr-cli bootstrap` holds for as long as it runs.
const BOOTSTRAP_LOCK_KEY: i64 = 0x5352_424F_4F54;

/// The advisory lock of a running bootstrap (SEC-AUD-255). It is held by an open transaction, so it is released
/// when this value is dropped, however the command ends (an error, a panic, a killed process: the connection goes).
pub struct BootstrapLock {
    _tx: sqlx::Transaction<'static, sqlx::Postgres>,
}

/// Take the bootstrap lock, or `None` when another bootstrap holds it. Does not wait.
pub async fn try_bootstrap_lock(pool: &PgPool) -> DbResult<Option<BootstrapLock>> {
    let mut tx = pool.begin().await?;
    let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
        .bind(BOOTSTRAP_LOCK_KEY)
        .fetch_one(&mut *tx)
        .await?;
    Ok(got.then_some(BootstrapLock { _tx: tx }))
}

/// What [`reset_2fa`] removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reset2fa {
    pub totp: u64,
    pub recovery_codes: u64,
    pub passkeys: u64,
    pub trusted_devices: u64,
    pub sessions_revoked: u64,
}

/// Remove all second factors for the account and revoke its sessions, in one
/// transaction. The password is untouched; the user logs in with it and
/// re-enrols (doc 07: MANAGE_ACCOUNTS "reset 2FA").
pub async fn reset_2fa(pool: &PgPool, account_id: i64) -> DbResult<Reset2fa> {
    let mut tx = pool.begin().await?;
    let out = reset_2fa_in(&mut tx, account_id).await?;
    tx.commit().await?;
    Ok(out)
}

/// The same inside the caller's transaction (admin actions record their audit row in it).
pub async fn reset_2fa_in(tx: &mut sqlx::PgConnection, account_id: i64) -> DbResult<Reset2fa> {
    // A pending address change does not survive a security reset. The row lock makes a change
    // request in flight finish first, so its row is seen.
    sqlx::query("SELECT id FROM accounts WHERE id = $1 FOR UPDATE")
        .bind(account_id)
        .fetch_optional(&mut *tx)
        .await?;
    sqlx::query(
        "DELETE FROM email_tokens WHERE account_id = $1 \
         AND purpose = 'change_email'::email_token_purpose AND used_at IS NULL",
    )
    .bind(account_id)
    .execute(&mut *tx)
    .await?;
    let totp = sqlx::query("DELETE FROM mfa_totp WHERE account_id = $1")
        .bind(account_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    let recovery_codes = sqlx::query("DELETE FROM recovery_codes WHERE account_id = $1")
        .bind(account_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    let passkeys = sqlx::query("DELETE FROM passkey_credentials WHERE account_id = $1")
        .bind(account_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    let trusted_devices = sqlx::query(
        "UPDATE trusted_devices SET revoked_at = now(), updated_at = now() \
         WHERE account_id = $1 AND revoked_at IS NULL",
    )
    .bind(account_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let sessions_revoked = sqlx::query(
        "UPDATE sessions SET revoked_at = now(), updated_at = now() \
         WHERE account_id = $1 AND revoked_at IS NULL",
    )
    .bind(account_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    Ok(Reset2fa {
        totp,
        recovery_codes,
        passkeys,
        trusted_devices,
        sessions_revoked,
    })
}

/// The oldest account other than the system user (the Owner after bootstrap).
pub async fn oldest_real_account(pool: &PgPool) -> DbResult<Option<i64>> {
    Ok(
        sqlx::query_scalar("SELECT id FROM accounts WHERE id <> $1 ORDER BY id LIMIT 1")
            .bind(SYSTEM_USER_ID)
            .fetch_optional(pool)
            .await?,
    )
}
