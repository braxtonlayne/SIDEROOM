//! Activities API (DEV-ACT-001/002): the owner's settings and submission (`/applications/{id}/activity*`),
//! staff review (`/admin/developers/activities*`), the launcher (`/activities`, `/channels/{id}/activity`) and
//! instances (`/activity-instances/{id}*`). The proxy for `<application-id>.activities.<host>` is
//! [`proxy::activity_host_layer`]. Everything except the owner's settings is behind `[activities] enabled`.
//! The logic lives in `sr-activities`; this module is the HTTP layer.

mod handlers;
pub mod proxy;
#[cfg(test)]
mod tests;
mod uploads;
#[cfg(test)]
mod uploads_tests;

use crate::{routes::messages::error::MsgError, state::AppState};
use async_trait::async_trait;
use axum::{
    Router,
    routing::{get, post},
};
use sr_activities::{ActivityError, ActivityService};
use sr_core::{ApiError, ErrorCode};
use std::sync::Arc;
use utoipa::OpenApi;

pub use proxy::activity_host_layer;

/// A document fetched from an application's own server.
#[derive(Debug, Clone)]
pub struct Fetched {
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

/// Fetches an application's pages for the proxy and for submission. The production client is the SSRF-safe
/// one (public addresses only, no redirects out of policy); the reason on failure never contains the URL.
#[async_trait]
pub trait ActivityFetcher: Send + Sync {
    async fn get(&self, url: &str, max_bytes: usize) -> Result<Fetched, String>;
    /// Forward a `POST`, `PUT`, `PATCH` or `DELETE` (J-17): only the body and `Content-Type` are sent, a
    /// redirect is never followed and the answer is returned whatever its status.
    async fn forward(
        &self,
        method: &axum::http::Method,
        url: &str,
        content_type: Option<String>,
        body: Vec<u8>,
        max_bytes: usize,
    ) -> Result<Forwarded, String> {
        let _ = (method, url, content_type, body, max_bytes);
        Err("forwarding is not available".to_owned())
    }
}

/// The answer of the application's server to a forwarded write.
#[derive(Debug, Clone)]
pub struct Forwarded {
    pub status: u16,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

/// Largest document or file the proxy relays.
pub const MAX_PROXIED_BYTES: usize = 8 * 1024 * 1024;

/// Collaborators of the Activities endpoints.
pub struct ActivitiesDeps {
    pub service: ActivityService,
    /// `[activities] enabled`.
    pub enabled: bool,
    /// `https://chat.example.org`: the app shell's origin, the only one allowed to frame an activity.
    pub app_origin: String,
    /// `chat.example.org` (with a port, if any): the activity hosts are `<id>.activities.<this>`.
    pub base_host: String,
    scheme: String,
    /// `[activities] origin_mode = "same_host_sandboxed"` (OPS-TDEP-001, D-450, TEST DEPLOYMENTS ONLY): Activities
    /// are served from `/_activity/<id>/` on the main host instead of their own origin. Set from config only.
    pub same_host: bool,
    pub fetcher: Option<Arc<dyn ActivityFetcher>>,
    /// Package upload sessions (SEC-AUD-176); `None` on a server that cannot run them.
    pub uploads: Option<sr_activities::package_upload::PackageUploads>,
    /// Guest joins per address (ARC-GST-001): the route is open to anybody, so it is rate limited by address.
    pub(crate) guest_join_limit: GuestJoinLimit,
}

/// A keyed limiter: [GUEST_JOINS_PER_MINUTE] joins a minute per address.
pub(crate) type GuestJoinLimit = governor::DefaultKeyedRateLimiter<String>;

/// Guest joins one address may make in a minute (a burst of this many, then one every few seconds).
pub const GUEST_JOINS_PER_MINUTE: u32 = 20;

fn guest_join_limiter() -> GuestJoinLimit {
    governor::RateLimiter::keyed(governor::Quota::per_minute(
        std::num::NonZeroU32::new(GUEST_JOINS_PER_MINUTE).unwrap_or(std::num::NonZeroU32::MIN),
    ))
}

impl ActivitiesDeps {
    /// `public_url` is `server.public_url`; an unparseable one disables nothing but makes hosts unmatchable.
    pub fn new(
        service: ActivityService,
        enabled: bool,
        public_url: &str,
        fetcher: Option<Arc<dyn ActivityFetcher>>,
    ) -> Self {
        let parsed = url::Url::parse(public_url).ok();
        let scheme = parsed.as_ref().map_or("https", |u| u.scheme()).to_owned();
        let base_host = parsed
            .as_ref()
            .and_then(|u| {
                u.host_str().map(|h| match u.port() {
                    Some(p) => format!("{h}:{p}"),
                    None => h.to_owned(),
                })
            })
            .unwrap_or_default();
        Self {
            service,
            enabled,
            app_origin: format!("{scheme}://{base_host}"),
            base_host,
            scheme,
            same_host: false,
            fetcher,
            uploads: None,
            guest_join_limit: guest_join_limiter(),
        }
    }

    /// Wire the package upload sessions (resumable uploads of big packages).
    #[must_use]
    pub fn with_package_uploads(
        mut self,
        uploads: sr_activities::package_upload::PackageUploads,
    ) -> Self {
        self.uploads = Some(uploads);
        self
    }

    /// Switch to the test-only `same_host_sandboxed` origin mode (from `[activities] origin_mode`).
    #[must_use]
    pub fn with_same_host(mut self, on: bool) -> Self {
        self.same_host = on;
        self
    }

    /// `https://<application-id>.activities.<host>`: the Activity's own origin in the default mode. In the
    /// `same_host_sandboxed` mode there is no such origin (the game's document is opaque on the main host); see
    /// [`Self::activity_base`].
    pub fn activity_origin(&self, app: i64) -> String {
        format!("{}://{app}.activities.{}", self.scheme, self.base_host)
    }

    /// Where the Activity's files are, without the final slash: its own origin by default,
    /// `https://<host>/_activity/<id>` in the `same_host_sandboxed` mode. `<this>/` is the frame's address and the
    /// Activity's implicit OAuth redirect URI.
    pub fn activity_base(&self, app: i64) -> String {
        if self.same_host {
            format!(
                "{}{}",
                self.app_origin,
                sr_activities::rules::activity_path(app).trim_end_matches('/')
            )
        } else {
            self.activity_origin(app)
        }
    }

    /// What `'self'` in the Activity's `connect-src` must become: `None` by default (its own origin), the
    /// Activity's own path on the main host in the `same_host_sandboxed` mode (D-451).
    pub fn connect_self(&self, app: i64) -> Option<String> {
        self.same_host
            .then(|| format!("{}/", self.activity_base(app)))
    }

    /// 404 for everything but the owner's settings when the operator has not turned Activities on.
    pub(crate) fn require_enabled(&self) -> Result<(), MsgError> {
        if self.enabled {
            Ok(())
        } else {
            Err(ApiError::with_message(
                ErrorCode::SrNotFound,
                "Activities are not enabled on this server.",
            )
            .into())
        }
    }
}

/// An [`ActivityError`] as an API error.
pub(crate) fn act(e: ActivityError) -> MsgError {
    let api = match e {
        ActivityError::NotFound(w) => {
            ApiError::with_message(ErrorCode::SrNotFound, format!("Unknown {w}"))
        }
        ActivityError::Forbidden => ApiError::new(ErrorCode::MissingPermissions),
        ActivityError::Invalid(field, m) => {
            ApiError::invalid_form().field(field, "INVALID_VALUE", m)
        }
        ActivityError::Conflict(m) => ApiError::with_message(ErrorCode::SrConflict, m),
        ActivityError::Storage(m) => {
            tracing::error!(error = %m, "activities failure");
            ApiError::new(ErrorCode::SrInternal)
        }
    };
    MsgError::Api(api)
}

/// Activities routes (relative to the API version prefix).
pub fn router() -> Router<AppState> {
    use handlers as h;
    Router::new()
        .route(
            "/applications/{application_id}/activity/bundles",
            post(h::upload_bundle).layer(axum::extract::DefaultBodyLimit::max(h::MAX_UPLOAD)),
        )
        .route(
            "/applications/{application_id}/activity/package-limits",
            get(uploads::get_limits),
        )
        .route(
            "/applications/{application_id}/activity/uploads",
            post(uploads::begin_upload),
        )
        .route(
            "/applications/{application_id}/activity/uploads/{upload_id}",
            get(uploads::get_upload).delete(uploads::abort_upload),
        )
        .route(
            "/applications/{application_id}/activity/uploads/{upload_id}/complete",
            post(uploads::complete_upload),
        )
        .route(
            "/applications/{application_id}/activity/bundles/{bundle_id}",
            get(h::get_bundle),
        )
        .route(
            "/applications/{application_id}/activity",
            get(h::get_config).put(h::put_config),
        )
        .route(
            "/applications/{application_id}/activity/submit",
            post(h::submit),
        )
        .route("/admin/developers/activities", get(h::admin_pending))
        .route(
            "/admin/developers/activities/{application_id}/bundles/{bundle_id}/download",
            get(h::admin_download),
        )
        .route(
            "/admin/developers/activities/{application_id}/decision",
            post(h::admin_decide),
        )
        .route("/activities", get(h::shelf))
        .route("/users/@me/activity-lobbies", get(h::lobbies))
        .route("/activities/{application_id}/trust", get(h::get_trust))
        .route(
            "/activities/{application_id}/vouch",
            axum::routing::put(h::put_vouch).delete(h::delete_vouch),
        )
        .route(
            "/channels/{channel_id}/activity",
            get(h::in_channel).post(h::launch),
        )
        .route(
            "/activity-instances/{instance_id}",
            get(h::get_instance).delete(h::end),
        )
        .route("/activity-instances/{instance_id}/join", post(h::join))
        .route("/activity-instances/{instance_id}/leave", post(h::leave))
        .route(
            "/activity-instances/{instance_id}/proxy-token",
            post(h::proxy_token),
        )
        .route(
            "/activity-instances/{instance_id}/guest-links",
            post(h::create_guest_link).delete(h::revoke_guest_links),
        )
        .route(
            "/activity-instances/{instance_id}/guest-links/{lobby_token}",
            axum::routing::delete(h::revoke_guest_link),
        )
        .route("/play/{lobby_token}/join", post(h::guest_join))
}

/// OpenAPI fragment for the Activities endpoints.
#[derive(OpenApi)]
#[openapi(
    paths(
        handlers::get_config,
        handlers::put_config,
        handlers::submit,
        handlers::upload_bundle,
        handlers::get_bundle,
        uploads::get_limits,
        uploads::begin_upload,
        uploads::get_upload,
        uploads::complete_upload,
        uploads::abort_upload,
        handlers::admin_download,
        handlers::admin_pending,
        handlers::admin_decide,
        handlers::shelf,
        handlers::lobbies,
        handlers::get_trust,
        handlers::put_vouch,
        handlers::delete_vouch,
        handlers::in_channel,
        handlers::launch,
        handlers::get_instance,
        handlers::join,
        handlers::leave,
        handlers::proxy_token,
        handlers::create_guest_link,
        handlers::revoke_guest_link,
        handlers::revoke_guest_links,
        handlers::guest_join,
        handlers::end,
    ),
    components(schemas(
        sr_activities::model::UrlMapping,
        sr_activities::model::ReviewState,
        sr_activities::model::ConfigView,
        sr_activities::model::ConfigInput,
        sr_activities::model::BundleState,
        sr_activities::model::BundleView,
        sr_activities::model::BundleEntry,
        sr_activities::model::BundleDetail,
        sr_activities::model::PendingView,
        sr_activities::model::ShelfItem,
        sr_activities::model::ParticipantView,
        sr_activities::model::InstanceView,
        sr_activities::model::LobbyView,
        handlers::ConfigResponse,
        handlers::DecisionBody,
        handlers::SubmitBody,
        handlers::LaunchBody,
        handlers::ShelfResponse,
        handlers::LobbiesResponse,
        handlers::VouchBody,
        handlers::ProxyTokenResponse,
        sr_activities::guest::GuestLinkCreated,
        sr_activities::guest::GuestJoined,
        sr_activities::trust::TrustView,
        sr_activities::trust::BadgeKind,
        sr_activities::trust::PreviousBuild,
        sr_activities::trust::SignatureView,
        handlers::ChannelActivity,
        sr_activities::package_upload::PackageLimitsView,
        sr_activities::package_upload::PackageTierView,
        sr_activities::package_upload::PackagePartUrl,
        sr_activities::package_upload::PackageUploadSlot,
        sr_activities::package_upload::PackageUploadState,
        sr_activities::package_upload::PackageUploadStatus,
        sr_activities::package_upload::PackageUploadBody,
    ))
)]
pub struct ActivitiesApiDoc;

/// The OpenAPI document fragment for the Activities endpoints.
pub fn openapi() -> utoipa::openapi::OpenApi {
    ActivitiesApiDoc::openapi()
}
