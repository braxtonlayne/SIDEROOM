//! D-1104: staff erase banned, suspended and deactivated accounts, and the archived verified address
//! still refuses a banned Person at registration. Run with a scratch Postgres:
//! `SR_TEST_DATABASE_URL=postgres://... cargo test -p sr-db --test erasure_ban -- --ignored --test-threads=1`

use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};

use sr_admin::{
    AccessKind, AuditEntry, DataRequest, DataRequestKind, DataRequestRepository, DataRequestState,
    ErasureOptions, NewDataRequest, data_requests::DAY_MS,
};
use sr_auth::invite::InviteCode;
use sr_db::{
    PgPool,
    account_deletion::{self, Blocked},
    admin_repo::PgAdminRepo,
    registration::{NewRegistration, Rejection, register_with_invite},
    testing::TestDb,
};

const OPTS: ErasureOptions = ErasureOptions {
    delete_messages: false,
    invoice_years: 10,
};
const T0: i64 = 1_800_000_000_000;
const STAFF: i64 = 1;
const INVITER: i64 = 2;
const SUBJECT: i64 = 100;
const ADDRESS: &str = "subject@example.test";

fn ids() -> i64 {
    static N: AtomicI64 = AtomicI64::new(90_000);
    N.fetch_add(1, Ordering::Relaxed)
}

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .expect(sql);
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
        .fetch_one(pool)
        .await
        .expect(sql)
}

async fn account(pool: &PgPool, id: i64, name: &str, verified: bool) {
    sqlx::query("INSERT INTO persons (id) VALUES ($1)")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO accounts (id, person_id, username, email, password_hash, email_verified_at) \
         VALUES ($1, $1, $2, $3, 'phc', CASE WHEN $4 THEN now() END)",
    )
    .bind(id)
    .bind(name)
    .bind(format!("{name}@example.test"))
    .bind(verified)
    .execute(pool)
    .await
    .unwrap();
}

/// A staffer, an inviter with credits and an invite, and the account to erase.
async fn setup(pool: &PgPool, subject_verified: bool) -> InviteCode {
    account(pool, STAFF, "staffer", true).await;
    account(pool, INVITER, "inviter", true).await;
    account(pool, SUBJECT, "subject", subject_verified).await;
    exec(
        pool,
        "INSERT INTO invite_credits_ledger (id, account_id, delta, reason) VALUES (10, 2, 5, 'initial_grant')",
    )
    .await;
    let code = InviteCode::generate().unwrap();
    sqlx::query("INSERT INTO platform_invites (id, code, issuer_account_id) VALUES (20, $1, $2)")
        .bind(code.canonical())
        .bind(INVITER)
        .execute(pool)
        .await
        .unwrap();
    code
}

fn entry(action: &str, target: i64) -> AuditEntry {
    AuditEntry {
        actor_id: STAFF,
        kind: AccessKind::AdminAction,
        action: action.to_owned(),
        target_kind: Some("data_request".into()),
        target_id: Some(target),
        reason: "test".into(),
        ip: None,
        detail: "{}".into(),
    }
}

/// Open, verify and run a staff erasure of `SUBJECT`. Returns the request as listed before the run and as
/// completed.
async fn erase(pool: &PgPool) -> (DataRequest, DataRequest) {
    let r = PgAdminRepo::new(pool.clone(), Arc::new(ids));
    let q = r
        .create(
            &NewDataRequest {
                kind: DataRequestKind::Erasure,
                account_id: SUBJECT,
                received_at_ms: T0,
                due_at_ms: T0 + 30 * DAY_MS,
                note: "by email".into(),
                created_by: STAFF,
            },
            &entry("data_request.create", 0),
        )
        .await
        .unwrap();
    r.verify(q.id, STAFF, T0, &entry("data_request.verify", q.id))
        .await
        .unwrap();
    let before = r.get(q.id).await.unwrap().unwrap();
    r.run_erasure(q.id, T0, OPTS, &entry("data_request.run_erasure", q.id))
        .await
        .unwrap();
    let done = r.get(q.id).await.unwrap().unwrap();
    assert_eq!(done.state, DataRequestState::Completed);
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM accounts WHERE id = 100 AND state = 'deleted'"
        )
        .await,
        1
    );
    (before, done)
}

fn reg(code: &InviteCode, name: &str) -> NewRegistration {
    NewRegistration {
        discord_id: None,
        identity_id: ids(),
        account_id: ids(),
        person_id: ids(),
        ledger_ids: [ids(), ids()],
        code: code.canonical().to_owned(),
        username: name.to_owned(),
        display_name: None,
        email: ADDRESS.into(),
        password_hash: "x".into(),
        account_cap: i64::MAX,
        initial_credits: 5,
    }
}

async fn person_of(pool: &PgPool, account: i64) -> i64 {
    sqlx::query_scalar("SELECT person_id FROM accounts WHERE id = $1")
        .bind(account)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn an_erased_banned_account_stays_refused_until_the_ban_is_lifted() {
    let db = TestDb::new().await.unwrap();
    let pool = db.pool();
    let code = setup(pool, true).await;
    // A ban that exists only as the account's state: erasing it must leave a `person_bans` row.
    exec(
        pool,
        "UPDATE accounts SET state = 'platform_banned' WHERE id = 100",
    )
    .await;
    let (before, done) = erase(pool).await;
    assert!(!before.address_free_after_erasure);
    assert!(done.outcome.unwrap().contains("also used to refuse"));
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM person_bans WHERE person_id = 100 AND lifted_at IS NULL"
        )
        .await,
        1
    );

    let refused = register_with_invite(pool, &reg(&code, "back"))
        .await
        .unwrap();
    assert_eq!(refused.unwrap_err(), Rejection::PersonBanned);
    // The staff record names the way it matched, never the address.
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM suspicion_events WHERE person_id = 100 \
             AND kind = 'reregistration_refused' AND reason NOT LIKE '%@%'"
        )
        .await,
        1
    );

    exec(
        pool,
        "UPDATE person_bans SET lifted_at = now(), lifted_by = 1 WHERE person_id = 100",
    )
    .await;
    let created = register_with_invite(pool, &reg(&code, "back"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(person_of(pool, created.account_id).await, SUBJECT);
    db.cleanup().await.unwrap();
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn an_unverified_archived_address_matches_nobody() {
    let db = TestDb::new().await.unwrap();
    let pool = db.pool();
    let code = setup(pool, false).await;
    exec(
        pool,
        "UPDATE accounts SET state = 'platform_banned' WHERE id = 100",
    )
    .await;
    // Staff are told before the run, and the record says what is true after it.
    let (before, done) = erase(pool).await;
    assert!(before.address_free_after_erasure);
    assert!(!done.address_free_after_erasure);
    assert!(done.outcome.unwrap().contains("does not refuse"));

    let created = register_with_invite(pool, &reg(&code, "other"))
        .await
        .unwrap()
        .unwrap();
    assert_ne!(person_of(pool, created.account_id).await, SUBJECT);
    db.cleanup().await.unwrap();
}

/// D-341: the under-13 path suspends the account and then queues an erasure, which has to run.
#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn a_suspended_account_is_erased_by_staff_but_not_by_itself() {
    let db = TestDb::new().await.unwrap();
    let pool = db.pool();
    setup(pool, true).await;
    exec(
        pool,
        "UPDATE accounts SET state = 'deactivated' WHERE id = 100",
    )
    .await;
    // D-1054: unsent and failed scheduled messages still hold the member's text.
    exec(pool, "INSERT INTO channels (id, type) VALUES (70, 3)").await;
    exec(
        pool,
        "INSERT INTO scheduled_messages (id, author_id, channel_id, content, send_at, status) \
         VALUES (30, 100, 70, 'unsent', now() + interval '1 day', 'pending'), \
         (31, 100, 70, 'never sent', now(), 'failed')",
    )
    .await;
    let own = account_deletion::delete_account(pool, SUBJECT, ids())
        .await
        .unwrap();
    assert!(matches!(own, Err(Blocked::NotActive)));

    erase(pool).await;
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM scheduled_messages WHERE author_id = 100"
        )
        .await,
        0
    );
    // No ban, so none is written.
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM person_bans WHERE person_id = 100"
        )
        .await,
        0
    );
    db.cleanup().await.unwrap();
}

/// Letter case does not get a banned Person, or a taken address, past registration.
#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn addresses_match_whatever_their_letter_case() {
    let db = TestDb::new().await.unwrap();
    let pool = db.pool();
    let code = setup(pool, true).await;
    exec(
        pool,
        "UPDATE accounts SET email = 'Subject@Example.TEST' WHERE id = 100",
    )
    .await;
    let taken = register_with_invite(pool, &reg(&code, "twin"))
        .await
        .unwrap();
    assert_eq!(taken.unwrap_err(), Rejection::EmailTaken);

    exec(
        pool,
        "UPDATE accounts SET state = 'platform_banned' WHERE id = 100",
    )
    .await;
    erase(pool).await;
    let refused = register_with_invite(pool, &reg(&code, "back"))
        .await
        .unwrap();
    assert_eq!(refused.unwrap_err(), Rejection::PersonBanned);
    db.cleanup().await.unwrap();
}

/// Erasing a banned account releases and removes nothing an open case rests on: the held message and the
/// case's evidence stay, and the hold is flagged for staff, as for an active account (MOD-DSR-005).
#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn erasing_a_banned_account_keeps_what_an_open_case_holds() {
    let db = TestDb::new().await.unwrap();
    let pool = db.pool();
    setup(pool, true).await;
    exec(
        pool,
        "UPDATE accounts SET state = 'platform_banned' WHERE id = 100",
    )
    .await;
    exec(
        pool,
        "INSERT INTO moderation_cases (id, category, routing, target_kind, opened_by_kind) \
         VALUES (77, 'harassment', 'platform', 'user', 'staff')",
    )
    .await;
    exec(
        pool,
        "INSERT INTO moderation_case_evidence (id, case_id, kind, payload) \
         VALUES (78, 77, 'target_summary', '{}'::jsonb)",
    )
    .await;
    exec(
        pool,
        "INSERT INTO moderation_holds (id, reason, case_id) VALUES (10, 'evidence', 77)",
    )
    .await;
    exec(pool, "INSERT INTO channels (id, type) VALUES (11, 1)").await;
    exec(pool, "SELECT sr_ensure_message_partition(CURRENT_DATE)").await;
    exec(
        pool,
        "INSERT INTO messages (id, channel_id, author_id, hold_id) \
         VALUES (sr_snowflake_floor(date_trunc('month', now())) + 1000, 11, 100, 10)",
    )
    .await;

    erase(pool).await;

    for sql in [
        "SELECT count(*) FROM messages WHERE author_id = 100 AND hold_id = 10",
        "SELECT count(*) FROM moderation_case_evidence WHERE case_id = 77",
        "SELECT count(*) FROM moderation_holds WHERE id = 10 AND released_at IS NULL \
         AND erasure_flagged_at IS NOT NULL",
        "SELECT count(*) FROM moderation_case_events WHERE case_id = 77 AND kind = 'erasure_hold_flagged'",
    ] {
        assert_eq!(count(pool, sql).await, 1, "{sql}");
    }
    db.cleanup().await.unwrap();
}
