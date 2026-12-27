//! Direct messages and group DMs (LNG-DM-*, Q112-Q114).
//!
//! `GET/PATCH/DELETE /channels/{id}` belong to the guilds router (route ownership,
//! open question 156), so the DM-specific edit and close live under
//! `/users/@me/channels/{id}`.

use super::deps::SocialDeps;
use super::error::{ApiJson, MsgResult, invalid};
use super::events::SocialEvent;
use super::model::{
    CreateDmBody, DmChannelObject, EditDmBody, MessageRequestBody, RequestPreviewObject,
};
use super::util::{actor, channel_id, user_id};
use crate::routes::MaybeExt;
use crate::routes::media::MediaDeps;
use crate::routes::messages::{DmAnnouncer, DmSendGate};
use crate::{Principal, openapi::ErrorBody, routes::Ext};
use axum::{Json, extract::Path, http::StatusCode};
use serde_json::{Value, json};
use sr_chat::social::dm::{DmChannel, DmKind, GroupEdit, RequestReason, RequestState};
use sr_chat::social::repo::DmRepository;
use sr_core::{ChannelId, ErrorCode, UserId};
use sr_storage::media::MediaKind;

/// Open conversations of the caller (hidden ones excluded), newest first.
#[utoipa::path(
    get,
    path = "/users/@me/channels",
    responses((status = 200, body = Vec<DmChannelObject>), (status = 401, body = ErrorBody)),
    security(("authorization" = []), ("session" = []))
)]
pub async fn list(
    p: Principal,
    Ext(deps): Ext<SocialDeps>,
    MaybeExt(messages): MaybeExt<crate::routes::messages::MessagesDeps>,
) -> MsgResult<Json<Vec<DmChannelObject>>> {
    let me = actor(&p)?;
    let dms = deps.service.list_dms(me).await?;
    let limit = match &messages {
        Some(m) => Some(m.effective_upload_limit(me, None).await),
        None => None,
    };
    let users = deps
        .summaries(dms.iter().flat_map(|d| d.recipients.iter().copied()))
        .await?;
    let mut out = Vec::with_capacity(dms.len());
    let mut pending: Vec<ChannelId> = Vec::new();
    for dm in &dms {
        let mut obj = DmChannelObject::new(dm, me, &users);
        obj.sr_max_upload_bytes = limit;
        // Pending requests, and the ones filed as spam ("Likely spam", RDY-PAR-004).
        let state = deps.service.request_state(me, dm.id).await?;
        if matches!(state, Some(RequestState::Pending | RequestState::Spam)) {
            obj.is_message_request = Some(true);
            obj.sr_request_reason = deps
                .service
                .request_reason(me, dm.id)
                .await?
                .or((state == Some(RequestState::Spam)).then_some(RequestReason::Spam))
                .map(|r| r.as_str().to_owned());
            pending.push(dm.id);
        }
        out.push(obj);
    }
    // D-688: what each pending sender wrote last, for all of them in one read.
    let previews = deps.service.request_previews(me, &pending).await?;
    for (obj, dm) in out.iter_mut().zip(&dms) {
        if let Some(g) = previews
            .get(&dm.id)
            .filter(|_| obj.is_message_request == Some(true))
        {
            obj.sr_request_preview = Some(RequestPreviewObject::new(g));
        }
    }
    Ok(Json(out))
}

/// Open (or find) a 1:1 DM with `recipient_id`, or create a group DM from
/// `recipients` (the caller's friends).
#[utoipa::path(
    post,
    path = "/users/@me/channels",
    request_body = CreateDmBody,
    responses(
        (status = 200, body = DmChannelObject),
        (status = 400, body = ErrorBody),
        (status = 403, body = ErrorBody),
        (status = 404, body = ErrorBody)
    ),
    security(("authorization" = []), ("session" = []))
)]
pub async fn create(
    p: Principal,
    Ext(deps): Ext<SocialDeps>,
    ApiJson(body): ApiJson<CreateDmBody>,
) -> MsgResult<Json<DmChannelObject>> {
    let me = actor(&p)?;
    let recipients = body
        .recipients
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|r| user_id(r))
        .collect::<MsgResult<Vec<UserId>>>()?;
    let single = match (&body.recipient_id, recipients.as_slice()) {
        (Some(id), []) => Some(user_id(id)?),
        (None, [one]) => Some(*one),
        (None, []) => {
            return Err(invalid(
                "recipient_id",
                "BASE_TYPE_REQUIRED",
                "recipient_id or recipients is required.",
            ));
        }
        _ => None,
    };
    if let Some(target) = single {
        let opened = deps.service.open_dm(me, target).await?;
        if opened.created {
            // A request-state DM stays invisible to the recipient until accepted.
            announce(&deps, "CHANNEL_CREATE", &opened.channel, &[me]).await?;
        }
        let users = deps
            .summaries(opened.channel.recipients.iter().copied())
            .await?;
        return Ok(Json(DmChannelObject::new(&opened.channel, me, &users)));
    }
    if body.recipient_id.is_some() {
        return Err(invalid(
            "recipients",
            "BASE_TYPE_BAD_VALUE",
            "Use either recipient_id or recipients.",
        ));
    }
    let dm = deps
        .service
        .create_group_dm(me, &recipients, body.name.as_deref())
        .await?;
    announce(&deps, "CHANNEL_CREATE", &dm, &dm.recipients).await?;
    let users = deps.summaries(dm.recipients.iter().copied()).await?;
    Ok(Json(DmChannelObject::new(&dm, me, &users)))
}

/// Rename a group DM, change its icon, or transfer ownership (owner only).
#[utoipa::path(
    patch,
    path = "/users/@me/channels/{channel_id}",
    params(("channel_id" = String, Path, description = "Group DM snowflake")),
    request_body = EditDmBody,
    responses((status = 200, body = DmChannelObject), (status = 400, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)),
    security(("authorization" = []), ("session" = []))
)]
pub async fn edit(
    p: Principal,
    Ext(deps): Ext<SocialDeps>,
    MaybeExt(media): MaybeExt<MediaDeps>,
    Path(channel): Path<String>,
    ApiJson(body): ApiJson<EditDmBody>,
) -> MsgResult<Json<DmChannelObject>> {
    let me = actor(&p)?;
    let cid = channel_id(&channel)?;
    // The icon is an image data URI that goes through the media pipeline (G-50); anything
    // else is refused. `null` removes it. Nothing is stored when the edit is not allowed.
    let mut stored_icon: Option<String> = None;
    let mut old_icon: Option<String> = None;
    let mut icon_key: Option<Option<String>> = None;
    if let Some(icon) = &body.icon {
        let before = fetch(&deps, me, cid).await?;
        if before.kind != DmKind::Group {
            return Err(sr_chat::social::SocialError::NotGroupDm.into());
        }
        old_icon = before.icon_key.clone();
        icon_key = Some(match icon {
            None => None,
            Some(uri) => {
                let Some(m) = &media else {
                    tracing::error!("group icon edit needs MediaDeps registered on AppState");
                    return Err(ErrorCode::SrInternal.into());
                };
                let hash = m
                    .store(MediaKind::ChannelIcon, cid.get(), "icon", uri.clone())
                    .await?;
                stored_icon = Some(hash.clone());
                Some(hash)
            }
        });
    }
    let mut dm = None;
    if let Some(owner) = &body.owner_id {
        dm = Some(
            deps.service
                .transfer_owner(me, cid, user_id(owner)?)
                .await?,
        );
    }
    if body.name.is_some() || icon_key.is_some() {
        let edit = GroupEdit {
            name: body.name.clone(),
            icon_key,
        };
        match deps.service.edit_group(me, cid, &edit).await {
            Ok(d) => dm = Some(d),
            Err(e) => {
                if let (Some(m), Some(h)) = (&media, &stored_icon) {
                    m.remove(MediaKind::ChannelIcon, cid.get(), h).await;
                }
                return Err(e.into());
            }
        }
        // Committed: drop the icon this edit replaced or cleared.
        if let (Some(m), Some(old)) = (&media, &old_icon)
            && stored_icon.as_ref() != Some(old)
        {
            m.remove(MediaKind::ChannelIcon, cid.get(), old).await;
        }
    }
    let dm = match dm {
        Some(dm) => dm,
        None => fetch(&deps, me, cid).await?,
    };
    announce(&deps, "CHANNEL_UPDATE", &dm, &dm.recipients).await?;
    let users = deps.summaries(dm.recipients.iter().copied()).await?;
    Ok(Json(DmChannelObject::new(&dm, me, &users)))
}

/// Close a 1:1 DM (it reappears on the next message) or leave a group DM.
#[utoipa::path(
    delete,
    path = "/users/@me/channels/{channel_id}",
    params(("channel_id" = String, Path, description = "DM snowflake")),
    responses((status = 204, description = "Closed or left"), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)),
    security(("authorization" = []), ("session" = []))
)]
pub async fn close(
    p: Principal,
    Ext(deps): Ext<SocialDeps>,
    Path(channel): Path<String>,
) -> MsgResult<StatusCode> {
    let me = actor(&p)?;
    let cid = channel_id(&channel)?;
    let dm = fetch(&deps, me, cid).await?;
    if dm.kind == DmKind::Group {
        remove_member(&deps, me, &dm, me).await?;
    } else {
        deps.service.close_dm(me, cid).await?;
        announce(&deps, "CHANNEL_DELETE", &dm, &[me]).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Move a Message Request to `accepted`, `ignored` or `spam`.
#[utoipa::path(
    put,
    path = "/users/@me/channels/{channel_id}/request",
    params(("channel_id" = String, Path, description = "DM snowflake")),
    request_body = MessageRequestBody,
    responses((status = 204, description = "Updated"), (status = 400, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)),
    security(("authorization" = []), ("session" = []))
)]
pub async fn respond_to_request(
    p: Principal,
    Ext(deps): Ext<SocialDeps>,
    Path(channel): Path<String>,
    ApiJson(body): ApiJson<MessageRequestBody>,
) -> MsgResult<StatusCode> {
    let me = actor(&p)?;
    let state = RequestState::parse(&body.state).ok_or_else(|| {
        invalid(
            "state",
            "ENUM_TYPE_BASE_TYPE_BAD_VALUE",
            "Must be accepted, ignored or spam.",
        )
    })?;
    let cid = channel_id(&channel)?;
    let before = deps.service.request_state(me, cid).await?;
    deps.service.respond_to_request(me, cid, state).await?;
    // A request-state DM was invisible to the recipient; accepting it is the moment
    // the channel appears in their client (Q114).
    if state == RequestState::Accepted
        && matches!(
            before,
            Some(RequestState::Pending | RequestState::Ignored | RequestState::Spam)
        )
    {
        match deps.service.repo().get_dm(cid).await {
            Ok(Some(dm)) => announce(&deps, "CHANNEL_CREATE", &dm, &[me]).await?,
            Ok(None) => {}
            Err(e) => tracing::warn!(error = %e, %cid, "loading DM to announce failed"),
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Add a friend to a group DM. Adding to a 1:1 DM spawns a new group and returns
/// it (200); adding to a group answers 204.
#[utoipa::path(
    put,
    path = "/channels/{channel_id}/recipients/{user_id}",
    params(
        ("channel_id" = String, Path, description = "DM snowflake"),
        ("user_id" = String, Path, description = "User to add")
    ),
    responses(
        (status = 200, body = DmChannelObject),
        (status = 204, description = "Added"),
        (status = 400, body = ErrorBody),
        (status = 403, body = ErrorBody),
        (status = 404, body = ErrorBody)
    ),
    security(("authorization" = []), ("session" = []))
)]
pub async fn add_recipient(
    p: Principal,
    Ext(deps): Ext<SocialDeps>,
    Path((channel, target)): Path<(String, String)>,
) -> MsgResult<axum::response::Response> {
    use axum::response::IntoResponse;
    let me = actor(&p)?;
    let cid = channel_id(&channel)?;
    let target = user_id(&target)?;
    let Some(dm) = deps.service.add_recipients(me, cid, &[target]).await? else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    if dm.id == cid {
        let user = deps.user_object(target).await?;
        let payload = json!({ "channel_id": cid.to_string(), "user": user });
        // Existing members hear about the newcomer; the newcomer gets the channel
        // itself (CHANNEL_CREATE) instead of an add for a channel they cannot see yet.
        let existing: Vec<UserId> = dm
            .recipients
            .iter()
            .copied()
            .filter(|r| *r != target)
            .collect();
        deps.emit(SocialEvent::new("CHANNEL_RECIPIENT_ADD", existing, payload).for_channel(cid))
            .await;
        announce(&deps, "CHANNEL_CREATE", &dm, &[target]).await?;
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    announce(&deps, "CHANNEL_CREATE", &dm, &dm.recipients).await?;
    let users = deps.summaries(dm.recipients.iter().copied()).await?;
    Ok(Json(DmChannelObject::new(&dm, me, &users)).into_response())
}

/// Remove a member from a group DM (owner), or leave it (yourself).
#[utoipa::path(
    delete,
    path = "/channels/{channel_id}/recipients/{user_id}",
    params(
        ("channel_id" = String, Path, description = "Group DM snowflake"),
        ("user_id" = String, Path, description = "User to remove")
    ),
    responses((status = 204, description = "Removed"), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)),
    security(("authorization" = []), ("session" = []))
)]
pub async fn remove_recipient(
    p: Principal,
    Ext(deps): Ext<SocialDeps>,
    Path((channel, target)): Path<(String, String)>,
) -> MsgResult<StatusCode> {
    let me = actor(&p)?;
    let dm = fetch(&deps, me, channel_id(&channel)?).await?;
    remove_member(&deps, me, &dm, user_id(&target)?).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn fetch(deps: &SocialDeps, me: UserId, cid: ChannelId) -> MsgResult<DmChannel> {
    let dm = deps
        .service
        .repo()
        .get_dm(cid)
        .await?
        .ok_or(ErrorCode::UnknownChannel)?;
    if dm.has(me) {
        Ok(dm)
    } else {
        Err(ErrorCode::MissingAccess.into())
    }
}

/// Kick or leave, then tell the removed user, the remaining members and (on an
/// ownership hand-over) the new group state.
async fn remove_member(
    deps: &SocialDeps,
    actor: UserId,
    before: &DmChannel,
    target: UserId,
) -> MsgResult<()> {
    let after = deps
        .service
        .remove_recipient(actor, before.id, target)
        .await?;
    announce(deps, "CHANNEL_DELETE", before, &[target]).await?;
    let Some(after) = after else {
        return Ok(());
    };
    let user = deps.user_object(target).await?;
    let payload = json!({ "channel_id": after.id.to_string(), "user": user });
    deps.emit(
        SocialEvent::new(
            "CHANNEL_RECIPIENT_REMOVE",
            after.recipients.clone(),
            payload,
        )
        .for_channel(after.id),
    )
    .await;
    if after.owner != before.owner {
        announce(deps, "CHANNEL_UPDATE", &after, &after.recipients).await?;
    }
    Ok(())
}

/// The viewer's sensitive-media settings and friends for the message pipeline (D-230).
#[async_trait::async_trait]
impl crate::routes::messages::ViewerSafety for SocialDeps {
    async fn sensitive_view(
        &self,
        viewer: UserId,
    ) -> (
        sr_chat::social::safety::SensitiveMedia,
        std::collections::HashSet<UserId>,
    ) {
        let prefs = match self.service.privacy(viewer).await {
            Ok(p) => p.safety.sensitive_media,
            Err(e) => {
                tracing::warn!(error = %e, "reading sensitive-media settings failed");
                Default::default()
            }
        };
        let friends = match self.service.audience(viewer).await {
            Ok(a) => a.friends.into_iter().collect(),
            Err(e) => {
                tracing::warn!(error = %e, "reading friends failed");
                Default::default()
            }
        };
        (prefs, friends)
    }
}

/// The message path tells recipients about a DM when its first message (or the first
/// after they closed it) reaches them. `acc.channel` carried `last_message_id`.
#[async_trait::async_trait]
impl DmAnnouncer for SocialDeps {
    async fn plan(&self, channel: ChannelId, author: UserId, first_message: bool) -> Vec<UserId> {
        match self
            .service
            .dm_announcees(channel, author, first_message)
            .await
        {
            Ok(users) => users,
            Err(e) => {
                tracing::warn!(error = %e, %channel, "planning DM announcement failed");
                Vec::new()
            }
        }
    }

    async fn announce(&self, channel: ChannelId, users: &[UserId]) {
        let dm = match self.service.repo().get_dm(channel).await {
            Ok(Some(dm)) => dm,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!(error = %e, %channel, "loading DM to announce failed");
                return;
            }
        };
        if let Err(e) = announce(self, "CHANNEL_CREATE", &dm, users).await {
            tracing::warn!(error = ?e, %channel, "announcing DM failed");
        }
    }
}

/// One event per addressed user: the channel object differs by viewer (the viewer
/// is not listed among the recipients).
pub(crate) async fn announce(
    deps: &SocialDeps,
    name: &'static str,
    dm: &DmChannel,
    to: &[UserId],
) -> MsgResult<()> {
    let users = deps.summaries(dm.recipients.iter().copied()).await?;
    for user in to {
        let mut obj = DmChannelObject::new(dm, *user, &users);
        // H-12: a conversation that opens into this recipient's Message Requests says so (and
        // why); the sender's own object never carries either field.
        if deps.service.request_state(*user, dm.id).await? == Some(RequestState::Pending) {
            obj.is_message_request = Some(true);
            obj.sr_request_reason = deps
                .service
                .request_reason(*user, dm.id)
                .await?
                .map(|r| r.as_str().to_owned());
            // D-688: a request that opens with its first message already stored carries it.
            if let Some(g) = deps
                .service
                .request_previews(*user, &[dm.id])
                .await?
                .get(&dm.id)
            {
                obj.sr_request_preview = Some(RequestPreviewObject::new(g));
            }
        }
        let payload: Value = serde_json::to_value(obj).unwrap_or(Value::Null);
        deps.emit(SocialEvent::new(name, vec![*user], payload).for_channel(dm.id))
            .await;
    }
    Ok(())
}

/// SEC-AUD-003: a block in either direction closes a 1:1 DM to writes; a group DM is
/// never closed by a block (Discord keeps both people in it). Fails closed on a read error.
#[async_trait::async_trait]
impl DmSendGate for SocialDeps {
    async fn try_dm_closed(&self, channel: ChannelId, user: UserId) -> Result<bool, String> {
        let repo = self.service.repo();
        let Some(dm) = repo.get_dm(channel).await.map_err(|e| e.to_string())? else {
            return Ok(false);
        };
        if dm.kind != DmKind::Dm {
            return Ok(false);
        }
        let Some(other) = dm.recipients.iter().copied().find(|u| *u != user) else {
            return Ok(false);
        };
        let ok = self.service.can_send_dm(user, other).await;
        ok.map(|ok| !ok).map_err(|e| e.to_string())
    }

    async fn dm_closed(&self, channel: ChannelId, user: UserId) -> bool {
        let dm = match self.service.repo().get_dm(channel).await {
            Ok(Some(dm)) => dm,
            Ok(None) => return false,
            Err(e) => {
                tracing::warn!(error = %e, %channel, "reading DM for the block check failed");
                return true;
            }
        };
        if dm.kind != DmKind::Dm {
            return false;
        }
        let Some(other) = dm.recipients.iter().copied().find(|u| *u != user) else {
            return false;
        };
        match self.service.can_send_dm(user, other).await {
            Ok(ok) => !ok,
            Err(e) => {
                tracing::warn!(error = %e, %channel, "block check failed");
                true
            }
        }
    }
}
