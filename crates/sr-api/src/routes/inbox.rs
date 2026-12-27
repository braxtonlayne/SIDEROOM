//! The inbox's Mentions tab (LNG-NTF-006): `GET /users/@me/mentions`, Discord's
//! recent-mentions endpoint. The source finds candidate messages of the last seven days;
//! this module drops everything the caller can no longer see and renders the rest.

use crate::routes::Ext;
use crate::routes::messages::MessagesDeps;
use crate::routes::messages::model::MessageObject;
use crate::routes::messages::render::render_many;
use crate::routes::social::error::{MsgResult, invalid};
use crate::routes::social::util::actor;
use crate::{Principal, openapi::ErrorBody, state::AppState};
use async_trait::async_trait;
use axum::{Json, Router, extract::Query, routing::get};
use serde::Deserialize;
use sr_core::permissions::Permissions;
use sr_core::{ChannelId, GuildId, MessageId, UserId};
use std::collections::HashMap;
use std::sync::Arc;
use utoipa::{IntoParams, OpenApi};

/// Most mentions per page.
pub const MAX_LIMIT: u32 = 50;

/// What to look for.
#[derive(Debug, Clone, Copy)]
pub struct MentionQuery {
    pub user: UserId,
    pub limit: u32,
    /// Only messages with an id below this.
    pub before: Option<MessageId>,
    pub include_roles: bool,
    pub include_everyone: bool,
    pub guild: Option<GuildId>,
}

/// Finds mention candidates; the Postgres implementation lives in `sr-server`.
#[async_trait]
pub trait MentionSource: Send + Sync {
    /// `(channel, message)` pairs, newest first, from the last seven days.
    async fn recent(&self, q: MentionQuery) -> Result<Vec<(ChannelId, MessageId)>, String>;
}

pub struct InboxDeps {
    source: Arc<dyn MentionSource>,
}

impl InboxDeps {
    pub fn new(source: Arc<dyn MentionSource>) -> Self {
        Self { source }
    }
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct MentionsParams {
    /// 1 to 50, default 25.
    pub limit: Option<u32>,
    /// Message snowflake: return mentions older than this.
    pub before: Option<String>,
    /// Include messages that mention one of your roles (default true).
    pub roles: Option<bool>,
    /// Include `@everyone` and `@here` (default true).
    pub everyone: Option<bool>,
    /// Restrict to one server.
    pub guild_id: Option<String>,
}

pub fn router() -> Router<AppState> {
    Router::new().route("/users/@me/mentions", get(recent_mentions))
}

/// Messages from the last seven days that mention the caller, newest first.
#[utoipa::path(
    get,
    path = "/users/@me/mentions",
    params(MentionsParams),
    responses((status = 200, body = Vec<MessageObject>), (status = 400, body = ErrorBody)),
    security(("authorization" = []), ("session" = []))
)]
pub async fn recent_mentions(
    p: Principal,
    Ext(deps): Ext<InboxDeps>,
    Ext(messages): Ext<MessagesDeps>,
    Query(q): Query<MentionsParams>,
) -> MsgResult<Json<Vec<MessageObject>>> {
    let me = actor(&p)?;
    let parse = |field: &str, raw: &Option<String>| -> MsgResult<Option<u64>> {
        match raw {
            None => Ok(None),
            Some(s) => s
                .parse::<u64>()
                .map(Some)
                .map_err(|_| invalid(field, "SNOWFLAKE_INVALID", "Not a valid ID.")),
        }
    };
    let query = MentionQuery {
        user: me,
        limit: q.limit.unwrap_or(25).clamp(1, MAX_LIMIT),
        before: parse("before", &q.before)?.map(MessageId::new),
        include_roles: q.roles.unwrap_or(true),
        include_everyone: q.everyone.unwrap_or(true),
        guild: parse("guild_id", &q.guild_id)?.map(GuildId::new),
    };
    let found = deps.source.recent(query).await.map_err(|e| {
        tracing::error!(error = %e, "listing mentions failed");
        sr_core::ErrorCode::SrInternal
    })?;
    let mut by_channel: HashMap<ChannelId, Vec<MessageId>> = HashMap::new();
    for (c, m) in &found {
        by_channel.entry(*c).or_default().push(*m);
    }
    let mut msgs = Vec::new();
    for (channel, ids) in by_channel {
        // Anything the caller can no longer see (left the server, lost the channel) is dropped.
        let Ok(access) = messages.access(me, channel).await else {
            continue;
        };
        // The text is history: it needs READ_MESSAGE_HISTORY as well as VIEW_CHANNEL (D-1067).
        if access.require(Permissions::READ_MESSAGE_HISTORY).is_err() {
            continue;
        }
        if let Ok(list) = messages.repo.get_messages(channel, &ids).await {
            msgs.extend(list.into_iter().filter(sr_chat::Message::is_visible));
        }
    }
    msgs.sort_by_key(|m| std::cmp::Reverse(m.id));
    let rendered = render_many(&messages, me, &msgs).await?;
    Ok(Json(rendered))
}

#[derive(OpenApi)]
#[openapi(paths(recent_mentions), components(schemas(ErrorBody, MessageObject)))]
pub struct InboxApi;

/// The OpenAPI fragment for the inbox endpoints.
pub fn openapi() -> utoipa::openapi::OpenApi {
    InboxApi::openapi()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{BotIdentity, memory::MemoryBots};
    use crate::routes::messages::FixedEntitlements;
    use crate::{ApiSettings, build_router};
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use http_body_util::BodyExt;
    use sr_chat::guild_rules::plan_new_guild;
    use sr_chat::memory::MemoryBackend;
    use sr_chat::repo::{GuildRepository, MessageRepository};
    use sr_chat::{Member, Message, MessageType, Visibility};
    use sr_core::{Clock, ManualClock, SnowflakeGenerator};
    use sr_events::InProcessBus;
    use sr_storage::ObjectStoreStorage;
    use tower::ServiceExt;

    struct Fixed(ChannelId, MessageId);

    #[async_trait]
    impl MentionSource for Fixed {
        async fn recent(&self, _q: MentionQuery) -> Result<Vec<(ChannelId, MessageId)>, String> {
            Ok(vec![(self.0, self.1)])
        }
    }

    async fn mentions(app: &Router) -> serde_json::Value {
        let req = Request::builder()
            .uri("/api/v1/users/@me/mentions")
            .header("authorization", "Bot bot")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn a_channel_with_history_denied_shows_no_mentions() {
        let now = 1_800_000_000_000;
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(now));
        let backend = MemoryBackend::new();
        let ids = SnowflakeGenerator::new(clock.clone(), 9, 9).unwrap();
        let bp = plan_new_guild(UserId::new(1), "Club", now, || ids.generate()).unwrap();
        let (guild, channel) = (bp.guild.id, bp.channels[2].id);
        backend.insert_guild(&bp).await.unwrap();
        backend.data().members.push(Member {
            guild_id: guild,
            user_id: UserId::new(2),
            nick: None,
            role_ids: vec![],
            joined_at_ms: now,
            communication_disabled_until_ms: None,
            pending: false,
            avatar_key: None,
            banner_key: None,
            bio: None,
            extras: Default::default(),
        });
        let id = MessageId::new(ids.generate().get());
        backend
            .insert_message(&Message {
                id,
                channel_id: channel,
                guild_id: Some(guild),
                author_id: UserId::new(1),
                kind: MessageType::Default,
                content: "<@2> the old plan".into(),
                flags: 0,
                edited_at_ms: None,
                reference: None,
                attachment_ids: vec![],
                embeds: vec![],
                components: vec![],
                sticker_ids: vec![],
                poll: None,
                mention_everyone: false,
                mention_user_ids: vec![UserId::new(2)],
                mention_role_ids: vec![],
                mention_channel_ids: vec![],
                pinned: false,
                visibility: Visibility::Visible,
                deleted_at_ms: None,
                purge_after_ms: None,
                hold_id: None,
            })
            .await
            .unwrap();
        let messages = MessagesDeps::new(
            backend.clone(),
            Arc::new(backend.clone()),
            Arc::new(ObjectStoreStorage::in_memory()),
            Arc::new(InProcessBus::new()),
            Arc::new(FixedEntitlements(1 << 20)),
            Arc::new(backend.clone()),
            None,
            clock.clone(),
            1,
            1,
        )
        .unwrap();
        let bots = Arc::new(MemoryBots::new());
        bots.insert(
            "bot",
            BotIdentity {
                user_id: 2,
                application_id: 1,
            },
        );
        let mut api = ApiSettings::default();
        api.rate_limit.enabled = false;
        let state = AppState::builder()
            .settings(api)
            .bots(bots)
            .clock(clock)
            .extension(Arc::new(InboxDeps::new(Arc::new(Fixed(channel, id)))))
            .extension(Arc::new(messages))
            .build();
        let app = build_router(state, router());

        assert_eq!(mentions(&app).await.as_array().unwrap().len(), 1);
        for role in backend.data().roles.iter_mut() {
            role.permissions.remove(Permissions::READ_MESSAGE_HISTORY);
        }
        assert!(mentions(&app).await.as_array().unwrap().is_empty());
    }
}
