//! DB-backed tests for the auth repositories, accounts helpers and the
//! partition manager. Run with a scratch Postgres:
//! `SR_TEST_DATABASE_URL=postgres://... cargo test -p sr-db -- --ignored`

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use sr_auth::{
    email_token::{EmailToken, EmailTokenPurpose},
    invite::InviteCode,
    repo::{
        EmailTokenRepository, InviteRecord, InviteRepository, InviteStatus, RecoveryCodeRepository,
        SessionRecord, SessionRepository, TotpRepository,
    },
    session::SessionToken,
};
use sr_db::{
    DbConfig, PgPool,
    accounts::{self, NewAccount},
    auth_repo::{AuthRepoError, PgAuthRepo},
    partitions,
};

fn uid() -> i64 {
    static N: AtomicI64 = AtomicI64::new(0);
    let base = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0);
    base * 1000 + N.fetch_add(1, Ordering::Relaxed) % 1000
}

async fn pool() -> PgPool {
    let url = std::env::var("SR_TEST_DATABASE_URL").expect("SR_TEST_DATABASE_URL must be set");
    let pool = sr_db::connect(&DbConfig::new(url)).await.expect("connect");
    sr_db::migrate(&pool).await.expect("migrate");
    pool
}

fn repo(pool: &PgPool) -> PgAuthRepo {
    PgAuthRepo::new(pool.clone(), Arc::new(uid), [7u8; 32])
}

async fn account(pool: &PgPool) -> i64 {
    let id = uid();
    let name = format!("t{id}");
    let email = format!("{name}@example.test");
    let ok = accounts::create_account(
        pool,
        &NewAccount {
            flags: 0,
            id,
            person_id: uid(),
            // usernames are limited to 32 chars
            username: &name[..name.len().min(32)],
            display_name: None,
            email: &email,
            password_hash: "x",
            state: "active",
            email_verified: true,
            initial_credits: 5,
        },
        uid(),
    )
    .await
    .unwrap();
    assert!(ok);
    id
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn sessions_roundtrip_and_revoke() {
    let pool = pool().await;
    let r = repo(&pool);
    let user = account(&pool).await;
    let t = now();
    let tok = SessionToken::generate().unwrap();
    let rec = SessionRecord {
        id: uid(),
        user_id: user,
        token_hash: tok.hash(),
        created_at: t,
        last_seen_at: t,
        expires_at: t + 3600,
        device_name: Some("Firefox on Linux".into()),
    };
    SessionRepository::create(&r, rec.clone()).await.unwrap();
    // F-02: a login counts as the account being seen.
    let seen: bool =
        sqlx::query_scalar("SELECT last_seen_at IS NOT NULL FROM accounts WHERE id = $1")
            .bind(user)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(seen, "creating a session sets accounts.last_seen_at");
    let found = r.find_by_hash(&tok.hash()).await.unwrap().unwrap();
    assert_eq!(found, rec);

    r.touch(rec.id, t + 10, t + 7200).await.unwrap();
    let live = r.list_for_user(user, t + 20).await.unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].expires_at, t + 7200);
    assert!(r.list_for_user(user, t + 8000).await.unwrap().is_empty());

    // Other users cannot revoke it.
    assert!(
        !SessionRepository::revoke(&r, user + 1, rec.id)
            .await
            .unwrap()
    );
    assert!(SessionRepository::revoke(&r, user, rec.id).await.unwrap());
    assert!(!SessionRepository::revoke(&r, user, rec.id).await.unwrap());
    assert!(r.find_by_hash(&tok.hash()).await.unwrap().is_none());

    let a = SessionToken::generate().unwrap();
    let b = SessionToken::generate().unwrap();
    for (tk, id) in [(&a, uid()), (&b, uid())] {
        SessionRepository::create(
            &r,
            SessionRecord {
                id,
                user_id: user,
                token_hash: tk.hash(),
                created_at: t,
                last_seen_at: t,
                expires_at: t + 100,
                device_name: None,
            },
        )
        .await
        .unwrap();
    }
    let keep = r.find_by_hash(&a.hash()).await.unwrap().unwrap().id;
    assert_eq!(r.revoke_all_except(user, Some(keep)).await.unwrap(), 1);
    assert!(r.find_by_hash(&a.hash()).await.unwrap().is_some());
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn totp_encrypted_and_replay_protected() {
    let pool = pool().await;
    let r = repo(&pool);
    let user = account(&pool).await;
    r.put_pending(user, b"12345678901234567890").await.unwrap();

    // Ciphertext at rest is not the plaintext.
    let raw: Vec<u8> = sqlx_secret(&pool, user).await;
    assert!(!raw.windows(20).any(|w| w == b"12345678901234567890"));

    let got = TotpRepository::get(&r, user).await.unwrap().unwrap();
    assert_eq!(got.secret, b"12345678901234567890");
    assert!(!got.confirmed);
    assert!(!r.consume_step(user, 5).await.unwrap(), "unconfirmed");

    r.confirm(user, 100).await.unwrap();
    assert!(matches!(
        r.confirm(user, 101).await,
        Err(AuthRepoError::NotFound)
    ));
    assert!(matches!(
        r.put_pending(user, b"other").await,
        Err(AuthRepoError::AlreadyConfirmed)
    ));
    assert!(!r.consume_step(user, 100).await.unwrap(), "replay");
    assert!(r.consume_step(user, 101).await.unwrap());
    assert_eq!(
        TotpRepository::get(&r, user)
            .await
            .unwrap()
            .unwrap()
            .last_used_step,
        Some(101)
    );
    TotpRepository::delete(&r, user).await.unwrap();
    assert!(TotpRepository::get(&r, user).await.unwrap().is_none());
}

async fn sqlx_secret(pool: &PgPool, user: i64) -> Vec<u8> {
    use sqlx::Row;
    sqlx::query("SELECT secret_enc FROM mfa_totp WHERE account_id = $1")
        .bind(user)
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0)
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn recovery_codes_single_use() {
    let pool = pool().await;
    let r = repo(&pool);
    let user = account(&pool).await;
    r.replace_all(user, &batch(2)).await.unwrap();
    let unused = r.list_unused(user).await.unwrap();
    assert_eq!(unused.len(), 2);
    assert!(
        RecoveryCodeRepository::consume(&r, user, unused[0].0, now())
            .await
            .unwrap()
    );
    assert!(
        !RecoveryCodeRepository::consume(&r, user, unused[0].0, now())
            .await
            .unwrap()
    );
    assert_eq!(r.list_unused(user).await.unwrap().len(), 1);
    r.replace_all(user, &batch(1)).await.unwrap();
    assert_eq!(r.list_unused(user).await.unwrap().len(), 1);
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn invites_lifecycle() {
    let pool = pool().await;
    let r = repo(&pool);
    let user = account(&pool).await;
    let code = InviteCode::generate().unwrap();
    let rec = InviteRecord {
        code: code.canonical().to_owned(),
        issuer_id: user,
        note: Some("for Sam".into()),
        status: InviteStatus::Open,
        created_at: now(),
    };
    InviteRepository::create(&r, rec.clone()).await.unwrap();
    assert!(matches!(
        InviteRepository::create(&r, rec.clone()).await,
        Err(AuthRepoError::Duplicate)
    ));
    assert_eq!(r.find(&code).await.unwrap().unwrap(), rec);
    assert_eq!(r.count_open(user).await.unwrap(), 1);
    assert!(!InviteRepository::revoke(&r, user + 1, &code).await.unwrap());
    assert!(InviteRepository::revoke(&r, user, &code).await.unwrap());
    assert!(!InviteRepository::revoke(&r, user, &code).await.unwrap());
    assert_eq!(
        r.find(&code).await.unwrap().unwrap().status,
        InviteStatus::Revoked
    );
    assert_eq!(r.count_open(user).await.unwrap(), 0);
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn email_tokens_single_use_and_superseded() {
    let pool = pool().await;
    let r = repo(&pool);
    let user = account(&pool).await;
    let p = EmailTokenPurpose::ResetPassword;
    let t = now();
    let first = EmailToken::generate(p).unwrap();
    let second = EmailToken::generate(p).unwrap();
    r.put(user, p, &first.hash(), t + 100).await.unwrap();
    r.put(user, p, &second.hash(), t + 100).await.unwrap();
    assert_eq!(
        EmailTokenRepository::consume(&r, p, &first.hash(), t)
            .await
            .unwrap(),
        None
    );
    // Wrong purpose does not match.
    assert_eq!(
        EmailTokenRepository::consume(&r, EmailTokenPurpose::VerifyEmail, &second.hash(), t)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        EmailTokenRepository::consume(&r, p, &second.hash(), t)
            .await
            .unwrap(),
        Some(user)
    );
    assert_eq!(
        EmailTokenRepository::consume(&r, p, &second.hash(), t)
            .await
            .unwrap(),
        None
    );
    // Expired.
    let third = EmailToken::generate(p).unwrap();
    r.put(user, p, &third.hash(), t + 10).await.unwrap();
    assert_eq!(
        EmailTokenRepository::consume(&r, p, &third.hash(), t + 11)
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn reset_2fa_clears_factors_and_sessions() {
    let pool = pool().await;
    let r = repo(&pool);
    let user = account(&pool).await;
    r.put_pending(user, b"secret").await.unwrap();
    r.replace_all(user, &batch(1)).await.unwrap();
    let tok = SessionToken::generate().unwrap();
    let t = now();
    SessionRepository::create(
        &r,
        SessionRecord {
            id: uid(),
            user_id: user,
            token_hash: tok.hash(),
            created_at: t,
            last_seen_at: t,
            expires_at: t + 100,
            device_name: None,
        },
    )
    .await
    .unwrap();
    let res = accounts::reset_2fa(&pool, user).await.unwrap();
    assert_eq!(
        (res.totp, res.recovery_codes, res.sessions_revoked),
        (1, 1, 1)
    );
    assert!(TotpRepository::get(&r, user).await.unwrap().is_none());
    assert!(r.find_by_hash(&tok.hash()).await.unwrap().is_none());
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn partition_manager_is_idempotent_and_routes_rows() {
    let pool = pool().await;
    let table = format!("pt_{}", uid());
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE TABLE {table} (id BIGINT NOT NULL, body TEXT) PARTITION BY RANGE (id)"
    )))
    .execute(&pool)
    .await
    .unwrap();
    let now_ms = sr_core::snowflake::SIDEROOM_EPOCH_MS + 40 * 86_400_000; // Feb 2026
    let names = partitions::ensure_ahead(&pool, &table, now_ms, 2)
        .await
        .unwrap();
    assert_eq!(names.len(), 3);
    assert_eq!(
        partitions::ensure_ahead(&pool, &table, now_ms, 2)
            .await
            .unwrap(),
        names
    );
    // An id minted in Feb lands in the Feb partition.
    let id = (40_i64 * 86_400_000) << 22;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO {table} (id) VALUES ($1)"
    )))
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    let in_feb: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM {}",
        names[0]
    )))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(in_feb, 1);
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP TABLE {table}")))
        .execute(&pool)
        .await
        .unwrap();
}

/// `n` recovery-code digests (any distinct values will do for these tests).
fn batch(n: usize) -> Vec<sr_auth::session::TokenHash> {
    sr_auth::recovery::generate_batch()
        .expect("recovery batch")
        .hashes
        .into_iter()
        .take(n)
        .collect()
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn account_identity_edits_enforce_uniqueness_and_email_change_tokens() {
    use sr_auth::store::AuthStore;
    let pool = pool().await;
    let store = sr_db::auth_store::PgAuthStore::new(pool.clone(), repo(&pool), Arc::new(uid));
    let (a, b) = (account(&pool).await, account(&pool).await);
    let a_rec = store.find_by_id(a).await.unwrap().unwrap();
    let b_rec = store.find_by_id(b).await.unwrap().unwrap();

    // Display name: set, clear.
    store.set_display_name(a, Some("Ada L.")).await.unwrap();
    assert_eq!(
        store
            .find_by_id(a)
            .await
            .unwrap()
            .unwrap()
            .display_name
            .as_deref(),
        Some("Ada L.")
    );
    store.set_display_name(a, None).await.unwrap();
    assert_eq!(
        store.find_by_id(a).await.unwrap().unwrap().display_name,
        None
    );

    // Username: unique, case-insensitive (citext).
    assert!(!store.set_username(a, &b_rec.username).await.unwrap());
    assert!(
        !store
            .set_username(a, &b_rec.username.to_uppercase())
            .await
            .unwrap()
    );
    let fresh = format!("n{}", uid());
    let fresh = &fresh[..fresh.len().min(32)];
    assert!(store.set_username(a, fresh).await.unwrap());
    assert_eq!(store.find_by_id(a).await.unwrap().unwrap().username, fresh);
    assert!(store.username_exists(fresh).await.unwrap());

    // Email change: the request keeps the new address; single use; supersedes.
    let t = now();
    let session = uid();
    let cookie = SessionToken::generate().unwrap();
    sqlx::query(
        "INSERT INTO sessions (id, account_id, token_hash, expires_at) \
         VALUES ($1, $2, $3, now() + interval '1 hour')",
    )
    .bind(session)
    .bind(a)
    .bind(cookie.hash().as_bytes().as_slice())
    .execute(&pool)
    .await
    .unwrap();
    let current = store.find_by_id(a).await.unwrap().unwrap();
    let request = |new_email: &'static str, token: &EmailToken, expires_at: i64| {
        sr_auth::store::EmailChangeRequest {
            user_id: a,
            session_id: session,
            old_email: &current.email,
            old_verified: current.email_verified,
            new_email,
            hash: token.hash(),
            expires_at,
            undo_hash: EmailToken::generate(EmailTokenPurpose::RevertEmailChange)
                .unwrap()
                .hash(),
            undo_expires_at: expires_at,
        }
    };
    let undo = || sr_auth::store::UndoLinks {
        restore: EmailToken::generate(EmailTokenPurpose::RevertEmailChange)
            .unwrap()
            .hash(),
        cancel: EmailToken::generate(EmailTokenPurpose::CancelEmailChange)
            .unwrap()
            .hash(),
        expires_at: t + 100,
    };
    let first = EmailToken::generate(EmailTokenPurpose::ChangeEmail).unwrap();
    let second = EmailToken::generate(EmailTokenPurpose::ChangeEmail).unwrap();
    let new_email: &'static str = format!("new{}@example.test", uid()).leak();
    for (address, token) in [("stale@example.test", &first), (new_email, &second)] {
        assert!(
            store
                .email_change_request(&request(address, token, t + 100))
                .await
                .unwrap()
        );
    }
    let gone = store.email_change_apply(&first.hash(), t, &undo()).await;
    assert!(gone.unwrap().is_none());
    // A verify-email token is not a change token.
    let verify = EmailToken::generate(EmailTokenPurpose::VerifyEmail).unwrap();
    store
        .email_token_put(a, EmailTokenPurpose::VerifyEmail, &verify.hash(), t + 100)
        .await
        .unwrap();
    let wrong = store.email_change_apply(&verify.hash(), t, &undo()).await;
    assert!(wrong.unwrap().is_none());
    // Expired.
    let third = EmailToken::generate(EmailTokenPurpose::ChangeEmail).unwrap();
    assert!(
        store
            .email_change_request(&request("late@example.test", &third, t + 10))
            .await
            .unwrap()
    );
    let late = store
        .email_change_apply(&third.hash(), t + 11, &undo())
        .await;
    assert!(late.unwrap().is_none());

    // Applying it: taken addresses are refused, free ones become verified, once.
    let fourth = EmailToken::generate(EmailTokenPurpose::ChangeEmail).unwrap();
    assert!(
        store
            .email_change_request(&request(new_email, &fourth, t + 100))
            .await
            .unwrap()
    );
    let applied = store.email_change_apply(&fourth.hash(), t, &undo()).await;
    assert!(!applied.unwrap().unwrap().taken);
    let again = store.email_change_apply(&fourth.hash(), t, &undo()).await;
    assert!(again.unwrap().is_none());
    assert!(!store.set_email(a, &b_rec.email).await.unwrap());
    let after = store.find_by_id(a).await.unwrap().unwrap();
    assert_eq!(after.email, new_email);
    assert!(after.email_verified);
    assert_ne!(after.email, a_rec.email);
}

fn passkey(account_id: i64, cred: &[u8], name: &str) -> sr_auth::store::PasskeyRecord {
    sr_auth::store::PasskeyRecord {
        id: uid(),
        account_id,
        credential_id: cred.to_vec(),
        cose_key: vec![0xA5, 1, 2],
        alg: -7,
        sign_count: 0,
        backup_eligible: true,
        backup_state: false,
        aaguid: vec![0; 16],
        name: name.to_owned(),
        created_at: now(),
        last_used_at: None,
    }
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn passkey_store_roundtrip_ownership_and_counter_cas() {
    use sr_auth::store::AuthStore;
    let pool = pool().await;
    let store = sr_db::auth_store::PgAuthStore::new(pool.clone(), repo(&pool), Arc::new(uid));
    let (a, b) = (account(&pool).await, account(&pool).await);

    // The user handle is stable: the first candidate wins.
    let handle = |n: u8| {
        let mut h = [n; 32];
        h[..8].copy_from_slice(&uid().to_be_bytes());
        h
    };
    let (c1, c2, c3) = (handle(1), handle(2), handle(3));
    let h1 = store.passkey_user_handle(a, &c1).await.unwrap();
    let h2 = store.passkey_user_handle(a, &c2).await.unwrap();
    assert_eq!((h1.clone(), h2), (c1.to_vec(), c1.to_vec()));
    assert_ne!(store.passkey_user_handle(b, &c3).await.unwrap(), h1);

    let tag = uid().to_be_bytes();
    let rec = passkey(a, &tag, "Laptop");
    assert!(store.passkey_insert(rec.clone()).await.unwrap());
    // Same credential id: refused, whoever asks.
    assert!(
        !store
            .passkey_insert(passkey(b, &tag, "Clone"))
            .await
            .unwrap()
    );
    let found = store
        .passkey_find(&rec.credential_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.id, rec.id);
    assert_eq!(found.name, "Laptop");
    assert!(found.backup_eligible && !found.backup_state);
    assert_eq!(found.aaguid, vec![0u8; 16]);
    assert_eq!(store.passkey_list(a).await.unwrap().len(), 1);
    assert!(store.passkey_list(b).await.unwrap().is_empty());

    // Ownership on rename and delete.
    assert!(!store.passkey_rename(b, rec.id, "mine").await.unwrap());
    assert!(store.passkey_rename(a, rec.id, "Phone").await.unwrap());
    assert!(!store.passkey_delete(b, rec.id).await.unwrap());
    assert_eq!(store.passkey_list(a).await.unwrap()[0].name, "Phone");

    // Counter compare-and-set: the second writer with the old value loses.
    let t = now();
    assert!(
        store
            .passkey_record_use(rec.id, 0, 5, true, t)
            .await
            .unwrap()
    );
    assert!(
        !store
            .passkey_record_use(rec.id, 0, 6, true, t)
            .await
            .unwrap()
    );
    let after = store
        .passkey_find(&rec.credential_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((after.sign_count, after.backup_state), (5, true));
    assert_eq!(after.last_used_at, Some(t));

    // Name constraint (1 to 64 characters) holds in the schema too.
    assert!(
        store
            .passkey_insert(passkey(a, &uid().to_be_bytes(), ""))
            .await
            .is_err()
    );

    assert!(store.passkey_delete(a, rec.id).await.unwrap());
    assert!(
        store
            .passkey_find(&rec.credential_id)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn reset_2fa_removes_passkeys() {
    use sr_auth::store::AuthStore;
    let pool = pool().await;
    let store = sr_db::auth_store::PgAuthStore::new(pool.clone(), repo(&pool), Arc::new(uid));
    let user = account(&pool).await;
    let tag = uid().to_be_bytes();
    assert!(
        store
            .passkey_insert(passkey(user, &tag, "k"))
            .await
            .unwrap()
    );
    accounts::reset_2fa(&pool, user).await.unwrap();
    assert!(store.passkey_list(user).await.unwrap().is_empty());
}

/// ENT-AUTH-015: the first device is `First`, a repeat is `Known`, another label is `New` once, and the
/// per-account switch defaults to on.
#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn login_devices_are_remembered_per_account() {
    use sr_auth::store::{AuthStore, DeviceSighting};
    let pool = pool().await;
    let store = sr_db::auth_store::PgAuthStore::new(pool.clone(), repo(&pool), Arc::new(uid));
    let (a, b) = (account(&pool).await, account(&pool).await);

    let seen = |acct, key: &'static str, now| {
        let store = &store;
        async move { store.note_login_device(acct, key, key, now).await.unwrap() }
    };
    assert_eq!(
        seen(a, "firefox on windows", 100).await,
        DeviceSighting::First
    );
    assert_eq!(
        seen(a, "firefox on windows", 200).await,
        DeviceSighting::Known
    );
    assert_eq!(seen(a, "chrome on macos", 300).await, DeviceSighting::New);
    assert_eq!(seen(a, "chrome on macos", 400).await, DeviceSighting::Known);
    // Another account has its own history.
    assert_eq!(seen(b, "chrome on macos", 500).await, DeviceSighting::First);

    assert!(store.login_alerts_enabled(a).await.unwrap());
    store.set_login_alerts(a, false).await.unwrap();
    assert!(!store.login_alerts_enabled(a).await.unwrap());
    assert!(store.login_alerts_enabled(b).await.unwrap());
    store.set_login_alerts(a, true).await.unwrap();
    assert!(store.login_alerts_enabled(a).await.unwrap());
}

/// RDY-ONB-001: a new account starts with the first run open; closing and re-opening are stored per account.
#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn the_first_run_flag_starts_open_and_is_stored_per_account() {
    use sr_auth::store::AuthStore;
    let pool = pool().await;
    let store = sr_db::auth_store::PgAuthStore::new(pool.clone(), repo(&pool), Arc::new(uid));
    let (a, b) = (account(&pool).await, account(&pool).await);
    assert!(!store.first_run_done(a).await.unwrap());
    store.set_first_run_done(a, true).await.unwrap();
    assert!(store.first_run_done(a).await.unwrap());
    assert!(!store.first_run_done(b).await.unwrap());
    store.set_first_run_done(a, false).await.unwrap();
    assert!(!store.first_run_done(a).await.unwrap());
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn the_declared_minimum_age_is_recorded_once_and_bounded() {
    use sr_auth::store::AuthStore;
    let pool = pool().await;
    let store = sr_db::auth_store::PgAuthStore::new(pool.clone(), repo(&pool), Arc::new(uid));
    let a = account(&pool).await;
    let declared = |pool: PgPool| async move {
        sqlx::query_scalar::<_, Option<i16>>("SELECT age_declared FROM accounts WHERE id = $1")
            .bind(a)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    assert_eq!(declared(pool.clone()).await, None);
    store.set_declared_min_age(a, 16).await.unwrap();
    assert_eq!(declared(pool.clone()).await, Some(16));
    // The column refuses anything outside 13..=18.
    assert!(store.set_declared_min_age(a, 12).await.is_err());
}

/// SEC-AUD-098 (D-608): linking and unlinking Discord write their audit row in the same transaction, and a failing
/// audit insert leaves the sign-in method unchanged.
#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn discord_link_and_unlink_are_audited_in_the_same_transaction() {
    use sr_auth::store::{AuthStore, DiscordLink};
    let pool = pool().await;
    let store = sr_db::auth_store::PgAuthStore::new(pool.clone(), repo(&pool), Arc::new(uid));
    let user = account(&pool).await;
    let count = |action: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM platform_audit_log WHERE actor_id = $1 AND action = $2",
            )
            .bind(user)
            .bind(action)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let did = format!("d-{}", uid());
    assert_eq!(
        store
            .link_discord(user, uid(), &did, 1_700_000_000)
            .await
            .unwrap(),
        DiscordLink::Linked
    );
    assert_eq!(count("auth.discord_link").await, 1);
    // No change, no audit row.
    assert_eq!(
        store
            .link_discord(user, uid(), "d-other", 1_700_000_001)
            .await
            .unwrap(),
        DiscordLink::AlreadyLinked
    );
    assert_eq!(count("auth.discord_link").await, 1);
    assert!(store.unlink_discord(user, 1_700_000_002).await.unwrap());
    assert_eq!(count("auth.discord_unlink").await, 1);
    assert!(!store.unlink_discord(user, 1_700_000_003).await.unwrap());
    assert_eq!(count("auth.discord_unlink").await, 1);

    // A failing audit insert rolls the change back (the trigger only refuses rows of the accounts listed in
    // `p59_refuse_audit_for`, so other tests are unaffected).
    sqlx::query("CREATE TABLE IF NOT EXISTS p59_refuse_audit_for (actor BIGINT PRIMARY KEY)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "CREATE OR REPLACE FUNCTION p59_refuse_audit() RETURNS trigger AS $$ BEGIN \
         IF EXISTS (SELECT 1 FROM p59_refuse_audit_for WHERE actor = NEW.actor_id) THEN \
           RAISE EXCEPTION 'forced'; END IF; RETURN NEW; END $$ LANGUAGE plpgsql",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("DROP TRIGGER IF EXISTS p59_refuse_audit ON platform_audit_log")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER p59_refuse_audit BEFORE INSERT ON platform_audit_log \
         FOR EACH ROW EXECUTE FUNCTION p59_refuse_audit()",
    )
    .execute(&pool)
    .await
    .unwrap();
    let refuse = |on: bool| {
        let pool = pool.clone();
        async move {
            let q = if on {
                "INSERT INTO p59_refuse_audit_for (actor) VALUES ($1) ON CONFLICT DO NOTHING"
            } else {
                "DELETE FROM p59_refuse_audit_for WHERE actor = $1"
            };
            sqlx::query(q).bind(user).execute(&pool).await.unwrap();
        }
    };
    refuse(true).await;
    let linked = store.link_discord(user, uid(), &did, 1_700_000_004).await;
    assert!(linked.is_err(), "{linked:?}");
    assert!(!store.discord_linked(user).await.unwrap(), "still unlinked");
    refuse(false).await;
    assert_eq!(
        store
            .link_discord(user, uid(), &did, 1_700_000_005)
            .await
            .unwrap(),
        DiscordLink::Linked
    );
    refuse(true).await;
    let unlinked = store.unlink_discord(user, 1_700_000_006).await;
    refuse(false).await;
    sqlx::query("DROP TRIGGER p59_refuse_audit ON platform_audit_log")
        .execute(&pool)
        .await
        .unwrap();
    assert!(unlinked.is_err(), "{unlinked:?}");
    assert!(store.discord_linked(user).await.unwrap(), "still linked");
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn sign_ins_are_written_to_the_login_history() {
    use sr_auth::store::AuthStore;
    let pool = pool().await;
    let store = sr_db::auth_store::PgAuthStore::new(pool.clone(), repo(&pool), Arc::new(uid));
    let a = account(&pool).await;
    let ip = "2001:db8::7".parse().unwrap();
    store.record_login(a, Some(ip), true, now()).await.unwrap();
    store.record_login(a, None, false, now()).await.unwrap();
    let rows: Vec<(Option<String>, bool)> = sqlx::query_as(
        "SELECT host(ip), success FROM login_events WHERE account_id = $1 ORDER BY id",
    )
    .bind(a)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![(Some("2001:db8::7".to_owned()), true), (None, false)]
    );
}

/// A change asked from a live session and confirmed; returns the revert link's token.
async fn move_address(
    store: &sr_db::auth_store::PgAuthStore,
    pool: &PgPool,
    account: i64,
    new_email: &str,
) -> EmailToken {
    use sr_auth::store::{AuthStore, EmailChangeRequest, UndoLinks};
    let t = now();
    let session = uid();
    let cookie = SessionToken::generate().unwrap();
    sqlx::query(
        "INSERT INTO sessions (id, account_id, token_hash, expires_at) \
         VALUES ($1, $2, $3, now() + interval '1 hour')",
    )
    .bind(session)
    .bind(account)
    .bind(cookie.hash().as_bytes().as_slice())
    .execute(pool)
    .await
    .unwrap();
    let change = EmailToken::generate(EmailTokenPurpose::ChangeEmail).unwrap();
    let asked = EmailToken::generate(EmailTokenPurpose::RevertEmailChange).unwrap();
    let done = EmailToken::generate(EmailTokenPurpose::RevertEmailChange).unwrap();
    let old = store.find_by_id(account).await.unwrap().unwrap().email;
    let request = EmailChangeRequest {
        user_id: account,
        session_id: session,
        old_email: &old,
        old_verified: true,
        new_email,
        hash: change.hash(),
        expires_at: t + 100,
        undo_hash: asked.hash(),
        undo_expires_at: t + 100,
    };
    assert!(store.email_change_request(&request).await.unwrap());
    let undo = UndoLinks {
        restore: done.hash(),
        cancel: EmailToken::generate(EmailTokenPurpose::CancelEmailChange)
            .unwrap()
            .hash(),
        expires_at: t + 100,
    };
    let applied = store.email_change_apply(&change.hash(), t, &undo).await;
    assert!(!applied.unwrap().unwrap().taken);
    done
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn a_revert_link_restores_once_and_removes_newer_sign_in_methods() {
    use sr_auth::store::{AuthStore, EmailRevertOutcome, held_address};
    let pool = pool().await;
    let store = sr_db::auth_store::PgAuthStore::new(pool.clone(), repo(&pool), Arc::new(uid));
    let a = account(&pool).await;
    let old = store.find_by_id(a).await.unwrap().unwrap().email;
    let t = now();
    let taken_over = format!("bad{}@example.test", uid());
    let first = move_address(&store, &pool, a, &taken_over).await;
    // Enrolled after the change was asked for.
    store.totp_put_pending(a, &[7; 20]).await.unwrap();
    store.totp_confirm(a, 1).await.unwrap();
    store
        .link_discord(a, uid(), &format!("d{a}"), t)
        .await
        .unwrap();
    let newer = move_address(&store, &pool, a, &format!("bad{}@example.test", uid())).await;

    let used = store.email_revert(&first.hash(), t).await.unwrap().unwrap();
    assert!(matches!(
        used.outcome,
        EmailRevertOutcome::Restored { ref restored, .. } if *restored == old
    ));
    let rec = store.find_by_id(a).await.unwrap().unwrap();
    assert_eq!(rec.email, old);
    assert!(rec.email_verified);
    assert_eq!(rec.password_hash, "!");
    assert!(store.totp_get(a).await.unwrap().is_none());
    assert!(!store.discord_linked(a).await.unwrap());
    assert!(
        store
            .email_revert(&first.hash(), t)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .email_revert(&newer.hash(), t)
            .await
            .unwrap()
            .is_none()
    );

    // The old address now belongs to someone else: the account is left unreachable.
    let again = move_address(&store, &pool, a, &format!("bad{}@example.test", uid())).await;
    let other = account(&pool).await;
    assert!(store.set_email(other, &old).await.unwrap());
    let used = store.email_revert(&again.hash(), t).await.unwrap().unwrap();
    assert!(matches!(used.outcome, EmailRevertOutcome::AddressTaken));
    let rec = store.find_by_id(a).await.unwrap().unwrap();
    assert_eq!(rec.email, held_address(a));
    assert!(!rec.email_verified);
    assert!(store.find_by_email(&rec.email).await.unwrap().is_none());
}
