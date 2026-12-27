//! The restrictions sweep against accounts that are about to be removed (D-421). Run with a scratch Postgres:
//! `SR_TEST_DATABASE_URL=postgres://... cargo test -p sr-moderation --test sweep_appeals -- --ignored --test-threads=1`

use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};

use sr_db::{PgPool, testing::TestDb};
use sr_moderation::Moderation;

fn uid() -> i64 {
    static N: AtomicI64 = AtomicI64::new(10_000);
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

/// The system user (1) and one account (100) whose 30-day freeze has just run out.
async fn setup(pool: &PgPool, appeal: &str) {
    for (id, name) in [(1, "sideroom"), (100, "frozen")] {
        exec(
            pool,
            &format!("INSERT INTO persons (id) VALUES ({id}) ON CONFLICT DO NOTHING"),
        )
        .await;
        exec(
            pool,
            &format!(
                "INSERT INTO accounts (id, person_id, username, email, password_hash) \
                 VALUES ({id}, {id}, '{name}', '{name}@example.test', 'x') ON CONFLICT DO NOTHING"
            ),
        )
        .await;
    }
    exec(
        pool,
        &format!(
            "INSERT INTO member_restrictions (id, account_id, kind, reason, imposed_by, starts_at, ends_at, \
             removes_account, appeal_state, appealed_at) \
             VALUES (500, 100, 'case_freeze', 'case', 1, now() - interval '30 days', now() - interval '1 minute', \
             TRUE, {appeal}, CASE WHEN {appeal} IS NOT NULL THEN now() END)"
        ),
    )
    .await;
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn an_open_appeal_keeps_the_account_and_the_freeze_past_day_30() {
    let db = TestDb::new().await.expect("test db");
    let pool = db.pool();
    setup(pool, "'open'").await;
    let m = Moderation::new(pool.clone(), Arc::new(uid));
    assert_eq!(m.sweep_restrictions().await.unwrap(), (0, 0));
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM member_restrictions WHERE id = 500 AND state = 'active' AND ends_at > now()"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM accounts WHERE id = 100 AND state = 'active'"
        )
        .await,
        1
    );
    db.cleanup().await.expect("cleanup");
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn a_removal_opens_an_erasure_request_in_the_staff_queue() {
    let db = TestDb::new().await.expect("test db");
    let pool = db.pool();
    setup(pool, "NULL").await;
    let m = Moderation::new(pool.clone(), Arc::new(uid));
    assert_eq!(m.sweep_restrictions().await.unwrap(), (0, 1));
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM data_requests WHERE account_id = 100 AND kind = 'erasure' AND state = 'open'"
        )
        .await,
        1
    );
    db.cleanup().await.expect("cleanup");
}
