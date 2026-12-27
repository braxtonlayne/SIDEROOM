//! A sign-in through the router leaves a `login_events` row, and the ban-evasion scan finds
//! the person from it (p2-moderation-1). Needs Postgres:
//! `SR_TEST_DATABASE_URL=postgres://... cargo test -p sr-api --test login_history -- --ignored`

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use serde_json::json;
use sr_api::{
    ApiSettings, AppState,
    auth::memory::MemorySessions,
    build_router,
    routes::auth::{self, AuthConfig, AuthService, IdSource, mail::MemoryMailer},
};
use sr_auth::password::{PasswordHasher, PasswordParams};
use sr_db::{
    DbConfig,
    accounts::{self, NewAccount},
    auth_repo::PgAuthRepo,
    auth_store::PgAuthStore,
};
use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};
use tower::ServiceExt;

const PW: &str = "correct horse battery staple";

fn uid() -> i64 {
    static N: AtomicI64 = AtomicI64::new(0);
    let base = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0);
    base * 1000 + N.fetch_add(1, Ordering::Relaxed) % 1000
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn the_evasion_scan_sees_who_signed_in_through_the_router() {
    let url = std::env::var("SR_TEST_DATABASE_URL").expect("SR_TEST_DATABASE_URL must be set");
    let pool = sr_db::connect(&DbConfig::new(url)).await.expect("connect");
    sr_db::migrate(&pool).await.expect("migrate");

    let hasher = PasswordHasher::new(PasswordParams {
        m_cost_kib: 64,
        t_cost: 1,
        p_cost: 1,
    })
    .unwrap();
    let ids: IdSource = Arc::new(uid);
    let repo = PgAuthRepo::new(pool.clone(), Arc::new(uid), [7u8; 32]);
    let store = Arc::new(PgAuthStore::new(pool.clone(), repo, Arc::new(uid)));
    let svc = Arc::new(
        AuthService::new(store, Arc::new(MemoryMailer::new()), ids)
            .with_hasher(hasher.clone())
            .with_config(AuthConfig {
                trust_forwarded_for: true,
                ..AuthConfig::default()
            }),
    );
    let mut settings = ApiSettings::default();
    settings.rate_limit.enabled = false;
    let state = AppState::builder()
        .sessions(Arc::new(MemorySessions::new()))
        .settings(settings)
        .extension(svc)
        .build();
    let app = build_router(state, auth::router());

    let hash = hasher.hash(PW).unwrap();
    let mut people = Vec::new();
    for _ in 0..2 {
        let (id, person_id) = (uid(), uid());
        let name = format!("h{id}");
        let name = &name[..name.len().min(32)];
        let email = format!("{name}@example.test");
        assert!(
            accounts::create_account(
                &pool,
                &NewAccount {
                    flags: 0,
                    id,
                    person_id,
                    username: name,
                    display_name: None,
                    email: &email,
                    password_hash: &hash,
                    state: "active",
                    email_verified: true,
                    initial_credits: 0,
                },
                uid(),
            )
            .await
            .unwrap()
        );
        people.push((person_id, id, name.to_owned()));
    }

    // One address for both, and only for them (a crowded address is no signal).
    let n = uid() as u64;
    let ip = format!("2001:db8:{:x}:{:x}::1", (n >> 16) & 0xffff, n & 0xffff);
    for (_, _, name) in &people {
        let res = app
            .clone()
            .oneshot(
                Request::post("/api/v1/sr/auth/login")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("x-forwarded-for", &ip)
                    .body(Body::from(
                        json!({"login": name, "password": PW}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    let (banned, banned_account, _) = &people[0];
    sqlx::query(
        "INSERT INTO person_bans (id, person_id, category, banned_by) VALUES ($1, $2, 'standard', $3)",
    )
    .bind(uid())
    .bind(banned)
    .bind(banned_account)
    .execute(&pool)
    .await
    .unwrap();

    let moderation = sr_moderation::service::Moderation::new(pool.clone(), Arc::new(uid));
    assert!(moderation.scan_person(people[1].0).await.unwrap() > 0);
}
