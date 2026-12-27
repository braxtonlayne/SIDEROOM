//! D-1061: ended session rows are purged after 7 days. Run with a scratch Postgres:
//! `SR_TEST_DATABASE_URL=postgres://... cargo test -p sr-db --test session_purge -- --ignored`

use sr_db::{PgPool, session_purge::purge_ended_sessions, testing::TestDb};

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .expect(sql);
}

/// One session of account 1; `expires` and `revoked` are SQL expressions.
async fn session(pool: &PgPool, id: i64, expires: &str, revoked: &str) {
    exec(
        pool,
        &format!(
            "INSERT INTO sessions (id, account_id, token_hash, expires_at, revoked_at) \
             VALUES ({id}, 1, decode(repeat('{id}', 32), 'hex'), {expires}, {revoked})"
        ),
    )
    .await;
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn only_sessions_ended_a_week_ago_are_deleted() {
    let db = TestDb::new().await.unwrap();
    let pool = db.pool();
    exec(pool, "INSERT INTO persons (id) VALUES (1)").await;
    exec(
        pool,
        "INSERT INTO accounts (id, person_id, username, email, password_hash) \
         VALUES (1, 1, 'member', 'member@example.test', 'x')",
    )
    .await;
    let live = "now() + interval '1 day'";
    session(pool, 11, "now() - interval '8 days'", "NULL").await;
    session(pool, 12, live, "now() - interval '8 days'").await;
    session(pool, 13, "now() - interval '6 days'", "NULL").await;
    session(pool, 14, live, "now() - interval '6 days'").await;
    session(pool, 15, live, "NULL").await;
    exec(
        pool,
        "INSERT INTO login_events (id, account_id, success, created_at) \
         VALUES (20, 1, TRUE, now() - interval '30 days')",
    )
    .await;

    assert_eq!(purge_ended_sessions(pool).await.unwrap(), 2);

    let left: Vec<i64> = sqlx::query_scalar("SELECT id FROM sessions ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap();
    assert_eq!(left, vec![13, 14, 15]);
    let history: i64 = sqlx::query_scalar("SELECT count(*) FROM login_events")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(history, 1);
    db.cleanup().await.unwrap();
}
