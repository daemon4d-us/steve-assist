//! Dashboard authentication and organization scoping.
//!
//! `require_auth` turns a Google access token into an `AuthUser`. `OrgContext`
//! is the only way a handler obtains tenant data: extracting it checks that
//! the signed-in user is a member of the organization named in the path and
//! yields a Firestore handle scoped to that organization.

use std::collections::HashMap;
use std::sync::Arc;

use axum::async_trait;
use axum::extract::{FromRequestParts, Path, Request};
use axum::http::request::Parts;
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use serde::Deserialize;

use crate::services::db::{self, OrgDb};
use crate::state::AppState;

#[derive(Deserialize)]
struct GoogleUserInfo {
    sub: String,
    email: String,
    email_verified: Option<bool>,
    name: Option<String>,
}

/// The signed-in Google account. `id` is Google's stable `sub`; the email is
/// lowercased and verified.
#[derive(Debug, Clone)]
pub struct AuthUser {
    pub id: String,
    pub email: String,
    pub name: Option<String>,
}

pub async fn require_auth(mut request: Request, next: Next) -> Result<Response, StatusCode> {
    // Let CORS preflight through
    if request.method() == Method::OPTIONS {
        return Ok(next.run(request).await);
    }

    let header = request
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::UNAUTHORIZED)?;

    let token = header
        .strip_prefix("Bearer ")
        .ok_or(StatusCode::UNAUTHORIZED)?;

    // Validate the access token against Google's userinfo endpoint
    let client = reqwest::Client::new();
    let user_info: GoogleUserInfo = client
        .get("https://www.googleapis.com/oauth2/v3/userinfo")
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| {
            tracing::error!("Failed to call Google userinfo: {e}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?
        .error_for_status()
        .map_err(|_| StatusCode::UNAUTHORIZED)?
        .json()
        .await
        .map_err(|e| {
            tracing::error!("Failed to parse Google userinfo: {e}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    // Invites are matched on the email address, so an unverified one is no
    // identity at all.
    if user_info.email_verified != Some(true) {
        tracing::warn!("Rejected unverified email: {}", user_info.email);
        return Err(StatusCode::FORBIDDEN);
    }
    if !db::is_valid_id(&user_info.sub) {
        tracing::error!("Google returned an unusable subject id");
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }

    request.extensions_mut().insert(AuthUser {
        id: user_info.sub,
        email: user_info.email.to_lowercase(),
        name: user_info.name.filter(|n| !n.trim().is_empty()),
    });

    Ok(next.run(request).await)
}

#[async_trait]
impl<S: Send + Sync> FromRequestParts<S> for AuthUser {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<AuthUser>()
            .cloned()
            .ok_or(StatusCode::UNAUTHORIZED)
    }
}

/// A request on behalf of one organization by one of its members.
pub struct OrgContext {
    pub org_id: String,
    pub user: AuthUser,
    pub role: String,
    pub db: OrgDb,
}

impl OrgContext {
    pub fn is_owner(&self) -> bool {
        self.role == db::ROLE_OWNER
    }

    /// For actions only owners may take (members, invites, tokens, calendar).
    pub fn require_owner(&self) -> Result<(), StatusCode> {
        if self.is_owner() {
            Ok(())
        } else {
            Err(StatusCode::FORBIDDEN)
        }
    }
}

#[async_trait]
impl FromRequestParts<Arc<AppState>> for OrgContext {
    type Rejection = StatusCode;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let user = AuthUser::from_request_parts(parts, state).await?;
        let Path(params) = Path::<HashMap<String, String>>::from_request_parts(parts, state)
            .await
            .map_err(|_| StatusCode::BAD_REQUEST)?;
        let org_id = params.get("org_id").ok_or(StatusCode::BAD_REQUEST)?;

        // A non-member gets the same answer as for an organization that does
        // not exist, so ids cannot be probed.
        let odb = state.org_db(org_id).map_err(|_| StatusCode::NOT_FOUND)?;
        let member = db::get_member(&odb, &user.id)
            .await
            .map_err(|e| {
                tracing::error!("Membership lookup failed: {e}");
                StatusCode::INTERNAL_SERVER_ERROR
            })?
            .ok_or(StatusCode::NOT_FOUND)?;

        // Without a subscription the dashboard is read-only, except for the
        // two requests that lead to one.
        let path = parts.uri.path();
        let is_billing = path.ends_with("/billing/checkout") || path.ends_with("/billing/portal");
        if parts.method != Method::GET && !is_billing {
            let entitlement = state.org_entitlement(org_id).await.map_err(|e| {
                tracing::error!("Entitlement check failed: {e}");
                StatusCode::INTERNAL_SERVER_ERROR
            })?;
            if !entitlement.write {
                return Err(StatusCode::PAYMENT_REQUIRED);
            }
        }

        Ok(OrgContext {
            org_id: org_id.clone(),
            user,
            role: member.role,
            db: odb,
        })
    }
}
