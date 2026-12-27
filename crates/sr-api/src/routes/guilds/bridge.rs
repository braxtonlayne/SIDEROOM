//! The Discord bridge routes (BRG-COR-001, module `bridge.enabled`, migration 1720; D-381).
//!
//! Two classes of caller, both session-only (a bot never configures the bridge):
//!
//! * **`guild_owner`** (the server owner alone, `MANAGE_GUILD` and `ADMINISTRATOR` are 403, with the same
//!   second-factor step as the other owner-only server actions): `PUT|DELETE /guilds/{id}/bridge/token`, the
//!   list of Discord webhooks a teardown could not delete, and (through the one feature-toggle handler, on the
//!   module's `owner_only` property) switching the module on or off.
//! * **`bridge_admin`** (`MANAGE_GUILD`, once the owner switched the module on): the status, the Discord
//!   channels the bot sees, the channel maps and the test. They answer 404 while the module is off.
//!
//! The operator's switch `platform.bridge` off refuses every route here with 403 `SR_FEATURE_DISABLED`. No
//! route returns, accepts in a query, or logs a token: the bot token arrives once in the body of the `PUT`.

use crate::auth::SessionOnly;
use crate::error::ApiResult;
use crate::openapi::ErrorBody;
use crate::routes::guilds::bridge_sync::{WholeServerSwitch, whole_server_allowed};
use crate::routes::guilds::safety::MfaGate;
use crate::routes::messages::error::ApiJson;
use crate::routes::settings::deps::{GuildAccess, SettingsDeps, actor, id, invalid};
use crate::routes::{Ext, MaybeExt};
use crate::{HttpError, state::AppState};
use axum::{
    Json, Router,
    extract::Path,
    http::StatusCode,
    routing::{get, post, put},
};
use serde::{Deserialize, Serialize};
use sr_bridge::{BridgeError, BridgeService, Direction, TeardownReason};
use sr_chat::perms::channel_permissions;
use sr_core::permissions::Permissions;
use sr_core::{ApiError, ChannelId, ErrorCode, GuildId, UserId};
use utoipa::ToSchema;

/// The permissions the invite link asks for: view channels, send messages, read history, add reactions and
/// manage webhooks (the bridge's own webhooks, nothing else).
const INVITE_PERMISSIONS: u64 = 536_939_584;

/// The routes, relative to the API prefix.
pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/guilds/{guild_id}/bridge/token",
            put(put_token).delete(delete_token),
        )
        .route("/guilds/{guild_id}/bridge/leftovers", get(leftovers))
        .route("/guilds/{guild_id}/bridge/status", get(status))
        .route(
            "/guilds/{guild_id}/bridge/discord-channels",
            get(discord_channels),
        )
        .route(
            "/guilds/{guild_id}/bridge/maps",
            get(list_maps).post(create_map),
        )
        .route(
            "/guilds/{guild_id}/bridge/maps/{map_id}",
            axum::routing::patch(patch_map).delete(delete_map),
        )
        .route(
            "/guilds/{guild_id}/bridge/maps/{map_id}/test",
            post(test_map),
        )
}

// ---- wire types ------------------------------------------------------------------------------------

/// The connected bot and the Discord server it works in. The token is never part of it.
#[derive(Debug, Serialize, ToSchema)]
pub struct BridgeObject {
    /// The Discord server's snowflake.
    pub discord_guild_id: String,
    /// The Discord server's name.
    pub discord_guild_name: String,
    /// The bot's Discord user id (also its application id).
    pub bot_user_id: String,
    /// The bot's name.
    pub bot_name: String,
    /// 'selective' (only the mapped channels).
    pub mode: String,
    /// `connecting`, `connected`, `disconnected` or `token_invalid`.
    pub status: String,
    /// The gateway intents Discord granted (the privileged `MESSAGE_CONTENT` intent is bit 15).
    pub intents_granted: i64,
    /// Who connected it.
    pub created_by: String,
    /// When, unix ms.
    pub created_at: i64,
    /// A link that adds the bot to a Discord server with the permissions the bridge needs.
    pub invite_url: String,
}

/// One channel map with the numbers beside it.
#[derive(Debug, Serialize, ToSchema)]
pub struct MapObject {
    pub id: String,
    /// The SIDE ROOM channel.
    pub channel_id: String,
    /// The Discord channel.
    pub discord_channel_id: String,
    pub discord_channel_name: String,
    /// `both`, `to_discord` or `from_discord`.
    pub direction: String,
    /// The bridge holds a Discord webhook for posting here.
    pub has_webhook: bool,
    /// Posts waiting for their turn under Discord's rate limits.
    pub queued: i64,
    /// Posts that failed for good.
    pub dead: i64,
    /// Another server on this instance also bridges this Discord channel. Never says which.
    pub shared_on_instance: bool,
    pub created_at: i64,
}

/// A Discord webhook that could not be removed from Discord.
#[derive(Debug, Serialize, ToSchema)]
pub struct LeftoverObject {
    /// The webhook's id: remove it from Discord's Integrations page by hand.
    pub webhook_id: String,
    pub discord_channel_id: String,
}

/// A Discord message the bridge owes a deletion to an account erasure for and could not delete.
#[derive(Debug, Serialize, ToSchema)]
pub struct ErasureLeftoverObject {
    pub discord_channel_id: String,
    pub discord_message_id: String,
}

/// What the bridge screen shows (to everyone with Manage Server once the module is on, D-634).
#[derive(Debug, Serialize, ToSchema)]
pub struct BridgeStatusObject {
    /// The operator's switch.
    pub platform_on: bool,
    /// The server's module.
    pub module_on: bool,
    /// A bot token is held.
    pub connected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bridge: Option<BridgeObject>,
    pub maps: Vec<MapObject>,
    /// Posts waiting.
    pub queued: i64,
    /// Posts that failed for good (the dead-letter counter).
    pub dead_letters: i64,
    pub leftovers: Vec<LeftoverObject>,
    /// Discord deletions owed to an account erasure that could not be done yet (retried daily): delete the copies on
    /// Discord by hand. Where the copy is, never who wrote it.
    pub erasure_leftovers: Vec<ErasureLeftoverObject>,
    /// The operator allows whole-server mirroring (`bridge.allow_whole_server`, D-1096). While `false` the web
    /// shows no mode card and the server refuses the mode.
    pub whole_server_available: bool,
    /// The viewer is the server owner (may paste and revoke the token and switch the module off).
    pub is_owner: bool,
}

/// Body of `PUT /guilds/{id}/bridge/token`.
#[derive(Deserialize, ToSchema)]
pub struct TokenBody {
    /// The bot token of the owner's own Discord application. Sealed on arrival, shown nowhere.
    pub token: String,
    /// The Discord server to bridge, when the bot is in several.
    #[serde(default)]
    pub discord_guild_id: Option<String>,
    /// 'selective' (default). 'whole_guild' is reserved for a later wave and refused with a 400.
    #[serde(default)]
    pub mode: Option<String>,
}

impl std::fmt::Debug for TokenBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenBody")
            .field("token", &"<redacted>")
            .field("discord_guild_id", &self.discord_guild_id)
            .field("mode", &self.mode)
            .finish()
    }
}

/// What a teardown did.
#[derive(Debug, Serialize, ToSchema)]
pub struct TeardownObject {
    pub maps_removed: i64,
    pub webhooks_deleted: i64,
    /// Webhooks still on Discord, to remove by hand.
    pub leftovers: Vec<LeftoverObject>,
}

/// The Discord webhooks a teardown could not delete.
#[derive(Debug, Serialize, ToSchema)]
pub struct LeftoverList {
    pub leftovers: Vec<LeftoverObject>,
}

/// A Discord channel the bot sees.
#[derive(Debug, Serialize, ToSchema)]
pub struct DiscordChannelObject {
    pub id: String,
    pub name: String,
}

/// Body of `POST /guilds/{id}/bridge/maps`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateMapBody {
    /// The SIDE ROOM channel (a text or announcement channel of this server).
    pub channel_id: String,
    /// The Discord channel.
    pub discord_channel_id: String,
    /// `both` (default), `to_discord` or `from_discord`.
    #[serde(default)]
    pub direction: Option<String>,
}

/// Body of `PATCH /guilds/{id}/bridge/maps/{map}`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct PatchMapBody {
    /// `both`, `to_discord` or `from_discord`.
    pub direction: String,
}

// ---- helpers ---------------------------------------------------------------------------------------

fn s(v: i64) -> String {
    v.to_string()
}

pub(super) fn map_err(e: BridgeError) -> HttpError {
    match e {
        BridgeError::NotFound(what) => {
            ApiError::with_message(ErrorCode::SrNotFound, format!("Unknown {what}")).into()
        }
        BridgeError::Invalid(m) => {
            let (field, msg) = m.split_once(": ").unwrap_or(("bridge", m.as_str()));
            invalid(field, "BRIDGE_INVALID", msg)
        }
        BridgeError::BadToken(m) => invalid("token", "BRIDGE_BAD_TOKEN", &m),
        BridgeError::Conflict(m) => ApiError::with_message(ErrorCode::SrConflict, m).into(),
        BridgeError::PlanStale => ApiError::with_message(
            ErrorCode::SrConflict,
            "BRIDGE_PLAN_STALE: the plan no longer matches either server. Build a new plan.",
        )
        .into(),
        BridgeError::Discord(m) => {
            // Discord's answer is the owner's business, but never a token: the client already redacts.
            tracing::warn!(error = %m, "discord bridge: Discord refused or failed");
            ApiError::with_message(
                ErrorCode::SrConflict,
                "Discord did not accept the request. Check the bot's permissions in the Discord server and try again.",
            )
            .into()
        }
        BridgeError::Seal | BridgeError::Storage(_) => {
            tracing::error!(error = %e, "discord bridge failure");
            ErrorCode::SrInternal.into()
        }
    }
}

fn bridge_object(b: &sr_bridge::Bridge) -> BridgeObject {
    BridgeObject {
        discord_guild_id: s(b.discord_guild_id),
        discord_guild_name: b.discord_guild_name.clone(),
        bot_user_id: s(b.bot_user_id),
        bot_name: b.bot_name.clone(),
        mode: b.mode.clone(),
        status: b.status.as_str().to_owned(),
        intents_granted: b.intents_granted,
        created_by: s(b.created_by),
        created_at: b.created_at_ms,
        invite_url: format!(
            "https://discord.com/oauth2/authorize?client_id={}&scope=bot&permissions={INVITE_PERMISSIONS}",
            b.bot_user_id
        ),
    }
}

fn map_object(m: &sr_bridge::MapView) -> MapObject {
    MapObject {
        id: s(m.map.id),
        channel_id: s(m.map.channel_id),
        discord_channel_id: s(m.map.discord_channel_id),
        discord_channel_name: m.map.discord_channel_name.clone(),
        direction: m.map.direction.as_str().to_owned(),
        has_webhook: m.map.discord_webhook_id.is_some(),
        queued: m.queued,
        dead: m.dead,
        shared_on_instance: m.shared_on_instance,
        created_at: m.map.created_at_ms,
    }
}

fn leftover_objects(l: &[sr_bridge::Leftover]) -> Vec<LeftoverObject> {
    l.iter()
        .map(|x| LeftoverObject {
            webhook_id: s(x.webhook_id),
            discord_channel_id: s(x.discord_channel_id),
        })
        .collect()
}

fn direction(raw: &str) -> ApiResult<Direction> {
    Direction::parse(raw).ok_or_else(|| {
        invalid(
            "direction",
            "ENUM_TYPE_INVALID",
            "Direction must be both, to_discord or from_discord.",
        )
    })
}

/// Who may call and in which state of the switches.
pub(super) struct Caller {
    pub(super) gid: i64,
    pub(super) user: i64,
    pub(super) acc: GuildAccess,
}

/// Resolve the session, the server and its access; no switch is checked yet.
pub(super) async fn who(
    p: &crate::Principal,
    deps: &SettingsDeps,
    guild_id: &str,
) -> ApiResult<(GuildId, UserId, GuildAccess)> {
    let user = actor(p)?;
    let gid: GuildId = id("guild_id", guild_id)?;
    let acc = deps.guild_access(user, gid).await?;
    Ok((gid, user, acc))
}

pub(super) fn raw(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

/// The operator's switch and the server's module, in that order: 403 `SR_FEATURE_DISABLED`, then 404.
pub(super) async fn switches(bridge: &BridgeService, gid: i64) -> ApiResult<()> {
    if !bridge.platform_on().await.map_err(map_err)? {
        return Err(ApiError::with_message(
            ErrorCode::SrFeatureDisabled,
            "The Discord bridge is switched off on this installation.",
        )
        .into());
    }
    if !bridge.module_on(gid).await.map_err(map_err)? {
        return Err(ApiError::with_message(
            ErrorCode::SrNotFound,
            "The Discord bridge is not switched on for this server.",
        )
        .into());
    }
    Ok(())
}

/// A `MANAGE_GUILD` manager of a server whose bridge is on (class `bridge_admin`).
pub(super) async fn bridge_admin(
    p: &crate::Principal,
    deps: &SettingsDeps,
    bridge: &BridgeService,
    guild_id: &str,
) -> ApiResult<Caller> {
    let (gid, user, acc) = who(p, deps, guild_id).await?;
    if !acc.perms.has(Permissions::MANAGE_GUILD) {
        return Err(ErrorCode::MissingPermissions.into());
    }
    let (g, u) = (raw(gid.get()), raw(user.get()));
    switches(bridge, g).await?;
    Ok(Caller {
        gid: g,
        user: u,
        acc,
    })
}

/// The server owner alone, with the second-factor step of the server (class `guild_owner`). `ADMINISTRATOR` and
/// `MANAGE_GUILD` do not make an owner.
pub(super) async fn guild_owner(
    p: &crate::Principal,
    gate: &MfaGate,
    deps: &SettingsDeps,
    guild_id: &str,
) -> ApiResult<Caller> {
    let (gid, user, acc) = who(p, deps, guild_id).await?;
    if acc.guild.owner_id != user {
        return Err(ErrorCode::MissingPermissions.into());
    }
    gate.check_level(user, acc.guild.mfa_level).await?;
    Ok(Caller {
        gid: raw(gid.get()),
        user: raw(user.get()),
        acc,
    })
}

/// Manage Server does not open a channel its holder cannot view: mapping it, or turning an existing map
/// around, would carry its messages out to Discord (P3ACCOUNT-2). A channel that is not this server's is left
/// to the service, which refuses it.
async fn require_channel_view(
    deps: &SettingsDeps,
    acc: &GuildAccess,
    channel: i64,
) -> ApiResult<()> {
    let Ok(raw) = u64::try_from(channel) else {
        return Ok(());
    };
    if raw == 0 {
        return Ok(());
    }
    let channel = ChannelId::new(raw);
    let found = deps.chat.get_channel(channel).await.map_err(chat_failed)?;
    if found.is_none_or(|c| c.guild_id != Some(acc.guild.id)) {
        return Ok(());
    }
    let overwrites = deps
        .chat
        .get_overwrites(channel)
        .await
        .map_err(chat_failed)?;
    let perms = channel_permissions(
        &acc.guild,
        &acc.member,
        &acc.roles,
        &overwrites,
        deps.now_ms(),
    );
    if !perms.has(Permissions::VIEW_CHANNEL) {
        return Err(ErrorCode::MissingAccess.into());
    }
    Ok(())
}

fn chat_failed(e: sr_chat::RepoError) -> HttpError {
    tracing::error!(error = %e.0, "discord bridge: could not read the channel");
    ErrorCode::SrInternal.into()
}

// ---- owner: the token ------------------------------------------------------------------------------

/// Connect the owner's own Discord bot (`PUT`, owner only). The token is validated as a bot token with Discord,
/// sealed, and never shown again; pasting another token of the same bot replaces it.
#[utoipa::path(
    put,
    path = "/guilds/{guild_id}/bridge/token",
    params(("guild_id" = String, Path, description = "Guild snowflake")),
    request_body = TokenBody,
    responses((status = 200, body = BridgeObject), (status = 400, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody), (status = 409, body = ErrorBody)),
    security(("session" = []))
)]
pub async fn put_token(
    SessionOnly(p): SessionOnly,
    gate: MfaGate,
    Ext(deps): Ext<SettingsDeps>,
    Ext(bridge): Ext<BridgeService>,
    Path(guild_id): Path<String>,
    ApiJson(body): ApiJson<TokenBody>,
) -> ApiResult<Json<BridgeObject>> {
    let c = guild_owner(&p, &gate, &deps, &guild_id).await?;
    switches(&bridge, c.gid).await?;
    match body.mode.as_deref() {
        None | Some("selective") => {}
        Some("whole_guild") => {
            return Err(invalid(
                "mode",
                "BRIDGE_MODE_UNAVAILABLE",
                "Whole-server mirroring is not available yet. Only selective bridging (the channels you map) is supported.",
            ));
        }
        Some(_) => {
            return Err(invalid(
                "mode",
                "ENUM_TYPE_INVALID",
                "Mode must be selective.",
            ));
        }
    }
    let pick = match body.discord_guild_id.as_deref() {
        Some(raw) => Some(id::<i64>("discord_guild_id", raw)?),
        None => None,
    };
    let b = bridge
        .connect(c.gid, c.user, &body.token, pick)
        .await
        .map_err(map_err)?;
    Ok(Json(bridge_object(&b)))
}

/// Revoke the token (`DELETE`, owner only): the bridge is torn down (the webhooks it created are deleted on
/// Discord, the maps and the token go) and the module stays on, ready for a new token.
#[utoipa::path(
    delete,
    path = "/guilds/{guild_id}/bridge/token",
    params(("guild_id" = String, Path, description = "Guild snowflake")),
    responses((status = 200, body = TeardownObject), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)),
    security(("session" = []))
)]
pub async fn delete_token(
    SessionOnly(p): SessionOnly,
    gate: MfaGate,
    Ext(deps): Ext<SettingsDeps>,
    Ext(bridge): Ext<BridgeService>,
    Path(guild_id): Path<String>,
) -> ApiResult<Json<TeardownObject>> {
    let c = guild_owner(&p, &gate, &deps, &guild_id).await?;
    switches(&bridge, c.gid).await?;
    let r = bridge
        .teardown(c.gid, c.user, TeardownReason::Owner)
        .await
        .map_err(map_err)?;
    Ok(Json(TeardownObject {
        maps_removed: r.maps_removed,
        webhooks_deleted: r.webhooks_deleted,
        leftovers: leftover_objects(&r.leftovers),
    }))
}

/// The Discord webhooks a teardown could not delete (owner only; readable after the module was switched off, so
/// the dialog can name them).
#[utoipa::path(
    get,
    path = "/guilds/{guild_id}/bridge/leftovers",
    params(("guild_id" = String, Path, description = "Guild snowflake")),
    responses((status = 200, body = LeftoverList), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)),
    security(("session" = []))
)]
pub async fn leftovers(
    SessionOnly(p): SessionOnly,
    gate: MfaGate,
    Ext(deps): Ext<SettingsDeps>,
    Ext(bridge): Ext<BridgeService>,
    Path(guild_id): Path<String>,
) -> ApiResult<Json<LeftoverList>> {
    let c = guild_owner(&p, &gate, &deps, &guild_id).await?;
    if !bridge.platform_on().await.map_err(map_err)? {
        return Err(ApiError::with_message(
            ErrorCode::SrFeatureDisabled,
            "The Discord bridge is switched off on this installation.",
        )
        .into());
    }
    let l = bridge.leftovers(c.gid).await.map_err(map_err)?;
    Ok(Json(LeftoverList {
        leftovers: leftover_objects(&l),
    }))
}

// ---- managers: status and maps ---------------------------------------------------------------------

/// The bridge of this server (`MANAGE_GUILD`; 404 while the module is off).
#[utoipa::path(
    get,
    path = "/guilds/{guild_id}/bridge/status",
    params(("guild_id" = String, Path, description = "Guild snowflake")),
    responses((status = 200, body = BridgeStatusObject), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)),
    security(("session" = []))
)]
pub async fn status(
    SessionOnly(p): SessionOnly,
    Ext(deps): Ext<SettingsDeps>,
    Ext(bridge): Ext<BridgeService>,
    MaybeExt(switch): MaybeExt<WholeServerSwitch>,
    Path(guild_id): Path<String>,
) -> ApiResult<Json<BridgeStatusObject>> {
    let c = bridge_admin(&p, &deps, &bridge, &guild_id).await?;
    let r = bridge.status(c.gid).await.map_err(map_err)?;
    Ok(Json(BridgeStatusObject {
        platform_on: r.platform_on,
        module_on: r.module_on,
        connected: r.connected,
        bridge: r.bridge.as_ref().map(bridge_object),
        maps: r.maps.iter().map(map_object).collect(),
        queued: r.queued,
        dead_letters: r.dead_letters,
        leftovers: leftover_objects(&r.leftovers),
        erasure_leftovers: r
            .erasure_leftovers
            .iter()
            .map(|x| ErasureLeftoverObject {
                discord_channel_id: s(x.discord_channel_id),
                discord_message_id: s(x.discord_message_id),
            })
            .collect(),
        whole_server_available: whole_server_allowed(switch.as_deref()),
        is_owner: c.acc.guild.owner_id == UserId::new(u64::try_from(c.user).unwrap_or(0)),
    }))
}

/// The text channels the bot sees in the connected Discord server (`MANAGE_GUILD`).
#[utoipa::path(
    get,
    path = "/guilds/{guild_id}/bridge/discord-channels",
    params(("guild_id" = String, Path, description = "Guild snowflake")),
    responses((status = 200, body = Vec<DiscordChannelObject>), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody), (status = 409, body = ErrorBody)),
    security(("session" = []))
)]
pub async fn discord_channels(
    SessionOnly(p): SessionOnly,
    Ext(deps): Ext<SettingsDeps>,
    Ext(bridge): Ext<BridgeService>,
    Path(guild_id): Path<String>,
) -> ApiResult<Json<Vec<DiscordChannelObject>>> {
    let c = bridge_admin(&p, &deps, &bridge, &guild_id).await?;
    let list = bridge.discord_channels(c.gid).await.map_err(map_err)?;
    Ok(Json(
        list.into_iter()
            .map(|d| DiscordChannelObject {
                id: s(d.id),
                name: d.name,
            })
            .collect(),
    ))
}

/// The channel maps (`MANAGE_GUILD`).
#[utoipa::path(
    get,
    path = "/guilds/{guild_id}/bridge/maps",
    params(("guild_id" = String, Path, description = "Guild snowflake")),
    responses((status = 200, body = Vec<MapObject>), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)),
    security(("session" = []))
)]
pub async fn list_maps(
    SessionOnly(p): SessionOnly,
    Ext(deps): Ext<SettingsDeps>,
    Ext(bridge): Ext<BridgeService>,
    Path(guild_id): Path<String>,
) -> ApiResult<Json<Vec<MapObject>>> {
    let c = bridge_admin(&p, &deps, &bridge, &guild_id).await?;
    let r = bridge.status(c.gid).await.map_err(map_err)?;
    Ok(Json(r.maps.iter().map(map_object).collect()))
}

/// Map a SIDE ROOM channel to a Discord channel (`MANAGE_GUILD`). Direct messages and anything that is not a
/// text or announcement channel are refused: end-to-end encrypted conversations are never bridged.
#[utoipa::path(
    post,
    path = "/guilds/{guild_id}/bridge/maps",
    params(("guild_id" = String, Path, description = "Guild snowflake")),
    request_body = CreateMapBody,
    responses((status = 201, body = MapObject), (status = 400, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody), (status = 409, body = ErrorBody)),
    security(("session" = []))
)]
pub async fn create_map(
    SessionOnly(p): SessionOnly,
    Ext(deps): Ext<SettingsDeps>,
    Ext(bridge): Ext<BridgeService>,
    Path(guild_id): Path<String>,
    ApiJson(body): ApiJson<CreateMapBody>,
) -> ApiResult<(StatusCode, Json<MapObject>)> {
    let c = bridge_admin(&p, &deps, &bridge, &guild_id).await?;
    let channel: i64 = id("channel_id", &body.channel_id)?;
    let discord_channel: i64 = id("discord_channel_id", &body.discord_channel_id)?;
    let dir = match body.direction.as_deref() {
        Some(d) => direction(d)?,
        None => Direction::Both,
    };
    require_channel_view(&deps, &c.acc, channel).await?;
    let m = bridge
        .create_map(c.gid, c.user, channel, discord_channel, dir)
        .await
        .map_err(map_err)?;
    Ok((
        StatusCode::CREATED,
        Json(map_object(&sr_bridge::MapView {
            map: m,
            queued: 0,
            dead: 0,
            // D-609 refused the create when another server held the channel.
            shared_on_instance: false,
        })),
    ))
}

/// Change the direction of a map (`MANAGE_GUILD`).
#[utoipa::path(
    patch,
    path = "/guilds/{guild_id}/bridge/maps/{map_id}",
    params(("guild_id" = String, Path, description = "Guild snowflake"), ("map_id" = String, Path, description = "Map snowflake")),
    request_body = PatchMapBody,
    responses((status = 200, body = MapObject), (status = 400, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)),
    security(("session" = []))
)]
pub async fn patch_map(
    SessionOnly(p): SessionOnly,
    Ext(deps): Ext<SettingsDeps>,
    Ext(bridge): Ext<BridgeService>,
    Path((guild_id, map_id)): Path<(String, String)>,
    ApiJson(body): ApiJson<PatchMapBody>,
) -> ApiResult<Json<MapObject>> {
    let c = bridge_admin(&p, &deps, &bridge, &guild_id).await?;
    let map_id: i64 = id("map_id", &map_id)?;
    let dir = direction(&body.direction)?;
    let status = bridge.status(c.gid).await.map_err(map_err)?;
    if let Some(v) = status.maps.iter().find(|v| v.map.id == map_id) {
        require_channel_view(&deps, &c.acc, v.map.channel_id).await?;
    }
    let m = bridge
        .update_map(c.gid, map_id, dir)
        .await
        .map_err(map_err)?;
    let view = bridge
        .status(c.gid)
        .await
        .map_err(map_err)?
        .maps
        .into_iter()
        .find(|v| v.map.id == m.id)
        .ok_or_else(|| HttpError::from(ErrorCode::SrNotFound))?;
    Ok(Json(map_object(&view)))
}

/// Remove a map (`MANAGE_GUILD`): its webhook is deleted on Discord and the channel is told.
#[utoipa::path(
    delete,
    path = "/guilds/{guild_id}/bridge/maps/{map_id}",
    params(("guild_id" = String, Path, description = "Guild snowflake"), ("map_id" = String, Path, description = "Map snowflake")),
    responses((status = 204), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)),
    security(("session" = []))
)]
pub async fn delete_map(
    SessionOnly(p): SessionOnly,
    Ext(deps): Ext<SettingsDeps>,
    Ext(bridge): Ext<BridgeService>,
    Path((guild_id, map_id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let c = bridge_admin(&p, &deps, &bridge, &guild_id).await?;
    let map_id: i64 = id("map_id", &map_id)?;
    bridge.delete_map(c.gid, map_id).await.map_err(map_err)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Post a hello through a map's webhook (`MANAGE_GUILD`), to see that the bridge works.
#[utoipa::path(
    post,
    path = "/guilds/{guild_id}/bridge/maps/{map_id}/test",
    params(("guild_id" = String, Path, description = "Guild snowflake"), ("map_id" = String, Path, description = "Map snowflake")),
    responses((status = 204), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody), (status = 409, body = ErrorBody)),
    security(("session" = []))
)]
pub async fn test_map(
    SessionOnly(p): SessionOnly,
    Ext(deps): Ext<SettingsDeps>,
    Ext(bridge): Ext<BridgeService>,
    Path((guild_id, map_id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let c = bridge_admin(&p, &deps, &bridge, &guild_id).await?;
    let map_id: i64 = id("map_id", &map_id)?;
    bridge.test_post(c.gid, map_id).await.map_err(map_err)?;
    Ok(StatusCode::NO_CONTENT)
}

/// OpenAPI fragment of the bridge routes.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        put_token,
        delete_token,
        leftovers,
        status,
        discord_channels,
        list_maps,
        create_map,
        patch_map,
        delete_map,
        test_map,
    ),
    components(schemas(
        ErrorBody,
        BridgeObject,
        MapObject,
        LeftoverObject,
        ErasureLeftoverObject,
        BridgeStatusObject,
        TokenBody,
        TeardownObject,
        LeftoverList,
        DiscordChannelObject,
        CreateMapBody,
        PatchMapBody,
    ))
)]
pub struct BridgeApiDoc;

/// The OpenAPI fragment of the bridge routes.
pub fn openapi() -> utoipa::openapi::OpenApi {
    <BridgeApiDoc as utoipa::OpenApi>::openapi()
}

#[cfg(test)]
mod redacted_debug_tests {
    #[allow(unused_imports)]
    use super::*;

    #[test]
    fn token_body_debug_hides_its_secrets() {
        let v = serde_json::from_str::<TokenBody>("{\"token\":\"TEST-SECRET-NOT-REAL\"}").unwrap();
        let s = format!("{v:?}");
        assert!(!s.contains("TEST-SECRET-NOT-REAL"), "{s}");
        assert!(s.contains("<redacted>"), "{s}");
    }
}

#[cfg(test)]
mod channel_view_tests {
    use super::*;
    use sr_chat::guild_rules::plan_new_guild;
    use sr_chat::memory::MemoryBackend;
    use sr_chat::repo::GuildRepository;
    use sr_chat::settings::memory::MemorySettingsRepo;
    use sr_chat::{Member, Role};
    use sr_core::permissions::{Overwrite, OverwriteKind};
    use sr_core::{Clock, ManualClock, RoleId, SnowflakeGenerator};
    use sr_storage::ObjectStoreStorage;
    use std::sync::Arc;

    #[tokio::test]
    async fn a_manager_cannot_bridge_a_channel_they_cannot_view() {
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_800_000_000_000));
        let backend = MemoryBackend::new();
        let ids = SnowflakeGenerator::new(clock.clone(), 9, 9).unwrap();
        let bp = plan_new_guild(UserId::new(1), "Club", 0, || ids.generate()).unwrap();
        let (guild, channel) = (bp.guild.id, bp.channels[2].id);
        backend.insert_guild(&bp).await.unwrap();
        let role = RoleId::new(ids.generate().get());
        {
            let mut d = backend.data();
            d.roles.push(Role {
                id: role,
                guild_id: guild,
                name: "managers".into(),
                color: 0,
                secondary_color: None,
                tertiary_color: None,
                hoist: false,
                position: 1,
                permissions: Permissions::MANAGE_GUILD,
                mentionable: false,
                managed: false,
                unicode_emoji: None,
                icon_key: None,
            });
            d.members.push(Member {
                guild_id: guild,
                user_id: UserId::new(2),
                nick: None,
                role_ids: vec![role],
                joined_at_ms: 0,
                communication_disabled_until_ms: None,
                pending: false,
                avatar_key: None,
                banner_key: None,
                bio: None,
                extras: Default::default(),
            });
        }
        let deps = SettingsDeps::new(
            Arc::new(MemorySettingsRepo::default()),
            Arc::new(backend.clone()),
            Arc::new(ObjectStoreStorage::in_memory()),
            clock,
            Arc::new(|| 7),
            1,
            5,
        )
        .unwrap();
        let acc = deps.guild_access(UserId::new(2), guild).await.unwrap();
        let id = i64::try_from(channel.get()).unwrap();
        assert!(require_channel_view(&deps, &acc, id).await.is_ok());

        backend.data().overwrites.insert(
            channel,
            vec![Overwrite {
                id: guild.snowflake(),
                kind: OverwriteKind::Role,
                allow: Permissions::empty(),
                deny: Permissions::VIEW_CHANNEL,
            }],
        );
        assert!(require_channel_view(&deps, &acc, id).await.is_err());
        // The owner still may.
        let owner = deps.guild_access(UserId::new(1), guild).await.unwrap();
        assert!(require_channel_view(&deps, &owner, id).await.is_ok());
    }
}
