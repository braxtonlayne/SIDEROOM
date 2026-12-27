//! Endpoint tests that need no database: authentication on eve    let ids: Vec<&str> = seen.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["1"]);y route, id and body validation that runs before
//! any query, the error mapping, and the OpenAPI fragment. Behaviour against real tables is covered by
//! `sr-userfeat/tests/db.rs` and the Postgres-backed wiring tests in `sr-server`.

use super::community::{read_only, visible_to};
use super::{UserFeatDeps, body_time, openapi, router, uerr};
use crate::routes::messages::{FixedEntitlements, MessagesDeps};
use crate::routes::settings::deps::GuildAccess;
use crate::{
    ApiSettings, AppState,
    auth::{csrf, memory::MemorySessions},
    build_router,
};
use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sr_auth::{
    repo::{SessionRecord, SessionRepository},
    session::SessionToken,
};
use sr_chat::Member;
use sr_chat::guild_rules::plan_new_guild;
use sr_chat::memory::{MemoryBackend, MemoryRepo};
use sr_chat::repo::GuildRepository;
use sr_core::permissions::{Overwrite, OverwriteKind, Permissions};
use sr_core::{ChannelId, Clock, ManualClock, Snowflake, SnowflakeGenerator, UserId};
use sr_events::InProcessBus;
use sr_features::{FeatureRegistry, FeatureService, InMemorySettingsStore};
use sr_storage::ObjectStoreStorage;
use sr_userfeat::suggestions::Suggestion;
use sr_userfeat::{Card, Poster, SendFailure, UfError, UserFeatures, register_all};
use std::sync::Arc;
use tower::ServiceExt;

const MEMBER: i64 = 20;

struct NoPoster;

#[async_trait::async_trait]
impl Poster for NoPoster {
    async fn post(&self, _c: i64, _card: Card) -> Result<i64, String> {
        Err("no chat".into())
    }
    async fn dm(&self, _u: i64, _card: Card) -> Result<(i64, i64), String> {
        Err("no chat".into())
    }
    async fn send_as(&self, _a: i64, _c: i64, _t: &str) -> Result<i64, SendFailure> {
        Err(SendFailure::Permanent("no chat".into()))
    }
    async fn react(&self, _c: i64, _m: i64, _e: &str) {}
    async fn edit(&self, _c: i64, _m: i64, _card: Card) {}
    async fn add_role(&self, _g: i64, _u: i64, _r: i64) -> bool {
        false
    }
    async fn remove_role(&self, _g: i64, _u: i64, _r: i64) -> bool {
        false
    }
}

struct Env {
    app: Router,
    token: String,
}

async fn env() -> Env {
    env_with(None).await
}

async fn env_with(gate: Option<Arc<crate::auth::RestrictionGate>>) -> Env {
    let sessions = Arc::new(MemorySessions::new());
    let t = SessionToken::generate().unwrap();
    sessions
        .create(SessionRecord {
            id: 100,
            user_id: MEMBER,
            token_hash: t.hash(),
            created_at: 0,
            last_seen_at: i64::MAX / 4,
            expires_at: i64::MAX / 4,
            device_name: None,
        })
        .await
        .unwrap();
    // A pool that never connects: every request below is answered before the first query.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(100))
        .connect_lazy("postgres://nobody@127.0.0.1:1/none")
        .unwrap();
    let mut registry = FeatureRegistry::new();
    register_all(&mut registry).unwrap();
    let features = FeatureService::new(
        Arc::new(registry),
        Arc::new(InMemorySettingsStore::new()),
        None,
    );
    let uf = UserFeatures::new(pool, features, Arc::new(|| 4242));
    let deps = UserFeatDeps {
        uf,
        poster: Arc::new(NoPoster),
        net_policy: sr_net::Policy::default(),
    };
    let mut settings = ApiSettings::default();
    settings.rate_limit.enabled = false;
    let mut state = AppState::builder()
        .settings(settings)
        .sessions(sessions)
        .extension(Arc::new(deps));
    if let Some(g) = gate {
        state = state.extension(g);
    }
    let state = state.build();
    Env {
        app: build_router(state, router()),
        token: t.expose().to_owned(),
    }
}

impl Env {
    async fn call(
        &self,
        signed_in: bool,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method.clone())
            .uri(format!("/api/v1{path}"))
            .header("origin", "http://localhost:8080");
        if signed_in {
            req = req.header("cookie", format!("sr_session={}", self.token));
            if method != Method::GET {
                req = req.header("x-sr-csrf", csrf::token_for(&self.token));
            }
        }
        let body = match body {
            Some(b) => {
                req = req.header("content-type", "application/json");
                Body::from(b.to_string())
            }
            None => Body::empty(),
        };
        let resp = self
            .app
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
}

type Call = (Method, &'static str, Option<Value>);

fn routes() -> Vec<Call> {
    vec![
        (
            Method::POST,
            "/channels/9/scheduled-messages",
            Some(json!({ "content": "x", "send_at": "2030-01-01T00:00:00Z" })),
        ),
        (Method::GET, "/users/@me/scheduled-messages", None),
        (
            Method::PATCH,
            "/users/@me/scheduled-messages/9",
            Some(json!({ "content": "y" })),
        ),
        (Method::DELETE, "/users/@me/scheduled-messages/9", None),
        (Method::GET, "/users/@me/reminders", None),
        (
            Method::POST,
            "/users/@me/reminders",
            Some(json!({ "in_seconds": 60 })),
        ),
        (Method::DELETE, "/users/@me/reminders/9", None),
        (
            Method::PUT,
            "/channels/9/messages/8/bookmark",
            Some(json!({ "note": "n" })),
        ),
        (Method::GET, "/users/@me/bookmarks", None),
        (
            Method::PATCH,
            "/users/@me/bookmarks/8",
            Some(json!({ "note": "n" })),
        ),
        (Method::DELETE, "/users/@me/bookmarks/8", None),
        (Method::GET, "/guilds/9/modules", None),
        (Method::GET, "/users/@me/birthday", None),
        (
            Method::PUT,
            "/users/@me/birthday",
            Some(json!({ "month": 5, "day": 5 })),
        ),
        (Method::DELETE, "/users/@me/birthday", None),
        (Method::GET, "/guilds/9/birthdays", None),
        (Method::GET, "/guilds/9/leveling/rank/@me", None),
        (Method::GET, "/guilds/9/leveling/leaderboard", None),
        (
            Method::PUT,
            "/users/@me/guilds/9/leveling",
            Some(json!({ "enabled": false })),
        ),
        (Method::GET, "/guilds/9/rss-feeds", None),
        (
            Method::POST,
            "/guilds/9/rss-feeds",
            Some(json!({ "url": "https://example.test/f", "channel_id": "3" })),
        ),
        (
            Method::PATCH,
            "/guilds/9/rss-feeds/4",
            Some(json!({ "enabled": false })),
        ),
        (Method::DELETE, "/guilds/9/rss-feeds/4", None),
        (Method::GET, "/guilds/9/poll-templates", None),
        (
            Method::POST,
            "/guilds/9/poll-templates",
            Some(json!({ "name": "n", "question": "q", "answers": ["a", "b"] })),
        ),
        (
            Method::PATCH,
            "/guilds/9/poll-templates/4",
            Some(json!({ "name": "n", "question": "q", "answers": ["a", "b"] })),
        ),
        (Method::DELETE, "/guilds/9/poll-templates/4", None),
        (Method::GET, "/guilds/9/suggestions", None),
        (
            Method::POST,
            "/guilds/9/suggestions",
            Some(json!({ "content": "c" })),
        ),
        (
            Method::PATCH,
            "/guilds/9/suggestions/4",
            Some(json!({ "status": "approved" })),
        ),
        (Method::DELETE, "/guilds/9/suggestions/4", None),
        (Method::GET, "/guilds/9/tickets", None),
        (
            Method::POST,
            "/guilds/9/tickets",
            Some(json!({ "subject": "help" })),
        ),
        (Method::POST, "/guilds/9/tickets/4/close", None),
    ]
}

#[tokio::test]
async fn every_route_needs_a_session() {
    let e = env().await;
    for (method, path, body) in routes() {
        let (status, _) = e.call(false, method.clone(), path, body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
    }
}

#[tokio::test]
async fn malformed_ids_are_not_found_before_any_query() {
    let e = env().await;
    for (method, path) in [
        (Method::PATCH, "/users/@me/scheduled-messages/abc"),
        (Method::DELETE, "/users/@me/scheduled-messages/abc"),
        (Method::DELETE, "/users/@me/reminders/abc"),
        (Method::PATCH, "/users/@me/bookmarks/abc"),
        (Method::DELETE, "/users/@me/bookmarks/0"),
    ] {
        let body = (method == Method::PATCH).then(|| json!({ "note": "n" }));
        let (status, body) = e.call(true, method.clone(), path, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}: {body}");
        assert_eq!(body["code"], 900009, "{method} {path}");
    }
}

#[tokio::test]
async fn bodies_are_validated_before_any_query() {
    let e = env().await;
    // A birthday that does not exist on the calendar.
    let (status, body) = e
        .call(
            true,
            Method::PUT,
            "/users/@me/birthday",
            Some(json!({ "month": 2, "day": 30 })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], 50035);
    let (status, _) = e
        .call(
            true,
            Method::PUT,
            "/users/@me/birthday",
            Some(json!({ "month": "may" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // An unparseable time on an edit.
    let (status, body) = e
        .call(
            true,
            Method::PATCH,
            "/users/@me/scheduled-messages/9",
            Some(json!({ "send_at": "tomorrow" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[test]
fn errors_map_to_their_codes() {
    use crate::routes::messages::error::MsgError;
    let code = |e: UfError| match uerr(e) {
        MsgError::Api(a) => a.status(),
        MsgError::RetryAfter { .. } => 429,
    };
    assert_eq!(code(UfError::NotFound("x")), 404);
    assert_eq!(code(UfError::Forbidden), 403);
    assert_eq!(code(UfError::Invalid("x".into())), 400);
    assert_eq!(code(UfError::Conflict("x".into())), 409);
    assert_eq!(code(UfError::Disabled("x")), 403);
    assert_eq!(code(UfError::Storage("x".into())), 500);
}

#[test]
fn iso_times_parse_to_milliseconds() {
    assert_eq!(
        body_time("send_at", "2030-01-01T00:00:00Z").unwrap(),
        1_893_456_000_000
    );
    assert!(body_time("send_at", "2030-13-01T00:00:00Z").is_err());
    assert!(body_time("send_at", "soon").is_err());
}

#[test]
fn openapi_lists_every_path() {
    let doc = serde_json::to_value(openapi()).unwrap();
    let documented: Vec<&String> = doc["paths"].as_object().unwrap().keys().collect();
    // A documented path matches a concrete one when every segment is equal or a `{parameter}`.
    let matches = |doc: &str, path: &str| {
        let (d, p): (Vec<_>, Vec<_>) = (doc.split('/').collect(), path.split('/').collect());
        d.len() == p.len() && d.iter().zip(&p).all(|(d, p)| d.starts_with('{') || d == p)
    };
    for (_, path, _) in routes() {
        assert!(
            documented.iter().any(|d| matches(d, path)),
            "{path} is not documented"
        );
    }
}

/// Holds everyone back from posting (a timeout or a case freeze, MOD-GRD-001).
struct Frozen;

#[async_trait::async_trait]
impl crate::auth::AccountRestrictions for Frozen {
    async fn restricted_from_posting(&self, _user_id: i64) -> Result<bool, String> {
        Ok(true)
    }
}

/// D-1054: a restricted account schedules nothing, changes nothing scheduled, suggests nothing and posts no
/// status ring. The gate answers before the handlers, so no database is needed.
#[tokio::test]
async fn a_restricted_account_cannot_publish_through_the_feature_modules() {
    let e = env_with(Some(Arc::new(crate::auth::RestrictionGate(Arc::new(
        Frozen,
    )))))
    .await;
    for (method, path) in [
        (Method::POST, "/channels/9/scheduled-messages"),
        (Method::PATCH, "/users/@me/scheduled-messages/9"),
        (Method::POST, "/guilds/9/suggestions"),
        (Method::POST, "/users/@me/rings"),
        (Method::POST, "/users/@me/rings/media"),
    ] {
        let (status, body) = e.call(true, method.clone(), path, Some(json!({}))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {body}");
        assert_eq!(body["code"], 900124, "{method} {path}");
    }
}

const T0: i64 = 1_800_000_000_000;

/// A server with `MEMBER` in it, a public text channel, and a second one `@everyone` cannot see.
async fn suggestion_world() -> (MessagesDeps, GuildAccess, ChannelId, ChannelId) {
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(T0));
    let repo = MemoryRepo::default();
    let backend = MemoryBackend::new();
    let ids = SnowflakeGenerator::new(clock.clone(), 9, 9).unwrap();
    let bp = plan_new_guild(UserId::new(1), "Club", T0, || ids.generate()).unwrap();
    let (guild, open) = (bp.guild.clone(), bp.channels[2].id);
    let hidden = ChannelId::new(ids.generate().get());
    repo.insert_guild(&bp).await.unwrap();
    let member = Member {
        guild_id: guild.id,
        user_id: UserId::new(MEMBER as u64),
        nick: None,
        role_ids: vec![],
        joined_at_ms: T0,
        communication_disabled_until_ms: None,
        pending: false,
        avatar_key: None,
        banner_key: None,
        bio: None,
        extras: Default::default(),
    };
    {
        let mut s = repo.store.lock().unwrap();
        s.members.push(member.clone());
        let mut private = s.channels[&open].clone();
        private.id = hidden;
        s.channels.insert(hidden, private);
        s.overwrites.insert(
            hidden,
            vec![Overwrite {
                id: Snowflake::new(guild.id.get()),
                kind: OverwriteKind::Role,
                allow: Permissions::empty(),
                deny: Permissions::VIEW_CHANNEL,
            }],
        );
    }
    let messages = MessagesDeps::new(
        repo,
        Arc::new(backend.clone()),
        Arc::new(ObjectStoreStorage::in_memory()),
        Arc::new(InProcessBus::new()),
        Arc::new(FixedEntitlements(1 << 20)),
        Arc::new(backend),
        None,
        clock,
        1,
        1,
    )
    .unwrap();
    let access = GuildAccess {
        guild,
        member,
        roles: vec![],
        perms: Permissions::VIEW_CHANNEL,
    };
    (messages, access, open, hidden)
}

fn suggestion(id: &str, channel: ChannelId) -> Suggestion {
    Suggestion {
        id: id.into(),
        channel_id: channel.to_string(),
        message_id: "1".into(),
        author_id: "1".into(),
        content: "more snacks".into(),
        status: "open".into(),
        response: String::new(),
        responder_id: None,
        created_at: String::new(),
        updated_at: String::new(),
        votes: Default::default(),
        my_vote: None,
    }
}

/// FEAT-7: a suggestion in a channel the caller cannot see is not listed.
#[tokio::test]
async fn suggestions_in_a_hidden_channel_are_not_listed() {
    let (m, _, open, hidden) = suggestion_world().await;
    let rows = vec![suggestion("1", open), suggestion("2", hidden)];
    let user = UserId::new(MEMBER as u64);
    let seen = visible_to(&m, user, rows.clone()).await;
    assert_eq!(seen.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["1"]);
    let owner = visible_to(&m, UserId::new(1), rows).await;
    assert_eq!(owner.len(), 2);
}

/// FEAT-5: a timed-out member, or one who has not passed screening, cannot suggest.
#[tokio::test]
async fn a_timed_out_member_is_read_only_for_suggestions() {
    let (_, mut access, _, _) = suggestion_world().await;
    let user = UserId::new(MEMBER as u64);
    assert!(!read_only(&access, user, T0));
    access.member.communication_disabled_until_ms = Some(T0 + 60_000);
    assert!(read_only(&access, user, T0));
    assert!(!read_only(&access, user, T0 + 120_000), "the timeout ran out");
    access.member.communication_disabled_until_ms = None;
    access.member.pending = true;
    assert!(read_only(&access, user, T0));
}
