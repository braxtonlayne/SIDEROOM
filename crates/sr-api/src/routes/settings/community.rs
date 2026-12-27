//! Community, onboarding and welcome screen (LNG-SSET-063..067) plus the
//! guild-level safety flags (invite pause, raid alerts, age restriction).
//!
//! * `GET/PATCH /guilds/{id}/sr/community`: SIDE ROOM settings object.
//! * `GET/PUT /guilds/{id}/onboarding`: Discord shape.
//! * `GET/PATCH /guilds/{id}/welcome-screen`: Discord shape.

use super::automod_gate::{AutoModVerdict, MessageCheck, verdict_of};
use super::deps::{GuildAccess, SettingsDeps, actor, id, invalid, re, se};
use super::events::SettingsEvent;
use crate::routes::Ext;
use crate::routes::guilds::dto::GuildObject;
use crate::routes::guilds::safety::MfaGate;
use crate::routes::messages::error::ApiJson;
use crate::{Principal, error::ApiResult, openapi::ErrorBody, state::AppState};
use axum::{Json, Router, extract::Path, routing::get};
use serde::{Deserialize, Deserializer, Serialize};
use sr_chat::perms::GuildActor;
use sr_chat::role_rules::check_assign_role;
use sr_chat::settings::automod::ProfileContext;
use sr_chat::settings::community::{
    CommunitySettings, Onboarding, OnboardingOption, OnboardingPrompt, SafetyInputs,
    WelcomeChannel, WelcomeScreen,
};
use sr_chat::settings::repo::CommunityRepository;
use sr_core::permissions::{OverwriteKind, Permissions};
use sr_core::{ChannelId, ErrorCode, GuildId, RoleId, UserId};
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};
use utoipa::ToSchema;

// ---- member profile rules (LNG-SSET-059) ----------------------------------------

/// Runs the "flag words in profiles" rules when a member joins or is changed. It remembers the
/// profile text it flagged, so an unrelated change (a role, or the timeout the rule itself
/// applies) does not act on the same name again. Held by the composition root.
#[derive(Default)]
pub struct ProfileWatch {
    flagged: Mutex<HashMap<(GuildId, UserId), Vec<String>>>,
}

impl ProfileWatch {
    /// Forget a member who left, so joining again is checked afresh.
    pub fn forget(&self, guild: GuildId, user: UserId) {
        self.flagged
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(guild, user));
    }

    /// Check one member's nickname, display name and username. Applies the longest timeout the
    /// matching rules ask for and returns the verdict whose alerts the caller posts; `None` when
    /// there is nothing new to do. Best effort: a failed lookup is logged, never an error.
    pub async fn check(
        &self,
        deps: &SettingsDeps,
        guild: GuildId,
        user: UserId,
    ) -> Option<AutoModVerdict> {
        match deps.service.has_rules(guild).await {
            Ok(true) => {}
            Ok(false) => return None,
            Err(e) => {
                tracing::warn!(error = %e, "profile rules unreadable");
                return None;
            }
        }
        // Not a member any more: nothing to flag.
        let acc = deps.guild_access(user, guild).await.ok()?;
        let mut texts: Vec<String> = acc.member.nick.clone().into_iter().collect();
        match deps.chat.users(&[user]).await {
            Ok(found) => {
                for u in found {
                    texts.extend(u.display_name);
                    texts.push(u.username);
                }
            }
            Err(e) => tracing::warn!(error = %e, "user lookup for a profile rule failed"),
        }
        let ctx = ProfileContext {
            user_id: user,
            role_ids: acc.member.role_ids.clone(),
            // The same people message rules never filter.
            bypass: acc.perms.has(Permissions::ADMINISTRATOR)
                || acc.perms.has(Permissions::MANAGE_GUILD),
            texts: texts.clone(),
        };
        let matches = match deps.service.check_profile(guild, &ctx).await {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(error = %e, "profile rules failed");
                return None;
            }
        };
        {
            let mut flagged = self.flagged.lock().unwrap_or_else(PoisonError::into_inner);
            if matches.is_empty() {
                flagged.remove(&(guild, user));
                return None;
            }
            // Remembered before acting: the timeout below announces a member change of its own.
            if flagged.insert((guild, user), texts.clone()) == Some(texts.clone()) {
                return None;
            }
        }
        let verdict = verdict_of(
            &MessageCheck {
                guild,
                author: user,
                content: format!("Member profile: {}", texts.join(" / ")),
                ..MessageCheck::default()
            },
            matches,
        );
        if let Some(secs) = verdict.timeout_secs {
            let until = deps.now_ms().saturating_add(i64::from(secs) * 1000);
            if let Err(e) = deps.timeouter().timeout_member(guild, user, until).await {
                tracing::warn!(error = ?e, "could not apply an AutoMod timeout");
            }
        }
        Some(verdict)
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/guilds/{guild_id}/sr/community",
            get(get_community).patch(modify_community),
        )
        .route(
            "/guilds/{guild_id}/incident-actions",
            axum::routing::put(put_incident_actions),
        )
        .route(
            "/guilds/{guild_id}/onboarding",
            get(get_onboarding).put(put_onboarding),
        )
        .route(
            "/guilds/{guild_id}/welcome-screen",
            get(get_welcome_screen).patch(modify_welcome_screen),
        )
        .route(
            "/guilds/{guild_id}/member-verification",
            get(get_member_verification),
        )
        .route(
            "/guilds/{guild_id}/requests/@me",
            axum::routing::put(accept_screening),
        )
        .route(
            "/guilds/{guild_id}/onboarding-responses",
            axum::routing::post(post_onboarding_responses),
        )
}

fn double_option<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

fn opt_id<T: std::str::FromStr>(field: &str, raw: &Option<String>) -> ApiResult<Option<T>> {
    raw.as_deref().map(|s| id(field, s)).transpose()
}

/// Every channel id must belong to the guild.
pub(super) async fn require_guild_channels(
    deps: &SettingsDeps,
    guild: GuildId,
    field: &str,
    channels: impl IntoIterator<Item = ChannelId>,
) -> ApiResult<()> {
    for ch in channels {
        let ok = deps
            .chat
            .get_channel(ch)
            .await
            .map_err(re)?
            .is_some_and(|c| c.guild_id == Some(guild));
        if !ok {
            return Err(invalid(field, "UNKNOWN_CHANNEL", "Unknown channel."));
        }
    }
    Ok(())
}

/// Tell the guild's gateway sessions that community, onboarding, welcome-screen
/// or safety settings changed, as a `GUILD_UPDATE` with the full guild object
/// (core fields plus the community fields clients read from the guild).
async fn publish_guild_update(deps: &SettingsDeps, acc: &GuildAccess) {
    publish_update(deps, &acc.guild, &acc.roles).await;
}

/// [`publish_guild_update`] for a change nobody asked for (the join-rate alert of D-243): the
/// roles are read from the store.
pub(super) async fn publish_guild_update_for(deps: &SettingsDeps, guild: &sr_chat::Guild) {
    let roles = match deps.chat.list_roles(guild.id).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "GUILD_UPDATE skipped: roles unreadable");
            return;
        }
    };
    publish_update(deps, guild, &roles).await;
}

async fn publish_update(deps: &SettingsDeps, guild: &sr_chat::Guild, roles: &[sr_chat::Role]) {
    let gid = guild.id;
    let perms = Permissions::MANAGE_GUILD;
    let settings = match deps.service.community(perms, gid).await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(error = %e, "GUILD_UPDATE skipped: community settings unreadable");
            return;
        }
    };
    // The welcome screen and onboarding carry their own enabled flags, set by their
    // own endpoints, besides the switches in the community settings.
    let welcome_on = settings.welcome_screen_enabled
        || deps
            .service
            .welcome_screen(gid)
            .await
            .is_ok_and(|w| w.enabled);
    let onboarding_on = settings.onboarding_enabled
        || deps
            .service
            .onboarding(perms, gid)
            .await
            .is_ok_and(|o| o.enabled);
    let mut payload =
        serde_json::to_value(GuildObject::new(guild, Some(roles), None)).unwrap_or_default();
    if let Some(o) = payload.as_object_mut() {
        let ch = |c: Option<ChannelId>| c.map(|c| c.to_string());
        let mut features = Vec::new();
        if settings.community_enabled {
            features.push("COMMUNITY");
        }
        if welcome_on {
            features.push("WELCOME_SCREEN_ENABLED");
        }
        if onboarding_on {
            features.push("GUILD_ONBOARDING");
        }
        o.insert("features".into(), serde_json::json!(features));
        o.insert(
            "rules_channel_id".into(),
            serde_json::json!(ch(settings.rules_channel_id)),
        );
        o.insert(
            "public_updates_channel_id".into(),
            serde_json::json!(ch(settings.updates_channel_id)),
        );
        o.insert(
            "safety_alerts_channel_id".into(),
            serde_json::json!(ch(settings.safety_alerts_channel_id)),
        );
        o.insert(
            "hide_suspicious_links".into(),
            serde_json::json!(settings.hide_suspicious_links),
        );
        o.insert(
            "incidents_data".into(),
            serde_json::json!(
                crate::routes::guilds::dto::IncidentsDataObject::of_settings(&settings)
            ),
        );
        o.insert(
            "preferred_locale".into(),
            serde_json::json!(settings.preferred_locale),
        );
        if settings.description.is_some() {
            o.insert(
                "description".into(),
                serde_json::json!(settings.description),
            );
        }
    }
    deps.publish(SettingsEvent::CommunityChanged {
        guild: gid,
        payload,
    })
    .await;
}

// ---- community -------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CommunityObject {
    pub guild_id: String,
    pub community_enabled: bool,
    pub rules_channel_id: Option<String>,
    pub public_updates_channel_id: Option<String>,
    pub safety_alerts_channel_id: Option<String>,
    pub description: Option<String>,
    pub preferred_locale: String,
    pub onboarding_enabled: bool,
    pub welcome_screen_enabled: bool,
    pub guide_enabled: bool,
    /// Security Actions: invites are paused for everyone (LNG-SSET-038).
    pub invites_paused: bool,
    /// Alert when more than this many members join per minute; 0 = off.
    pub raid_alert_joins_per_minute: u32,
    /// The join-rate alert pauses invites for 24 hours by itself (default on, D-243).
    pub raid_auto_pause_invites: bool,
    /// DM and spam protection: flag spam in direct messages between members.
    pub dm_spam_filter: bool,
    /// Blur explicit media in direct messages between members.
    pub explicit_media_filter_dms: bool,
    /// Hide the preview of suspicious links.
    pub hide_suspicious_links: bool,
    /// Warn moderators about accounts younger than this many days (0 = off, at most 365).
    pub warn_new_account_days: u32,
    pub age_restricted: bool,
    /// Membership screening is on: new members stay pending until they agree to the rules
    /// (LNG-GLD-008).
    pub screening_enabled: bool,
    pub screening_description: Option<String>,
    pub screening_rules: Vec<String>,
}

impl CommunityObject {
    pub fn of(s: &CommunitySettings) -> Self {
        let ch = |c: Option<ChannelId>| c.map(|c| c.to_string());
        Self {
            guild_id: s.guild_id.to_string(),
            community_enabled: s.community_enabled,
            rules_channel_id: ch(s.rules_channel_id),
            public_updates_channel_id: ch(s.updates_channel_id),
            safety_alerts_channel_id: ch(s.safety_alerts_channel_id),
            description: s.description.clone(),
            preferred_locale: s.preferred_locale.clone(),
            onboarding_enabled: s.onboarding_enabled,
            welcome_screen_enabled: s.welcome_screen_enabled,
            guide_enabled: s.guide_enabled,
            invites_paused: s.invites_paused,
            raid_alert_joins_per_minute: s.raid_alert_joins_per_minute,
            raid_auto_pause_invites: s.raid_auto_pause_invites,
            dm_spam_filter: s.dm_spam_filter,
            explicit_media_filter_dms: s.explicit_media_filter_dms,
            hide_suspicious_links: s.hide_suspicious_links,
            warn_new_account_days: s.warn_new_account_days,
            age_restricted: s.age_restricted,
            screening_enabled: s.screening_enabled,
            screening_description: s.screening_description.clone(),
            screening_rules: s.screening_rules.clone(),
        }
    }
}

#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct ModifyCommunityBody {
    pub community_enabled: Option<bool>,
    #[serde(default, deserialize_with = "double_option")]
    #[schema(value_type = Option<String>)]
    pub rules_channel_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    #[schema(value_type = Option<String>)]
    pub public_updates_channel_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    #[schema(value_type = Option<String>)]
    pub safety_alerts_channel_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    #[schema(value_type = Option<String>)]
    pub description: Option<Option<String>>,
    pub preferred_locale: Option<String>,
    pub onboarding_enabled: Option<bool>,
    pub welcome_screen_enabled: Option<bool>,
    pub guide_enabled: Option<bool>,
    pub invites_paused: Option<bool>,
    pub raid_alert_joins_per_minute: Option<u32>,
    pub raid_auto_pause_invites: Option<bool>,
    pub dm_spam_filter: Option<bool>,
    pub explicit_media_filter_dms: Option<bool>,
    pub hide_suspicious_links: Option<bool>,
    pub warn_new_account_days: Option<u32>,
    pub age_restricted: Option<bool>,
    pub screening_enabled: Option<bool>,
    #[serde(default, deserialize_with = "double_option")]
    #[schema(value_type = Option<String>)]
    pub screening_description: Option<Option<String>>,
    pub screening_rules: Option<Vec<String>>,
}

/// SIDE ROOM community and safety settings (`MANAGE_GUILD`).
#[utoipa::path(
    get,
    path = "/guilds/{guild_id}/sr/community",
    params(("guild_id" = String, Path, description = "Guild snowflake")),
    responses((status = 200, body = CommunityObject), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)),
    security(("authorization" = []), ("session" = []))
)]
pub async fn get_community(
    p: Principal,
    Ext(deps): Ext<SettingsDeps>,
    Path(guild_id): Path<String>,
) -> ApiResult<Json<CommunityObject>> {
    let user = actor(&p)?;
    let gid: GuildId = id("guild_id", &guild_id)?;
    let acc = deps.guild_access(user, gid).await?;
    let s = deps.service.community(acc.perms, gid).await.map_err(se)?;
    Ok(Json(with_editor_flags(&deps, acc.perms, s).await))
}

/// Edit community and safety settings (`MANAGE_GUILD`). Enabling community
/// needs a rules channel and the verification level from the safety checklist.
#[utoipa::path(
    patch,
    path = "/guilds/{guild_id}/sr/community",
    params(("guild_id" = String, Path, description = "Guild snowflake")),
    request_body = ModifyCommunityBody,
    responses((status = 200, body = CommunityObject), (status = 400, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)),
    security(("authorization" = []), ("session" = []))
)]
pub async fn modify_community(
    p: Principal,
    gate: MfaGate,
    Ext(deps): Ext<SettingsDeps>,
    Path(guild_id): Path<String>,
    ApiJson(body): ApiJson<ModifyCommunityBody>,
) -> ApiResult<Json<CommunityObject>> {
    let user = actor(&p)?;
    let gid: GuildId = id("guild_id", &guild_id)?;
    let acc = deps.guild_access(user, gid).await?;
    acc.require_mfa(&gate, user, Permissions::MANAGE_GUILD)
        .await?;
    let mut s = deps.service.community(acc.perms, gid).await.map_err(se)?;
    if let Some(v) = body.community_enabled {
        s.community_enabled = v;
    }
    if let Some(v) = &body.rules_channel_id {
        s.rules_channel_id = opt_id("rules_channel_id", v)?;
    }
    if let Some(v) = &body.public_updates_channel_id {
        s.updates_channel_id = opt_id("public_updates_channel_id", v)?;
    }
    if let Some(v) = &body.safety_alerts_channel_id {
        s.safety_alerts_channel_id = opt_id("safety_alerts_channel_id", v)?;
    }
    if let Some(v) = body.description {
        s.description = v.filter(|d| !d.is_empty());
    }
    if let Some(v) = body.preferred_locale {
        s.preferred_locale = v;
    }
    if let Some(v) = body.onboarding_enabled {
        s.onboarding_enabled = v;
    }
    if let Some(v) = body.welcome_screen_enabled {
        s.welcome_screen_enabled = v;
    }
    if let Some(v) = body.guide_enabled {
        s.guide_enabled = v;
    }
    if let Some(v) = body.invites_paused {
        s.invites_paused = v;
    }
    if let Some(v) = body.raid_auto_pause_invites {
        s.raid_auto_pause_invites = v;
    }
    if let Some(v) = body.raid_alert_joins_per_minute {
        s.raid_alert_joins_per_minute = v;
    }
    if let Some(v) = body.dm_spam_filter {
        s.dm_spam_filter = v;
    }
    if let Some(v) = body.explicit_media_filter_dms {
        s.explicit_media_filter_dms = v;
    }
    if let Some(v) = body.hide_suspicious_links {
        s.hide_suspicious_links = v;
    }
    if let Some(v) = body.warn_new_account_days {
        if v > sr_chat::settings::community::MAX_NEW_ACCOUNT_DAYS {
            return Err(invalid(
                "warn_new_account_days",
                "NUMBER_TYPE_MAX",
                "Must be 365 or less.",
            ));
        }
        s.warn_new_account_days = v;
    }
    if let Some(v) = body.age_restricted {
        s.age_restricted = v;
    }
    if let Some(v) = body.screening_enabled {
        s.screening_enabled = v;
    }
    if let Some(v) = body.screening_description {
        s.screening_description = v;
    }
    if let Some(v) = body.screening_rules {
        s.screening_rules = v;
    }
    require_guild_channels(
        &deps,
        gid,
        "channels",
        [
            s.rules_channel_id,
            s.updates_channel_id,
            s.safety_alerts_channel_id,
        ]
        .into_iter()
        .flatten(),
    )
    .await?;
    let safety = SafetyInputs {
        verification_level: acc.guild.verification_level,
        has_rules_channel: s.rules_channel_id.is_some(),
    };
    let saved = deps
        .service
        .save_community(acc.perms, user, s, safety)
        .await
        .map_err(se)?;
    publish_guild_update(&deps, &acc).await;
    Ok(Json(with_editor_flags(&deps, acc.perms, saved).await))
}

/// The welcome screen and onboarding carry their own enabled flags, set by their own endpoints,
/// besides the switches in the community settings. Report either as on, as `GUILD_UPDATE` does.
async fn with_editor_flags(
    deps: &SettingsDeps,
    perms: Permissions,
    mut s: CommunitySettings,
) -> CommunityObject {
    let gid = s.guild_id;
    s.welcome_screen_enabled = s.welcome_screen_enabled
        || deps
            .service
            .welcome_screen(gid)
            .await
            .is_ok_and(|w| w.enabled);
    s.onboarding_enabled = s.onboarding_enabled
        || deps
            .service
            .onboarding(perms, gid)
            .await
            .is_ok_and(|o| o.enabled);
    CommunityObject::of(&s)
}

// ---- incident actions (D-243) ---------------------------------------------------

/// Body of `PUT /guilds/{id}/incident-actions`. Both fields are replaced: omitted or `null`
/// clears the pause.
#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct IncidentActionsBody {
    /// Pause invites until this time (ISO8601), at most 24 hours ahead.
    #[serde(default)]
    pub invites_disabled_until: Option<String>,
    /// Pause direct messages between members who are not friends until this time, at most 24
    /// hours ahead.
    #[serde(default)]
    pub dms_disabled_until: Option<String>,
}

fn incident_time(field: &str, raw: &Option<String>) -> ApiResult<Option<i64>> {
    raw.as_deref()
        .map(|s| {
            crate::routes::guilds::dto::parse_iso8601(s)
                .ok_or_else(|| invalid(field, "DATE_TYPE_PARSE", "Not a valid ISO8601 timestamp."))
        })
        .transpose()
}

/// Security Actions (`MANAGE_GUILD`, second factor when the server requires it): pause invites
/// and direct messages between members for up to 24 hours. Answers the guild's
/// `incidents_data` and dispatches `GUILD_UPDATE`.
#[utoipa::path(
    put,
    path = "/guilds/{guild_id}/incident-actions",
    params(("guild_id" = String, Path, description = "Guild snowflake")),
    request_body = IncidentActionsBody,
    responses((status = 200, body = crate::routes::guilds::dto::IncidentsDataObject), (status = 400, body = ErrorBody),
              (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)),
    security(("authorization" = []), ("session" = []))
)]
pub async fn put_incident_actions(
    p: Principal,
    gate: MfaGate,
    Ext(deps): Ext<SettingsDeps>,
    Path(guild_id): Path<String>,
    ApiJson(body): ApiJson<IncidentActionsBody>,
) -> ApiResult<Json<crate::routes::guilds::dto::IncidentsDataObject>> {
    let user = actor(&p)?;
    let gid: GuildId = id("guild_id", &guild_id)?;
    let acc = deps.guild_access(user, gid).await?;
    acc.require_mfa(&gate, user, Permissions::MANAGE_GUILD)
        .await?;
    let invites = incident_time("invites_disabled_until", &body.invites_disabled_until)?;
    let dms = incident_time("dms_disabled_until", &body.dms_disabled_until)?;
    let saved = deps
        .service
        .set_incident_actions(acc.perms, user, gid, invites, dms)
        .await
        .map_err(se)?;
    publish_guild_update(&deps, &acc).await;
    Ok(Json(
        crate::routes::guilds::dto::IncidentsDataObject::of_settings(&saved),
    ))
}

// ---- onboarding ------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OptionDto {
    /// Omit on create; the server assigns ids.
    #[serde(default)]
    pub id: Option<String>,
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub emoji: Option<String>,
    #[serde(default)]
    pub channel_ids: Vec<String>,
    #[serde(default)]
    pub role_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PromptDto {
    #[serde(default)]
    pub id: Option<String>,
    pub title: String,
    #[serde(default)]
    pub single_select: bool,
    #[serde(default)]
    pub required: bool,
    #[serde(default = "yes")]
    pub in_onboarding: bool,
    pub options: Vec<OptionDto>,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OnboardingDto {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub default_channel_ids: Vec<String>,
    #[serde(default)]
    pub prompts: Vec<PromptDto>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct OnboardingObject {
    pub guild_id: String,
    pub enabled: bool,
    pub default_channel_ids: Vec<String>,
    pub prompts: Vec<PromptDto>,
}

fn strings<T: ToString>(v: &[T]) -> Vec<String> {
    v.iter().map(ToString::to_string).collect()
}

impl OnboardingObject {
    pub fn of(o: &Onboarding) -> Self {
        Self {
            guild_id: o.guild_id.to_string(),
            enabled: o.enabled,
            default_channel_ids: strings(&o.default_channel_ids),
            prompts: o
                .prompts
                .iter()
                .map(|p| PromptDto {
                    id: Some(p.id.to_string()),
                    title: p.title.clone(),
                    single_select: p.single_select,
                    required: p.required,
                    // Every question is shown until there is a Channels & Roles page (D-1106).
                    // The stored value stays.
                    in_onboarding: true,
                    options: p
                        .options
                        .iter()
                        .map(|o| OptionDto {
                            id: Some(o.id.to_string()),
                            title: o.title.clone(),
                            description: o.description.clone(),
                            emoji: o.emoji.clone(),
                            channel_ids: strings(&o.channel_ids),
                            role_ids: strings(&o.role_ids),
                        })
                        .collect(),
                })
                .collect(),
        }
    }
}

fn ids_of<T: std::str::FromStr>(field: &str, raw: &[String]) -> ApiResult<Vec<T>> {
    raw.iter().map(|s| id(field, s)).collect()
}

/// Everything `@everyone` may do in each channel: the channels it can send in.
async fn everyone_writable(
    deps: &SettingsDeps,
    acc: &GuildAccess,
) -> ApiResult<HashSet<ChannelId>> {
    let gid = acc.guild.id;
    let base = acc
        .roles
        .iter()
        .find(|r| r.id.get() == gid.get())
        .map_or_else(sr_chat::perms::default_everyone_permissions, |r| {
            r.permissions
        });
    let mut out = HashSet::new();
    for ch in deps.chat.list_guild_channels(gid).await.map_err(re)? {
        let ow = deps.chat.get_overwrites(ch.id).await.map_err(re)?;
        let mut perms = base;
        if let Some(o) = ow
            .iter()
            .find(|o| o.kind == OverwriteKind::Role && o.id.get() == gid.get())
        {
            perms = (perms & !o.deny) | o.allow;
        }
        if perms.contains(Permissions::VIEW_CHANNEL) && perms.contains(Permissions::SEND_MESSAGES) {
            out.insert(ch.id);
        }
    }
    Ok(out)
}

/// Onboarding settings (any member; the answer options are what new members see).
#[utoipa::path(
    get,
    path = "/guilds/{guild_id}/onboarding",
    params(("guild_id" = String, Path, description = "Guild snowflake")),
    responses((status = 200, body = OnboardingObject), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)),
    security(("authorization" = []), ("session" = []))
)]
pub async fn get_onboarding(
    p: Principal,
    Ext(deps): Ext<SettingsDeps>,
    Path(guild_id): Path<String>,
) -> ApiResult<Json<OnboardingObject>> {
    use sr_chat::settings::repo::CommunityRepository;
    let user = actor(&p)?;
    let gid: GuildId = id("guild_id", &guild_id)?;
    deps.guild_access(user, gid).await?;
    let o = deps.service.repo().get_onboarding(gid).await.map_err(re)?;
    Ok(Json(OnboardingObject::of(&o)))
}

/// Replace the onboarding configuration (`MANAGE_GUILD`). Enabling it needs 7
/// default channels, 5 of them open to `@everyone`; at most 15 questions with 50
/// answers each. Ids you omit are assigned.
#[utoipa::path(
    put,
    path = "/guilds/{guild_id}/onboarding",
    params(("guild_id" = String, Path, description = "Guild snowflake")),
    request_body = OnboardingDto,
    responses((status = 200, body = OnboardingObject), (status = 400, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)),
    security(("authorization" = []), ("session" = []))
)]
pub async fn put_onboarding(
    p: Principal,
    gate: MfaGate,
    Ext(deps): Ext<SettingsDeps>,
    Path(guild_id): Path<String>,
    ApiJson(body): ApiJson<OnboardingDto>,
) -> ApiResult<Json<OnboardingObject>> {
    let user = actor(&p)?;
    let gid: GuildId = id("guild_id", &guild_id)?;
    let acc = deps.guild_access(user, gid).await?;
    acc.require_mfa(&gate, user, Permissions::MANAGE_GUILD)
        .await?;
    let mut referenced: Vec<ChannelId> = ids_of("default_channel_ids", &body.default_channel_ids)?;
    let mut prompts = Vec::with_capacity(body.prompts.len());
    for p in &body.prompts {
        let mut options = Vec::with_capacity(p.options.len());
        for o in &p.options {
            let channel_ids: Vec<ChannelId> = ids_of("channel_ids", &o.channel_ids)?;
            referenced.extend(channel_ids.iter().copied());
            let role_ids: Vec<RoleId> = ids_of("role_ids", &o.role_ids)?;
            if role_ids
                .iter()
                .any(|r| !acc.roles.iter().any(|x| x.id == *r))
            {
                return Err(invalid("role_ids", "UNKNOWN_ROLE", "Unknown role."));
            }
            options.push(OnboardingOption {
                id: match &o.id {
                    Some(s) => id("options", s)?,
                    None => deps.service.new_id(),
                },
                title: o.title.clone(),
                description: o.description.clone().filter(|d| !d.is_empty()),
                emoji: o.emoji.clone().filter(|d| !d.is_empty()),
                channel_ids,
                role_ids,
            });
        }
        prompts.push(OnboardingPrompt {
            id: match &p.id {
                Some(s) => id("prompts", s)?,
                None => deps.service.new_id(),
            },
            title: p.title.clone(),
            single_select: p.single_select,
            required: p.required,
            in_onboarding: p.in_onboarding,
            options,
        });
    }
    let default_channel_ids: Vec<ChannelId> =
        ids_of("default_channel_ids", &body.default_channel_ids)?;
    require_guild_channels(&deps, gid, "channel_ids", referenced).await?;
    let writable = everyone_writable(&deps, &acc).await?;
    // A newly added role needs what giving it to a member needs: `MANAGE_ROLES` and a role below the
    // saver's top one (the owner is exempt).
    let saver = GuildActor::new(&acc.guild, &acc.member, &acc.roles);
    let saved = deps
        .service
        .save_onboarding(
            acc.perms,
            user,
            Onboarding {
                guild_id: gid,
                enabled: body.enabled,
                default_channel_ids,
                prompts,
            },
            |c| writable.contains(&c),
            |r| {
                acc.roles
                    .iter()
                    .find(|x| x.id == r)
                    .is_some_and(|role| check_assign_role(&saver, role).is_ok())
            },
        )
        .await
        .map_err(se)?;
    publish_guild_update(&deps, &acc).await;
    Ok(Json(OnboardingObject::of(&saved)))
}

// ---- welcome screen --------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct WelcomeChannelDto {
    pub channel_id: String,
    pub description: String,
    #[serde(default)]
    pub emoji_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct WelcomeScreenObject {
    pub enabled: bool,
    pub description: Option<String>,
    pub welcome_channels: Vec<WelcomeChannelDto>,
}

impl WelcomeScreenObject {
    pub fn of(w: &WelcomeScreen) -> Self {
        Self {
            enabled: w.enabled,
            description: w.description.clone(),
            welcome_channels: w
                .channels
                .iter()
                .map(|c| WelcomeChannelDto {
                    channel_id: c.channel_id.to_string(),
                    description: c.description.clone(),
                    emoji_name: c.emoji.clone(),
                })
                .collect(),
        }
    }
}

#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct ModifyWelcomeScreenBody {
    pub enabled: Option<bool>,
    #[serde(default, deserialize_with = "double_option")]
    #[schema(value_type = Option<String>)]
    pub description: Option<Option<String>>,
    pub welcome_channels: Option<Vec<WelcomeChannelDto>>,
}

/// The welcome screen. Members see it while it is enabled; managers always.
#[utoipa::path(
    get,
    path = "/guilds/{guild_id}/welcome-screen",
    params(("guild_id" = String, Path, description = "Guild snowflake")),
    responses((status = 200, body = WelcomeScreenObject), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)),
    security(("authorization" = []), ("session" = []))
)]
pub async fn get_welcome_screen(
    p: Principal,
    Ext(deps): Ext<SettingsDeps>,
    Path(guild_id): Path<String>,
) -> ApiResult<Json<WelcomeScreenObject>> {
    let user = actor(&p)?;
    let gid: GuildId = id("guild_id", &guild_id)?;
    let acc = deps.guild_access(user, gid).await?;
    let w = deps.service.welcome_screen(gid).await.map_err(se)?;
    if !w.enabled && !acc.perms.has(Permissions::MANAGE_GUILD) {
        return Err(ErrorCode::MissingPermissions.into());
    }
    Ok(Json(WelcomeScreenObject::of(&w)))
}

/// Edit the welcome screen (`MANAGE_GUILD`): up to 5 channel cards.
#[utoipa::path(
    patch,
    path = "/guilds/{guild_id}/welcome-screen",
    params(("guild_id" = String, Path, description = "Guild snowflake")),
    request_body = ModifyWelcomeScreenBody,
    responses((status = 200, body = WelcomeScreenObject), (status = 400, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)),
    security(("authorization" = []), ("session" = []))
)]
pub async fn modify_welcome_screen(
    p: Principal,
    gate: MfaGate,
    Ext(deps): Ext<SettingsDeps>,
    Path(guild_id): Path<String>,
    ApiJson(body): ApiJson<ModifyWelcomeScreenBody>,
) -> ApiResult<Json<WelcomeScreenObject>> {
    let user = actor(&p)?;
    let gid: GuildId = id("guild_id", &guild_id)?;
    let acc = deps.guild_access(user, gid).await?;
    acc.require_mfa(&gate, user, Permissions::MANAGE_GUILD)
        .await?;
    let mut w = deps.service.welcome_screen(gid).await.map_err(se)?;
    w.guild_id = gid;
    if let Some(v) = body.enabled {
        w.enabled = v;
    }
    if let Some(v) = body.description {
        w.description = v.filter(|d| !d.is_empty());
    }
    if let Some(chs) = body.welcome_channels {
        let mut out = Vec::with_capacity(chs.len());
        for c in chs {
            out.push(WelcomeChannel {
                channel_id: id("welcome_channels", &c.channel_id)?,
                description: c.description,
                emoji: c.emoji_name.filter(|e| !e.is_empty()),
            });
        }
        let ids: Vec<ChannelId> = out.iter().map(|c| c.channel_id).collect();
        require_guild_channels(&deps, gid, "welcome_channels", ids).await?;
        w.channels = out;
    }
    let saved = deps
        .service
        .save_welcome_screen(acc.perms, w)
        .await
        .map_err(se)?;
    publish_guild_update(&deps, &acc).await;
    Ok(Json(WelcomeScreenObject::of(&saved)))
}

// ---- join pipeline: membership screening and onboarding answers (LNG-GLD-008) -----

/// One field of the membership screening form (Discord's `form_fields`).
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct VerificationField {
    /// Always `TERMS`: the rules the member agrees to.
    pub field_type: &'static str,
    pub label: &'static str,
    pub values: Vec<String>,
    pub required: bool,
}

/// What a new member sees before they may talk (`GET /guilds/{id}/member-verification`).
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct MemberVerificationObject {
    /// Screening is on and the server is a Community; otherwise members join straight in.
    pub enabled: bool,
    pub description: Option<String>,
    pub form_fields: Vec<VerificationField>,
}

/// The membership screening form of a server. Any member (also a pending one) can read it;
/// editing it goes through `PATCH /guilds/{id}/sr/community` (`screening_*`).
#[utoipa::path(
    get,
    path = "/guilds/{guild_id}/member-verification",
    params(("guild_id" = String, Path, description = "Guild snowflake")),
    responses((status = 200, body = MemberVerificationObject), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)),
    security(("authorization" = []), ("session" = []))
)]
pub async fn get_member_verification(
    p: Principal,
    Ext(deps): Ext<SettingsDeps>,
    Path(guild_id): Path<String>,
) -> ApiResult<Json<MemberVerificationObject>> {
    let user = actor(&p)?;
    let gid: GuildId = id("guild_id", &guild_id)?;
    deps.guild_access(user, gid).await?;
    let s = deps.service.repo().get_community(gid).await.map_err(re)?;
    Ok(Json(MemberVerificationObject {
        enabled: s.community_enabled && s.screening_enabled,
        description: s.screening_description,
        form_fields: vec![VerificationField {
            field_type: "TERMS",
            label: "Read and agree to the server rules",
            values: s.screening_rules,
            required: true,
        }],
    }))
}

/// Body of `PUT /guilds/{id}/requests/@me`.
#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct AcceptScreeningBody {
    /// Must be true (or absent): the member agrees to the rules.
    pub agreed: Option<bool>,
}

/// Agree to the server rules and stop being `pending` (LNG-GLD-008). Pending members can
/// read but not write until they do. Answers the member object; accepting again is harmless.
#[utoipa::path(
    put,
    path = "/guilds/{guild_id}/requests/@me",
    params(("guild_id" = String, Path, description = "Guild snowflake")),
    request_body(content = AcceptScreeningBody, description = "Optional"),
    responses((status = 200, body = crate::routes::guilds::dto::MemberObject), (status = 400, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)),
    security(("authorization" = []), ("session" = []))
)]
pub async fn accept_screening(
    p: Principal,
    crate::routes::guilds::util::Api(api): crate::routes::guilds::util::Api,
    Path(guild_id): Path<String>,
    body: Option<Json<AcceptScreeningBody>>,
) -> ApiResult<Json<crate::routes::guilds::dto::MemberObject>> {
    let user = actor(&p)?;
    let gid: GuildId = id("guild_id", &guild_id)?;
    if body.and_then(|b| b.0.agreed) == Some(false) {
        return Err(invalid(
            "agreed",
            "SCREENING_NOT_AGREED",
            "You need to agree to the rules.",
        ));
    }
    let m = api
        .accept_screening(user, gid)
        .await
        .map_err(crate::routes::guilds::util::ce)?;
    let users = crate::routes::guilds::util::users_for(&*api, [m.user_id]).await?;
    Ok(Json(crate::routes::guilds::dto::MemberObject::new(
        &m, false, &users,
    )))
}

/// Body of `POST /guilds/{id}/onboarding-responses`.
#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct OnboardingResponseBody {
    /// The chosen answers (option ids of the onboarding questions).
    pub option_ids: Vec<String>,
}

/// What a member's onboarding answers unlock.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct OnboardingResultObject {
    /// Channels to show: the default ones plus those of the chosen answers.
    pub channel_ids: Vec<String>,
    /// Roles newly granted by the answers (roles with moderation power are never granted).
    pub role_ids: Vec<String>,
}

/// Submit the onboarding answers (LNG-GLD-008): the roles of the chosen options are granted
/// and the channels to show come back. Needs onboarding to be on; required questions must be
/// answered, single-select questions take one answer.
#[utoipa::path(
    post,
    path = "/guilds/{guild_id}/onboarding-responses",
    params(("guild_id" = String, Path, description = "Guild snowflake")),
    request_body = OnboardingResponseBody,
    responses((status = 200, body = OnboardingResultObject), (status = 400, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)),
    security(("authorization" = []), ("session" = []))
)]
pub async fn post_onboarding_responses(
    p: Principal,
    Ext(deps): Ext<SettingsDeps>,
    crate::routes::guilds::util::Api(api): crate::routes::guilds::util::Api,
    Path(guild_id): Path<String>,
    ApiJson(body): ApiJson<OnboardingResponseBody>,
) -> ApiResult<Json<OnboardingResultObject>> {
    let user = actor(&p)?;
    let gid: GuildId = id("guild_id", &guild_id)?;
    deps.guild_access(user, gid).await?;
    let o = deps.service.repo().get_onboarding(gid).await.map_err(re)?;
    let community = deps.service.repo().get_community(gid).await.map_err(re)?;
    if !(o.enabled || community.onboarding_enabled) {
        return Err(invalid(
            "guild_id",
            "ONBOARDING_DISABLED",
            "This server has no onboarding.",
        ));
    }
    let picked: Vec<u64> = body
        .option_ids
        .iter()
        .map(|s| id("option_ids", s))
        .collect::<ApiResult<_>>()?;
    sr_chat::settings::community::validate_answers(&o, &picked).map_err(se)?;
    let (channels, roles) = sr_chat::settings::community::resolve_answers(&o, &picked);
    let added = api
        .apply_onboarding_roles(user, gid, &roles)
        .await
        .map_err(crate::routes::guilds::util::ce)?;
    Ok(Json(OnboardingResultObject {
        channel_ids: strings(&channels),
        role_ids: strings(&added),
    }))
}
