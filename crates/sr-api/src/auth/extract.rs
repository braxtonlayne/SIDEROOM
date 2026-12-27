//! The [`Principal`] extractor.

use super::{BackendError, csrf};
use crate::{error::HttpError, state::AppState};
use axum::{
    extract::FromRequestParts,
    http::{HeaderMap, header, request::Parts},
};
use sr_auth::session::{SessionPolicy, SessionToken};
use sr_core::{ApiError, ErrorCode};

/// Name of the session cookie.
pub const SESSION_COOKIE: &str = "sr_session";

/// How the caller authenticated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthKind {
    /// Browser session (CSRF-checked on mutations).
    Session {
        /// Session row id.
        session_id: i64,
    },
    /// `Authorization: Bot`.
    Bot {
        /// Owning application.
        application_id: i64,
    },
    /// `Authorization: Bearer` (OAuth2).
    Bearer {
        /// Granted scopes.
        scopes: Vec<String>,
        /// The application the token was issued to.
        application_id: i64,
    },
}

/// MOD-GRD-001: asks whether a timeout or a case freeze is in force on an account. Registered as an
/// `AppState` extension (`RestrictionGate`) by the server; without one nobody is restricted. A lookup that errors
/// fails closed (D-598): the posting routes answer 503 and let nothing through.
#[async_trait::async_trait]
pub trait AccountRestrictions: Send + Sync {
    async fn restricted_from_posting(&self, user_id: i64) -> Result<bool, String>;
}

/// The extension holding the restriction check.
pub struct RestrictionGate(pub std::sync::Arc<dyn AccountRestrictions>);

/// An authenticated caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    /// Acting user (for bots, the bot user).
    pub user_id: i64,
    /// Credential kind.
    pub kind: AuthKind,
}

impl Principal {
    /// Require an OAuth scope when authenticated by bearer token. Sessions and
    /// bots are not scope-limited.
    pub fn require_scope(&self, scope: &str) -> Result<(), HttpError> {
        match &self.kind {
            AuthKind::Bearer { scopes, .. } if !scopes.iter().any(|s| s == scope) => Err(
                ApiError::with_message(ErrorCode::MissingAccess, format!("Missing scope: {scope}"))
                    .into(),
            ),
            _ => Ok(()),
        }
    }
}

/// Extract one cookie value from a header map.
pub fn parse_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v)
}

/// Build the `Set-Cookie` value for a new session.
pub fn session_cookie(token: &SessionToken, secure: bool, max_age_secs: i64) -> String {
    format!(
        "{SESSION_COOKIE}={}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age_secs}{}",
        token.expose(),
        if secure { "; Secure" } else { "" }
    )
}

fn internal(e: BackendError) -> HttpError {
    tracing::error!(error = %e, "auth backend failure");
    ErrorCode::SrInternal.into()
}

fn invalid() -> HttpError {
    ErrorCode::InvalidAuthenticationToken.into()
}

impl FromRequestParts<AppState> for Principal {
    type Rejection = HttpError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let p = Principal::resolve(parts, state).await?;
        gate(state, parts, &p)?;
        restrict(state, parts, &p).await?;
        Ok(p)
    }
}

/// A timeout or a case freeze stops a person posting (MOD-GRD-001); bots are not people and are not restricted.
async fn restrict(state: &AppState, parts: &Parts, p: &Principal) -> Result<(), HttpError> {
    if matches!(p.kind, AuthKind::Bot { .. }) {
        return Ok(());
    }
    let Some(matched) = parts.extensions.get::<axum::extract::MatchedPath>() else {
        return Ok(());
    };
    if !super::policy::posting_route(&parts.method, matched.as_str()) {
        return Ok(());
    }
    p.ensure_may_post(state).await
}

impl Principal {
    /// The posting gate (MOD-GRD-001) for a route whose body decides whether it publishes: a message edit with
    /// new content (D-566). Bots are not restricted.
    pub async fn ensure_may_post(&self, state: &AppState) -> Result<(), HttpError> {
        if matches!(self.kind, AuthKind::Bot { .. }) {
            return Ok(());
        }
        let Some(gate) = state.extension::<RestrictionGate>() else {
            return Ok(());
        };
        match gate.0.restricted_from_posting(self.user_id).await {
            Ok(false) => Ok(()),
            Ok(true) => Err(ErrorCode::SrAccountRestricted.into()),
            Err(e) => {
                tracing::error!(error = %e, user = self.user_id, "restriction lookup failed; refusing the post");
                Err(ErrorCode::ApiResourceOverloaded.into())
            }
        }
    }
}

impl Principal {
    /// Authenticate without the route policy (the kind-specific extractors check the
    /// credential kind first so their own error codes win, then call [`gate`]).
    async fn resolve(parts: &mut Parts, state: &AppState) -> Result<Self, HttpError> {
        if let Some(p) = parts.extensions.get::<Principal>() {
            return Ok(p.clone());
        }
        let p = authenticate(parts, state).await?;
        // The credential is real: the HTTP limiter may give it a bucket of its own (SEC-AUD-007).
        if let Some(proof) = parts.extensions.get::<crate::rate_limit::CredentialProof>() {
            proof.mark();
        }
        parts.extensions.insert(p.clone());
        Ok(p)
    }
}

/// The route policy of [`super::policy`]: bearers only on the listed routes and with the
/// scope the route needs, bots never on the denied routes.
fn gate(state: &AppState, parts: &Parts, p: &Principal) -> Result<(), HttpError> {
    if !state.settings().enforce_credential_policy {
        return Ok(());
    }
    let Some(matched) = parts.extensions.get::<axum::extract::MatchedPath>() else {
        return Ok(());
    };
    match &p.kind {
        AuthKind::Session { .. } => Ok(()),
        AuthKind::Bot { .. } => {
            if super::policy::bot_denied(&parts.method, matched.as_str()) {
                Err(ErrorCode::BotsCannotUseThisEndpoint.into())
            } else {
                Ok(())
            }
        }
        AuthKind::Bearer { .. } => {
            match super::policy::bearer_scope(&parts.method, matched.as_str()) {
                None => Err(ApiError::with_message(
                    ErrorCode::MissingAccess,
                    "This endpoint does not accept OAuth2 access tokens",
                )
                .into()),
                Some("") => Ok(()),
                Some(scope) => p.require_scope(scope),
            }
        }
    }
}

/// A guest session (ARC-GST-001, D-397) is a credential for the guest socket and nothing else. Presented to any
/// route that wants a signed-in caller, in any header or cookie, it is answered 403 (not 401: the credential is
/// understood and refused, and signing in again would not help). The check is on the token's shape alone, before
/// any lookup, so no REST route can start accepting one by mistake.
fn guest_refused() -> HttpError {
    ApiError::with_message(
        ErrorCode::MissingAccess,
        "A guest link session cannot use this endpoint.",
    )
    .into()
}

async fn authenticate(parts: &Parts, state: &AppState) -> Result<Principal, HttpError> {
    if let Some(h) = parts.headers.get(header::AUTHORIZATION) {
        let h = h.to_str().map_err(|_| invalid())?;
        let (scheme, token) = h.split_once(' ').ok_or_else(invalid)?;
        let token = token.trim();
        if scheme.eq_ignore_ascii_case("guest")
            || token.starts_with(sr_activities::guest::GUEST_TOKEN_PREFIX)
        {
            return Err(guest_refused());
        }
        return if scheme.eq_ignore_ascii_case("bot") {
            let id = state
                .bots()
                .authenticate(token)
                .await
                .map_err(internal)?
                .ok_or_else(invalid)?;
            Ok(Principal {
                user_id: id.user_id,
                kind: AuthKind::Bot {
                    application_id: id.application_id,
                },
            })
        } else if scheme.eq_ignore_ascii_case("bearer") {
            let id = state
                .bearers()
                .authenticate(token)
                .await
                .map_err(internal)?
                .ok_or_else(invalid)?;
            Ok(Principal {
                user_id: id.user_id,
                kind: AuthKind::Bearer {
                    scopes: id.scopes,
                    application_id: id.application_id,
                },
            })
        } else {
            Err(invalid())
        };
    }

    let raw = parse_cookie(&parts.headers, SESSION_COOKIE)
        .ok_or_else(|| HttpError::from(ErrorCode::Unauthorized))?;
    if raw.starts_with(sr_activities::guest::GUEST_TOKEN_PREFIX) {
        return Err(guest_refused());
    }
    let token = SessionToken::parse(raw).ok_or_else(invalid)?;
    let rec = state
        .sessions()
        .find(&token.hash())
        .await
        .map_err(internal)?
        .ok_or_else(invalid)?;
    let now = state.now_secs();
    if !SessionPolicy::is_valid(rec.expires_at, now) {
        return Err(invalid());
    }
    if !csrf::is_safe_method(&parts.method) {
        let ok = parts
            .headers
            .get(csrf::CSRF_HEADER)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| csrf::verify(token.expose(), v));
        if !ok {
            return Err(ApiError::with_message(
                ErrorCode::MissingAccess,
                "Missing or invalid CSRF token",
            )
            .into());
        }
    }
    // Roll the expiry, at most once a minute to avoid a write per request.
    if now - rec.last_seen_at >= 60 {
        let exp = state.session_policy().expiry(rec.created_at, now);
        if let Err(e) = state.sessions().touch(rec.id, now, exp).await {
            tracing::warn!(error = %e, "failed to touch session");
        }
    }
    Ok(Principal {
        user_id: rec.user_id,
        kind: AuthKind::Session { session_id: rec.id },
    })
}

/// Rejects bot callers (20001).
#[derive(Debug, Clone)]
pub struct UserOnly(pub Principal);

impl FromRequestParts<AppState> for UserOnly {
    type Rejection = HttpError;
    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let p = Principal::resolve(parts, state).await?;
        if matches!(p.kind, AuthKind::Bot { .. }) {
            return Err(ErrorCode::BotsCannotUseThisEndpoint.into());
        }
        gate(state, parts, &p)?;
        restrict(state, parts, &p).await?;
        Ok(Self(p))
    }
}

/// Accepts only bot callers (20002).
#[derive(Debug, Clone)]
pub struct BotOnly(pub Principal);

impl FromRequestParts<AppState> for BotOnly {
    type Rejection = HttpError;
    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let p = Principal::resolve(parts, state).await?;
        if !matches!(p.kind, AuthKind::Bot { .. }) {
            return Err(ErrorCode::OnlyBotsCanUseThisEndpoint.into());
        }
        gate(state, parts, &p)?;
        Ok(Self(p))
    }
}

/// Accepts only a browser session: owner-only operations (application management, the
/// OAuth consent POST) stay with a signed-in human. Bots get 20001, bearer tokens 50001.
#[derive(Debug, Clone)]
pub struct SessionOnly(pub Principal);

impl FromRequestParts<AppState> for SessionOnly {
    type Rejection = HttpError;
    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let p = Principal::resolve(parts, state).await?;
        match p.kind {
            AuthKind::Session { .. } => {
                restrict(state, parts, &p).await?;
                Ok(Self(p))
            }
            AuthKind::Bot { .. } => Err(ErrorCode::BotsCannotUseThisEndpoint.into()),
            AuthKind::Bearer { .. } => Err(ApiError::with_message(
                ErrorCode::MissingAccess,
                "This endpoint needs a signed-in session",
            )
            .into()),
        }
    }
}
