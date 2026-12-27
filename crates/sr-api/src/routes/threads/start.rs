//! Starting threads and forum posts.

use super::deps::ThreadsDeps;
use super::dto::{StartFromMessageBody, StartThreadBody, ThreadResponse};
use crate::routes::guilds::dto::ChannelObject;
use crate::routes::messages::MessagesDeps;
use crate::routes::messages::attachments::{finalize, load_upload};
use crate::routes::messages::error::{ApiJson, MsgResult, invalid, parse_id};
use crate::routes::messages::render::{actor, event_payload, render_one};
use crate::routes::messages::store::Attachment;
use crate::routes::settings::{AutoModGateHandle, AutoModVerdict, MessageCheck, SettingsDeps};
use crate::routes::{Ext, MaybeExt};
use crate::{Principal, openapi::ErrorBody};
use axum::{Json, extract::Path, http::StatusCode};
use sr_chat::repo::UploadState;
use sr_chat::threads::{ForumPost, StartThread, StartedThread};
use sr_chat::{ChannelType, Message, SendMessage, message_flags};
use sr_core::permissions::Permissions;
use sr_core::{AttachmentId, ChannelId, ErrorCode, GuildId, MessageId, UserId};
use sr_events::DomainEvent;

/// The upload slots named by a forum post's starter message: the caller's own, in the forum
/// channel (a slot of another channel is `50035`), not used yet, verified (H-38). Needs
/// `ATTACH_FILES` on the forum.
async fn forum_uploads(
    m: &MessagesDeps,
    user: UserId,
    forum: ChannelId,
    refs: Option<&[crate::routes::messages::model::AttachmentRef]>,
) -> MsgResult<Vec<(Attachment, Option<String>)>> {
    let refs = refs.unwrap_or_default();
    if refs.is_empty() {
        return Ok(Vec::new());
    }
    m.access(user, forum)
        .await?
        .require(Permissions::ATTACH_FILES)?;
    if refs.len() > m.limits.max_attachments {
        return Err(invalid(
            "message.attachments",
            "BASE_TYPE_BAD_LENGTH",
            &format!("Must provide at most {} files.", m.limits.max_attachments),
        ));
    }
    let mut out: Vec<(Attachment, Option<String>)> = Vec::with_capacity(refs.len());
    for r in refs {
        let raw = r
            .uploaded_filename
            .as_deref()
            .and_then(|f| f.split('/').next())
            .or(r.id.as_deref())
            .ok_or_else(|| {
                invalid(
                    "message.attachments",
                    "BASE_TYPE_REQUIRED",
                    "Each attachment needs `id` or `uploaded_filename`.",
                )
            })?;
        let id: AttachmentId = raw
            .parse()
            .map_err(|_| invalid("message.attachments", "BASE_TYPE_BAD_ID", "Unknown upload."))?;
        if out.iter().any(|(a, _)| a.id == id) {
            return Err(invalid(
                "message.attachments",
                "DUPLICATE",
                "Duplicate attachment.",
            ));
        }
        let mut att = load_upload(m, user, forum, id)
            .await
            .map_err(|_| invalid("message.attachments", "BASE_TYPE_BAD_ID", "Unknown upload."))?;
        if att.state == UploadState::Attached {
            return Err(invalid(
                "message.attachments",
                "UPLOAD_USED",
                "This upload is already attached to a message.",
            ));
        }
        finalize(m, &mut att).await?;
        out.push((att, r.description.clone()));
    }
    Ok(out)
}

/// What a new thread publishes (its name and, for a forum post, the first message) is checked before the thread
/// exists, so a refusal leaves nothing behind.
struct Screen {
    gate: Option<std::sync::Arc<AutoModGateHandle>>,
    settings: Option<std::sync::Arc<SettingsDeps>>,
}

impl Screen {
    /// The "may this member post here" check of D-1070 for `parent`, then AutoMod on every text. Answers the
    /// verdicts whose alerts go out once something is stored.
    async fn check(
        &self,
        m: &MessagesDeps,
        user: UserId,
        parent: ChannelId,
        texts: &[&str],
    ) -> MsgResult<Vec<(GuildId, AutoModVerdict)>> {
        let acc = m.access(user, parent).await?;
        acc.require_view()?;
        m.may_post(&acc, user).await?;
        let mut verdicts = Vec::new();
        let (Some(gate), Some(guild)) = (&self.gate, acc.channel.guild_id) else {
            return Ok(verdicts);
        };
        for text in texts.iter().filter(|t| !t.is_empty()) {
            let check = MessageCheck {
                guild,
                channel: parent,
                author: user,
                content: (*text).to_owned(),
                ..MessageCheck::default()
            };
            if let Some(v) = m
                .screen_automod(gate.0.as_ref(), self.settings.as_deref(), &check)
                .await?
            {
                verdicts.push((guild, v));
            }
        }
        Ok(verdicts)
    }

    async fn alert(
        &self,
        m: &MessagesDeps,
        verdicts: &[(GuildId, AutoModVerdict)],
        message: Option<MessageId>,
    ) {
        for (guild, v) in verdicts {
            m.publish_automod_alerts(self.settings.as_deref(), *guild, v, message)
                .await;
        }
    }
}

/// Announce a stored system message as `MESSAGE_CREATE`.
async fn announce_message(m: &MessagesDeps, msg: &Message) -> MsgResult<()> {
    let data = event_payload(m, msg).await?;
    m.publish(DomainEvent::MessageSent {
        guild: msg.guild_id,
        channel: msg.channel_id,
        message_id: msg.id.get(),
        author: msg.author_id,
        data,
    })
    .await;
    Ok(())
}

/// `THREAD_CREATE`, the creator's own membership, then the system messages.
pub async fn announce_started(
    t: &ThreadsDeps,
    m: &MessagesDeps,
    s: &StartedThread,
) -> MsgResult<()> {
    t.publish_created(&s.view.channel).await;
    if let Some(member) = &s.view.member {
        t.publish_self_member(&s.view.channel, member).await;
    }
    for msg in &s.messages {
        announce_message(m, msg).await?;
    }
    Ok(())
}

/// Start a thread from a message. The thread's id is the message's id; a message can
/// have one thread. Needs `CREATE_PUBLIC_THREADS`.
#[utoipa::path(
    post,
    path = "/channels/{channel_id}/messages/{message_id}/threads",
    params(
        ("channel_id" = String, Path, description = "Parent channel snowflake"),
        ("message_id" = String, Path, description = "Message snowflake"),
    ),
    request_body = StartFromMessageBody,
    responses(
        (status = 201, body = ThreadResponse),
        (status = 400, body = ErrorBody),
        (status = 403, body = ErrorBody),
        (status = 404, body = ErrorBody),
    ),
    security(("authorization" = []), ("session" = []))
)]
pub async fn start_from_message(
    p: Principal,
    Ext(t): Ext<ThreadsDeps>,
    Ext(m): Ext<MessagesDeps>,
    MaybeExt(gate): MaybeExt<AutoModGateHandle>,
    MaybeExt(settings): MaybeExt<SettingsDeps>,
    Path((channel_id, message_id)): Path<(String, String)>,
    ApiJson(body): ApiJson<StartFromMessageBody>,
) -> MsgResult<(StatusCode, Json<ThreadResponse>)> {
    let user = actor(&p);
    let parent: ChannelId = parse_id(&channel_id, ErrorCode::UnknownChannel)?;
    let mid: MessageId = parse_id(&message_id, ErrorCode::UnknownMessage)?;
    let screen = Screen { gate, settings };
    let verdicts = screen.check(&m, user, parent, &[&body.name]).await?;
    let started = t
        .ops
        .start_from_message(
            user,
            parent,
            mid,
            StartThread {
                name: body.name,
                auto_archive_duration: body.auto_archive_duration,
                rate_limit_per_user: body.rate_limit_per_user,
                ..StartThread::default()
            },
        )
        .await?;
    announce_started(&t, &m, &started).await?;
    screen
        .alert(&m, &verdicts, started.messages.first().map(|msg| msg.id))
        .await;
    let channel =
        ChannelObject::new(&started.view.channel, &[]).with_member(started.view.member.as_ref());
    Ok((
        StatusCode::CREATED,
        Json(ThreadResponse {
            channel,
            message: None,
        }),
    ))
}

fn thread_type(code: Option<i16>) -> MsgResult<Option<ChannelType>> {
    match code {
        None => Ok(None),
        Some(c) => match ChannelType::from_code(c) {
            Some(k) if k.is_thread() => Ok(Some(k)),
            _ => Err(invalid(
                "type",
                "ENUM_TYPE_INVALID",
                "Must be 10, 11 or 12.",
            )),
        },
    }
}

/// Start a thread without a message, or a post in a forum or media channel (then
/// `message` is required and becomes the first message).
#[utoipa::path(
    post,
    path = "/channels/{channel_id}/threads",
    params(("channel_id" = String, Path, description = "Parent channel snowflake")),
    request_body = StartThreadBody,
    responses(
        (status = 201, body = ThreadResponse),
        (status = 400, body = ErrorBody),
        (status = 403, body = ErrorBody),
        (status = 404, body = ErrorBody),
    ),
    security(("authorization" = []), ("session" = []))
)]
pub async fn start_thread(
    p: Principal,
    Ext(t): Ext<ThreadsDeps>,
    Ext(m): Ext<MessagesDeps>,
    MaybeExt(gate): MaybeExt<AutoModGateHandle>,
    MaybeExt(settings): MaybeExt<SettingsDeps>,
    Path(channel_id): Path<String>,
    ApiJson(body): ApiJson<StartThreadBody>,
) -> MsgResult<(StatusCode, Json<ThreadResponse>)> {
    let user = actor(&p);
    let parent: ChannelId = parse_id(&channel_id, ErrorCode::UnknownChannel)?;
    let kind = thread_type(body.kind)?;
    let parent_kind = t
        .ops
        .kind_of(parent)
        .await?
        .ok_or(ErrorCode::UnknownChannel)?;
    let screen = Screen { gate, settings };

    if !parent_kind.is_forum_like() {
        let verdicts = screen.check(&m, user, parent, &[&body.name]).await?;
        let started = t
            .ops
            .start_standalone(
                user,
                parent,
                StartThread {
                    name: body.name,
                    auto_archive_duration: body.auto_archive_duration,
                    rate_limit_per_user: body.rate_limit_per_user,
                    kind,
                    invitable: body.invitable,
                },
            )
            .await?;
        announce_started(&t, &m, &started).await?;
        screen
            .alert(&m, &verdicts, started.messages.first().map(|msg| msg.id))
            .await;
        let channel = ChannelObject::new(&started.view.channel, &[])
            .with_member(started.view.member.as_ref());
        return Ok((
            StatusCode::CREATED,
            Json(ThreadResponse {
                channel,
                message: None,
            }),
        ));
    }

    // Forum and media posts: a thread whose first message is the starter.
    let msg_body = body.message.ok_or_else(|| {
        invalid(
            "message",
            "BASE_TYPE_REQUIRED",
            "A forum post needs a message.",
        )
    })?;
    // Files for the starter message are the caller's own upload slots of the forum channel
    // (H-38); they are checked before the thread exists, so a bad slot leaves nothing behind.
    let uploads = forum_uploads(&m, user, parent, msg_body.attachments.as_deref()).await?;
    if msg_body.poll.is_some() || msg_body.sticker_ids.as_ref().is_some_and(|s| !s.is_empty()) {
        return Err(invalid(
            "message",
            "NOT_SUPPORTED",
            "Polls and stickers are not available yet.",
        ));
    }
    // D-376, P26-EXP-1: the starter is a message the caller writes, so other servers' emoji they
    // may not use become `:name:` text as in create_message. Checked on the forum (the thread does
    // not exist yet, so a repo error leaves no thread behind) and only when the content carries a
    // custom emoji token.
    let mut content = msg_body.content.unwrap_or_default();
    if !crate::routes::messages::rich_model::custom_emoji_ids(&content).is_empty() {
        let acc = m.access(user, parent).await?;
        content = crate::routes::messages::rich_create::gate_external_emoji(
            &m,
            user,
            acc.channel.guild_id,
            acc.perms,
            content,
        )
        .await?;
    }
    let verdicts = screen
        .check(&m, user, parent, &[&body.name, &content])
        .await?;
    let mut tags = Vec::new();
    for (n, raw) in body.applied_tags.iter().flatten().enumerate() {
        tags.push(raw.parse::<u64>().map_err(|_| {
            invalid(
                &format!("applied_tags.{n}"),
                "SNOWFLAKE_TYPE_INVALID",
                "Value is not snowflake.",
            )
        })?);
    }
    let view = t
        .ops
        .start_forum_post(
            user,
            parent,
            ForumPost {
                name: body.name,
                auto_archive_duration: body.auto_archive_duration,
                rate_limit_per_user: body.rate_limit_per_user,
                applied_tags: tags,
            },
        )
        .await?;
    let tid = view.channel.id;
    let mut flags = msg_body.flags.unwrap_or(0);
    if msg_body.tts == Some(true) {
        flags |= message_flags::TTS;
    }
    let req = SendMessage {
        content,
        embeds: msg_body.embeds.unwrap_or_default(),
        components: msg_body.components.unwrap_or_default(),
        attachment_ids: uploads.iter().map(|(a, _)| a.id).collect(),
        flags,
        ..SendMessage::default()
    };
    let msg = match m.send(user, tid, req).await {
        Ok(msg) => msg,
        Err(e) => {
            // The post never became visible: remove it again.
            if let Err(d) = t.ops.discard(tid).await {
                tracing::warn!(error = %d, "discarding a failed forum post failed");
            }
            return Err(e.into());
        }
    };
    // The slots now belong to the starter message.
    for (mut att, description) in uploads {
        att.state = UploadState::Attached;
        att.message_id = Some(msg.id);
        if description.is_some() {
            att.description = description;
        }
        m.store.update_attachment(&att).await?;
    }
    let fresh = t.ops.view(user, tid).await?;
    t.publish_created(&fresh.channel).await;
    if let Some(member) = &fresh.member {
        t.publish_self_member(&fresh.channel, member).await;
    }
    announce_message(&m, &msg).await?;
    screen.alert(&m, &verdicts, Some(msg.id)).await;
    let message = render_one(&m, user, &msg).await?;
    Ok((
        StatusCode::CREATED,
        Json(ThreadResponse {
            channel: ChannelObject::new(&fresh.channel, &[]).with_member(fresh.member.as_ref()),
            message: Some(message),
        }),
    ))
}
