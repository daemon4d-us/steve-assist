//! Accounts and organizations: who the signed-in user is, which
//! organizations they belong to, and how people get into one (create it, or
//! accept an invite addressed to their email).

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::handlers::auth::{AuthUser, OrgContext};
use crate::services::db;
use crate::services::tokens::Claims;
use crate::state::AppState;

const INVITE_TTL_DAYS: i64 = 14;
const MAX_NAME_LEN: usize = 80;

fn internal(what: &'static str) -> impl Fn(db::DbError) -> StatusCode {
    move |e| {
        tracing::error!("{what}: {e}");
        StatusCode::INTERNAL_SERVER_ERROR
    }
}

// --- Current user ---

#[derive(Serialize)]
pub struct OrgSummary {
    pub id: String,
    pub name: String,
    pub role: String,
}

#[derive(Serialize)]
pub struct MeResponse {
    pub id: String,
    pub email: String,
    pub name: Option<String>,
    pub orgs: Vec<OrgSummary>,
    pub can_create_org: bool,
}

/// The signed-in user and their organizations. Also records the sign-in.
pub async fn me(
    State(state): State<Arc<AppState>>,
    user: AuthUser,
) -> Result<Json<MeResponse>, StatusCode> {
    let record = db::touch_user(
        &state.firestore_db,
        &user.id,
        &user.email,
        user.name.as_deref(),
    )
    .await
    .map_err(internal("Failed to record sign-in"))?;

    // The user's org list is only an index; each entry is confirmed against
    // the membership document, which is what authorizes requests.
    let mut orgs = Vec::new();
    for org_id in &record.org_ids {
        let Ok(odb) = state.org_db(org_id) else {
            continue;
        };
        let member = db::get_member(&odb, &user.id)
            .await
            .map_err(internal("Failed to load membership"))?;
        let org = db::get_org(&state.firestore_db, org_id)
            .await
            .map_err(internal("Failed to load organization"))?;
        if let (Some(member), Some(org)) = (member, org) {
            orgs.push(OrgSummary {
                id: org.id,
                name: org.name,
                role: member.role,
            });
        }
    }

    Ok(Json(MeResponse {
        can_create_org: state.may_create_org(&user.email),
        id: user.id,
        email: user.email,
        name: record.name,
        orgs,
    }))
}

// --- Organizations ---

#[derive(Deserialize)]
pub struct CreateOrgRequest {
    pub name: String,
    pub timezone: Option<String>,
}

/// A readable, unique id: the name as a slug plus a random suffix.
fn new_org_id(name: &str) -> String {
    let mut slug = String::new();
    for c in name.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug: String = slug.trim_matches('-').chars().take(32).collect();
    let slug = slug.trim_matches('-');
    let suffix = db::random_hex(4);
    if slug.is_empty() {
        format!("org-{suffix}")
    } else {
        format!("{slug}-{suffix}")
    }
}

pub async fn create_org(
    State(state): State<Arc<AppState>>,
    user: AuthUser,
    Json(req): Json<CreateOrgRequest>,
) -> Result<(StatusCode, Json<OrgSummary>), StatusCode> {
    if !state.may_create_org(&user.email) {
        return Err(StatusCode::FORBIDDEN);
    }
    let name = req.name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_LEN {
        return Err(StatusCode::BAD_REQUEST);
    }
    let timezone = match req.timezone.as_deref().map(str::trim) {
        Some(tz) if !tz.is_empty() => {
            tz.parse::<chrono_tz::Tz>()
                .map_err(|_| StatusCode::BAD_REQUEST)?;
            tz.to_string()
        }
        _ => "America/Los_Angeles".to_string(),
    };

    // The user record must exist before the membership is indexed on it.
    db::touch_user(
        &state.firestore_db,
        &user.id,
        &user.email,
        user.name.as_deref(),
    )
    .await
    .map_err(internal("Failed to record user"))?;

    let now = Utc::now();
    let org = db::Org {
        id: new_org_id(name),
        name: name.to_string(),
        timezone: timezone.clone(),
        created_by: user.id.clone(),
        created_at: now,
        billing: db::OrgBilling::default(),
    };
    let owner = db::Member {
        user_id: user.id.clone(),
        email: user.email.clone(),
        name: user.name.clone(),
        role: db::ROLE_OWNER.to_string(),
        joined_at: now,
    };
    let mut profile = state.template_profile(name);
    profile.timezone = timezone;

    db::create_org(&state.firestore_db, &org, &owner, &profile)
        .await
        .map_err(internal("Failed to create organization"))?;
    tracing::info!("Organization {} created by {}", org.id, user.email);

    Ok((
        StatusCode::CREATED,
        Json(OrgSummary {
            id: org.id,
            name: org.name,
            role: owner.role,
        }),
    ))
}

#[derive(Serialize)]
pub struct OrgDetails {
    pub id: String,
    pub name: String,
    pub timezone: String,
    pub role: String,
    pub phone_numbers: Vec<db::PhoneNumber>,
}

pub async fn get_org(ctx: OrgContext) -> Result<Json<OrgDetails>, StatusCode> {
    let org = db::get_org(ctx.db.global(), &ctx.org_id)
        .await
        .map_err(internal("Failed to load organization"))?
        .ok_or(StatusCode::NOT_FOUND)?;
    let phone_numbers = db::list_phone_numbers(&ctx.db)
        .await
        .map_err(internal("Failed to list phone numbers"))?;
    Ok(Json(OrgDetails {
        id: org.id,
        name: org.name,
        timezone: org.timezone,
        role: ctx.role,
        phone_numbers,
    }))
}

// --- Members ---

pub async fn list_members(ctx: OrgContext) -> Result<Json<Vec<db::Member>>, StatusCode> {
    let members = db::list_members(&ctx.db)
        .await
        .map_err(internal("Failed to list members"))?;
    Ok(Json(members))
}

/// Remove a member. Owners can remove anyone; anyone can remove themselves.
/// The last owner cannot go, or the organization would be unmanageable.
pub async fn remove_member(
    ctx: OrgContext,
    Path((_, user_id)): Path<(String, String)>,
) -> Result<StatusCode, StatusCode> {
    if user_id != ctx.user.id {
        ctx.require_owner()?;
    }
    let members = db::list_members(&ctx.db)
        .await
        .map_err(internal("Failed to list members"))?;
    let target = members
        .iter()
        .find(|m| m.user_id == user_id)
        .ok_or(StatusCode::NOT_FOUND)?;
    let other_owners = members
        .iter()
        .filter(|m| m.role == db::ROLE_OWNER && m.user_id != user_id)
        .count();
    if target.role == db::ROLE_OWNER && other_owners == 0 {
        return Err(StatusCode::CONFLICT);
    }
    db::remove_member(&ctx.db, &user_id)
        .await
        .map_err(internal("Failed to remove member"))?;
    Ok(StatusCode::NO_CONTENT)
}

// --- Invites ---

#[derive(Deserialize)]
pub struct CreateInviteRequest {
    pub email: String,
    pub role: Option<String>,
}

fn parse_role(role: Option<&str>) -> Result<String, StatusCode> {
    match role.unwrap_or(db::ROLE_MEMBER) {
        r @ (db::ROLE_OWNER | db::ROLE_MEMBER) => Ok(r.to_string()),
        _ => Err(StatusCode::BAD_REQUEST),
    }
}

pub async fn create_invite(
    ctx: OrgContext,
    Json(req): Json<CreateInviteRequest>,
) -> Result<(StatusCode, Json<db::Invite>), StatusCode> {
    ctx.require_owner()?;
    let email = req.email.trim().to_lowercase();
    if email.len() > 254 || !email.contains('@') || email.contains(char::is_whitespace) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let role = parse_role(req.role.as_deref())?;
    let org = db::get_org(ctx.db.global(), &ctx.org_id)
        .await
        .map_err(internal("Failed to load organization"))?
        .ok_or(StatusCode::NOT_FOUND)?;

    let now = Utc::now();
    let invite = db::Invite {
        // The token is the whole secret of the invite link.
        token: db::random_hex(24),
        org_id: ctx.org_id.clone(),
        org_name: org.name,
        email,
        role,
        invited_by: ctx.user.email.clone(),
        created_at: now,
        expires_at: now + Duration::days(INVITE_TTL_DAYS),
        accepted_at: None,
    };
    db::create_invite(ctx.db.global(), &invite)
        .await
        .map_err(internal("Failed to create invite"))?;
    Ok((StatusCode::CREATED, Json(invite)))
}

pub async fn list_invites(ctx: OrgContext) -> Result<Json<Vec<db::Invite>>, StatusCode> {
    ctx.require_owner()?;
    let invites = db::list_pending_invites(&ctx.db)
        .await
        .map_err(internal("Failed to list invites"))?;
    Ok(Json(invites))
}

pub async fn revoke_invite(
    ctx: OrgContext,
    Path((_, token)): Path<(String, String)>,
) -> Result<StatusCode, StatusCode> {
    ctx.require_owner()?;
    let invite = db::get_invite(ctx.db.global(), &token)
        .await
        .map_err(internal("Failed to load invite"))?
        .filter(|i| i.org_id == ctx.org_id)
        .ok_or(StatusCode::NOT_FOUND)?;
    db::delete_invite(ctx.db.global(), &invite.token)
        .await
        .map_err(internal("Failed to delete invite"))?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize)]
pub struct InvitePreview {
    pub org_name: String,
    pub email: String,
    pub role: String,
    pub expires_at: DateTime<Utc>,
    /// Whether the signed-in account is the one the invite was sent to.
    pub for_you: bool,
}

/// An invite that can still be used, or the reason it cannot.
async fn usable_invite(state: &AppState, token: &str) -> Result<db::Invite, StatusCode> {
    let invite = db::get_invite(&state.firestore_db, token)
        .await
        .map_err(internal("Failed to load invite"))?
        .ok_or(StatusCode::NOT_FOUND)?;
    if invite.accepted_at.is_some() || invite.expires_at < Utc::now() {
        return Err(StatusCode::GONE);
    }
    Ok(invite)
}

pub async fn preview_invite(
    State(state): State<Arc<AppState>>,
    user: AuthUser,
    Path(token): Path<String>,
) -> Result<Json<InvitePreview>, StatusCode> {
    let invite = usable_invite(&state, &token).await?;
    Ok(Json(InvitePreview {
        for_you: invite.email == user.email,
        org_name: invite.org_name,
        email: invite.email,
        role: invite.role,
        expires_at: invite.expires_at,
    }))
}

/// Join the inviting organization. The invite is bound to an email address:
/// holding the link is not enough, the signed-in Google account must match.
pub async fn accept_invite(
    State(state): State<Arc<AppState>>,
    user: AuthUser,
    Path(token): Path<String>,
) -> Result<Json<OrgSummary>, StatusCode> {
    let mut invite = usable_invite(&state, &token).await?;
    if invite.email != user.email {
        return Err(StatusCode::FORBIDDEN);
    }
    let odb = state
        .org_db(&invite.org_id)
        .map_err(|_| StatusCode::NOT_FOUND)?;

    db::touch_user(
        &state.firestore_db,
        &user.id,
        &user.email,
        user.name.as_deref(),
    )
    .await
    .map_err(internal("Failed to record user"))?;

    // Mark the invite used first: if the membership write then fails the
    // invite is spent and must be re-issued, which is the safe direction.
    invite.accepted_at = Some(Utc::now());
    db::update_invite(&state.firestore_db, &invite)
        .await
        .map_err(internal("Failed to update invite"))?;

    // Accepting never lowers the role of someone who is already in.
    let existing = db::get_member(&odb, &user.id)
        .await
        .map_err(internal("Failed to load membership"))?;
    let role = match existing {
        Some(m) if m.role == db::ROLE_OWNER => m.role,
        _ => invite.role.clone(),
    };
    let member = db::Member {
        user_id: user.id.clone(),
        email: user.email.clone(),
        name: user.name.clone(),
        role: role.clone(),
        joined_at: Utc::now(),
    };
    db::put_member(&odb, &member)
        .await
        .map_err(internal("Failed to add member"))?;
    tracing::info!("{} joined organization {}", user.email, invite.org_id);

    Ok(Json(OrgSummary {
        id: invite.org_id,
        name: invite.org_name,
        role,
    }))
}

// --- API tokens (Bluetooth bridge, test harness) ---

#[derive(Deserialize)]
pub struct CreateApiTokenRequest {
    pub name: String,
}

#[derive(Serialize)]
pub struct CreatedApiToken {
    pub id: String,
    pub name: String,
    /// Shown once; only its id is stored.
    pub token: String,
}

pub async fn create_api_token(
    State(state): State<Arc<AppState>>,
    ctx: OrgContext,
    Json(req): Json<CreateApiTokenRequest>,
) -> Result<(StatusCode, Json<CreatedApiToken>), StatusCode> {
    ctx.require_owner()?;
    let name = req.name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_LEN {
        return Err(StatusCode::BAD_REQUEST);
    }
    let record = db::ApiToken {
        id: db::random_hex(8),
        name: name.to_string(),
        created_by: ctx.user.email.clone(),
        created_at: Utc::now(),
        revoked: false,
    };
    db::put_api_token(&ctx.db, &record)
        .await
        .map_err(internal("Failed to store API token"))?;
    let token = state.signer.sign(&Claims::Api {
        org_id: ctx.org_id.clone(),
        token_id: record.id.clone(),
    });
    Ok((
        StatusCode::CREATED,
        Json(CreatedApiToken {
            id: record.id,
            name: record.name,
            token,
        }),
    ))
}

pub async fn list_api_tokens(ctx: OrgContext) -> Result<Json<Vec<db::ApiToken>>, StatusCode> {
    ctx.require_owner()?;
    let tokens = db::list_api_tokens(&ctx.db)
        .await
        .map_err(internal("Failed to list API tokens"))?;
    Ok(Json(tokens))
}

pub async fn revoke_api_token(
    ctx: OrgContext,
    Path((_, token_id)): Path<(String, String)>,
) -> Result<StatusCode, StatusCode> {
    ctx.require_owner()?;
    let mut record = db::get_api_token(&ctx.db, &token_id)
        .await
        .map_err(internal("Failed to load API token"))?
        .ok_or(StatusCode::NOT_FOUND)?;
    record.revoked = true;
    db::put_api_token(&ctx.db, &record)
        .await
        .map_err(internal("Failed to revoke API token"))?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn org_ids_are_slugs_with_a_random_suffix() {
        let id = new_org_id("Creative Captains, Inc.");
        assert!(id.starts_with("creative-captains-inc-"), "{id}");
        assert!(db::is_valid_id(&id));
        assert_ne!(id, new_org_id("Creative Captains, Inc."));
    }

    #[test]
    fn org_ids_survive_names_with_nothing_usable() {
        let id = new_org_id("  ¡¡¡  ");
        assert!(id.starts_with("org-"), "{id}");
        assert!(db::is_valid_id(&id));
    }

    #[test]
    fn only_known_roles_are_accepted() {
        assert_eq!(parse_role(None).unwrap(), "member");
        assert_eq!(parse_role(Some("owner")).unwrap(), "owner");
        assert!(parse_role(Some("admin")).is_err());
    }
}
