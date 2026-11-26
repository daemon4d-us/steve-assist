use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::handlers::auth::OrgContext;
use crate::services::tokens::{Claims, OAUTH_STATE_TTL_SECS};
use crate::services::{db, elevenlabs, google_calendar};
use crate::state::AppState;

// --- Sessions API ---

#[derive(Serialize)]
pub struct SessionSummary {
    pub call_sid: String,
    pub caller_phone: String,
    pub caller_name: Option<String>,
    pub direction: String,
    pub started_at: DateTime<Utc>,
    pub duration_seconds: Option<i64>,
    pub summary: Option<String>,
}

pub async fn list_sessions(ctx: OrgContext) -> Result<Json<Vec<SessionSummary>>, StatusCode> {
    let sessions = db::list_sessions(&ctx.db, 50).await.map_err(|e| {
        tracing::error!("Failed to list sessions: {e}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    let summaries = sessions
        .into_iter()
        .map(|s| SessionSummary {
            call_sid: s.call_sid,
            caller_phone: s.caller_phone,
            caller_name: s.caller_name,
            direction: s.direction,
            started_at: s.started_at,
            duration_seconds: s.ended_at.map(|end| (end - s.started_at).num_seconds()),
            summary: s.summary,
        })
        .collect();

    Ok(Json(summaries))
}

// --- Profiles API ---

#[derive(Serialize)]
pub struct ProfileListItem {
    pub id: String,
    pub agent_name: String,
    pub model: String,
    pub max_tokens: u32,
    pub voice_id: Option<String>,
}

pub async fn list_profiles(ctx: OrgContext) -> Result<Json<Vec<ProfileListItem>>, StatusCode> {
    let profiles = db::list_profiles(&ctx.db).await.map_err(|e| {
        tracing::error!("Failed to list profiles: {e}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    let items = profiles
        .into_iter()
        .map(|(id, p)| ProfileListItem {
            id,
            agent_name: p.agent_name,
            model: p.model,
            max_tokens: p.max_tokens,
            voice_id: p.voice_id,
        })
        .collect();

    Ok(Json(items))
}

pub async fn get_profile(
    ctx: OrgContext,
    Path((_, profile_id)): Path<(String, String)>,
) -> Result<Json<db::AgentProfile>, StatusCode> {
    let profile = db::get_agent_profile(&ctx.db, &profile_id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to get profile: {e}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?
        .ok_or(StatusCode::NOT_FOUND)?;

    Ok(Json(profile))
}

pub async fn update_profile(
    ctx: OrgContext,
    Path((_, profile_id)): Path<(String, String)>,
    Json(mut profile): Json<db::AgentProfile>,
) -> Result<StatusCode, StatusCode> {
    profile.agent_name = profile.agent_name.trim().to_string();
    profile.voice_id = profile
        .voice_id
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    db::update_profile(&ctx.db, &profile_id, &profile)
        .await
        .map_err(|e| {
            tracing::error!("Failed to update profile: {e}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    Ok(StatusCode::OK)
}

#[derive(Deserialize)]
pub struct CreateProfileRequest {
    pub id: String,
    /// Existing profile to copy; the organization's template when absent.
    pub copy_from: Option<String>,
}

pub async fn create_profile(
    State(state): State<Arc<AppState>>,
    ctx: OrgContext,
    Json(req): Json<CreateProfileRequest>,
) -> Result<StatusCode, StatusCode> {
    let id = req.id.trim();
    if !db::is_valid_id(id) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let internal = |e: db::DbError| {
        tracing::error!("Failed to create profile: {e}");
        StatusCode::INTERNAL_SERVER_ERROR
    };
    if db::get_agent_profile(&ctx.db, id)
        .await
        .map_err(internal)?
        .is_some()
    {
        return Err(StatusCode::CONFLICT);
    }
    let profile = match req.copy_from.as_deref().filter(|s| !s.is_empty()) {
        Some(source) => db::get_agent_profile(&ctx.db, source)
            .await
            .map_err(internal)?
            .ok_or(StatusCode::NOT_FOUND)?,
        None => {
            let org_name = db::get_org(ctx.db.global(), &ctx.org_id)
                .await
                .map_err(internal)?
                .map(|o| o.name)
                .unwrap_or_default();
            state.template_profile(&org_name)
        }
    };
    db::update_profile(&ctx.db, id, &profile)
        .await
        .map_err(internal)?;
    Ok(StatusCode::CREATED)
}

pub async fn delete_profile(
    ctx: OrgContext,
    Path((_, profile_id)): Path<(String, String)>,
) -> Result<StatusCode, StatusCode> {
    // Calls fall back to the default profile, so it has to stay.
    if profile_id == db::DEFAULT_PROFILE_ID {
        return Err(StatusCode::CONFLICT);
    }
    db::delete_profile(&ctx.db, &profile_id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to delete profile: {e}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    Ok(StatusCode::NO_CONTENT)
}

// --- Voices API ---

/// The ElevenLabs voices the dashboard's voice picker offers.
/// Errors come back as 502 with a plain-text reason the dashboard can show,
/// e.g. an API key that lacks the `voices_read` permission.
pub async fn list_voices(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Vec<elevenlabs::Voice>>, (StatusCode, String)> {
    let voices = elevenlabs::list_voices(&state.elevenlabs_api_key)
        .await
        .map_err(|e| {
            tracing::error!("Failed to list ElevenLabs voices: {e}");
            (
                StatusCode::BAD_GATEWAY,
                elevenlabs::describe_error(e.as_ref()),
            )
        })?;
    Ok(Json(voices))
}

// --- Assignments API ---

#[derive(Deserialize)]
pub struct CreateAssignmentRequest {
    pub objective: String,
    pub profile_id: String,
    pub scheduled_at: DateTime<Utc>,
    pub contacts: Vec<CreateAssignmentContact>,
}

#[derive(Deserialize)]
pub struct CreateAssignmentContact {
    pub phone: String,
    pub name: Option<String>,
}

#[derive(Serialize)]
pub struct CreateAssignmentResponse {
    pub id: String,
}

pub async fn list_assignments(ctx: OrgContext) -> Result<Json<Vec<db::Assignment>>, StatusCode> {
    let assignments = db::list_assignments(&ctx.db, 50).await.map_err(|e| {
        tracing::error!("Failed to list assignments: {e}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    Ok(Json(assignments))
}

pub async fn create_assignment(
    ctx: OrgContext,
    Json(req): Json<CreateAssignmentRequest>,
) -> Result<(StatusCode, Json<CreateAssignmentResponse>), StatusCode> {
    let contacts = req
        .contacts
        .into_iter()
        .map(|c| db::AssignmentContact {
            phone: c.phone,
            name: c.name,
            status: "pending".to_string(),
            attempts: 0,
            last_attempt_at: None,
            call_sid: None,
            error: None,
        })
        .collect();

    let assignment = db::Assignment {
        id: String::new(),
        objective: req.objective,
        profile_id: req.profile_id,
        scheduled_at: req.scheduled_at,
        status: "pending".to_string(),
        created_at: Utc::now(),
        contacts,
    };

    let id = db::create_assignment(&ctx.db, &assignment)
        .await
        .map_err(|e| {
            tracing::error!("Failed to create assignment: {e}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    Ok((StatusCode::CREATED, Json(CreateAssignmentResponse { id })))
}

pub async fn get_assignment(
    ctx: OrgContext,
    Path((_, id)): Path<(String, String)>,
) -> Result<Json<db::Assignment>, StatusCode> {
    let assignment = db::get_assignment(&ctx.db, &id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to get assignment: {e}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?
        .ok_or(StatusCode::NOT_FOUND)?;

    Ok(Json(assignment))
}

pub async fn update_assignment(
    ctx: OrgContext,
    Path((_, id)): Path<(String, String)>,
    Json(assignment): Json<db::Assignment>,
) -> Result<StatusCode, StatusCode> {
    db::update_assignment(&ctx.db, &id, &assignment)
        .await
        .map_err(|e| {
            tracing::error!("Failed to update assignment: {e}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    Ok(StatusCode::OK)
}

pub async fn delete_assignment(
    ctx: OrgContext,
    Path((_, id)): Path<(String, String)>,
) -> Result<StatusCode, StatusCode> {
    db::delete_assignment(&ctx.db, &id).await.map_err(|e| {
        tracing::error!("Failed to delete assignment: {e}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    Ok(StatusCode::OK)
}

// --- Bot call groups API ---

pub async fn list_bot_groups(ctx: OrgContext) -> Result<Json<Vec<db::BotCallGroup>>, StatusCode> {
    let groups = db::list_bot_groups(&ctx.db).await.map_err(|e| {
        tracing::error!("Failed to list bot groups: {e}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    Ok(Json(groups))
}

// --- Calendar API ---

#[derive(Serialize)]
pub struct CalendarStatus {
    pub label: String,
    pub account_email: Option<String>,
    pub valid: bool,
    pub error: Option<String>,
    pub expires_at: DateTime<Utc>,
    pub calendar_count: usize,
}

#[derive(Serialize)]
pub struct CalendarConfigStatus {
    pub configured: bool,
    pub accounts: Vec<CalendarStatus>,
}

pub async fn list_calendar_status(
    State(state): State<Arc<AppState>>,
    ctx: OrgContext,
) -> Result<Json<CalendarConfigStatus>, StatusCode> {
    let Some(cfg) = state.google_oauth.as_ref() else {
        return Ok(Json(CalendarConfigStatus {
            configured: false,
            accounts: Vec::new(),
        }));
    };

    let tokens = db::list_calendar_tokens(&ctx.db).await.map_err(|e| {
        tracing::error!("Failed to list calendar tokens: {e}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    let mut accounts = Vec::with_capacity(tokens.len());
    for t in tokens {
        let result = google_calendar::validate_refresh_token(
            &cfg.client_id,
            &cfg.client_secret,
            &t.refresh_token,
        )
        .await;
        let (valid, error) = match result {
            Ok(()) => (true, None),
            Err(e) => (false, Some(e)),
        };
        accounts.push(CalendarStatus {
            label: t.label,
            account_email: t.account_email,
            valid,
            error,
            expires_at: t.expires_at,
            calendar_count: t.calendar_ids.len(),
        });
    }

    Ok(Json(CalendarConfigStatus {
        configured: true,
        accounts,
    }))
}

#[derive(Deserialize)]
pub struct CalendarReauthRequest {
    pub label: String,
}

#[derive(Serialize)]
pub struct CalendarReauthResponse {
    pub url: String,
}

pub async fn calendar_reauth_url(
    State(state): State<Arc<AppState>>,
    ctx: OrgContext,
    Json(req): Json<CalendarReauthRequest>,
) -> Result<Json<CalendarReauthResponse>, StatusCode> {
    let Some(cfg) = state.google_oauth.as_ref() else {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    ctx.require_owner()?;
    if !db::is_valid_id(&req.label) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let oauth_state = state.signer.sign(&Claims::OauthState {
        org_id: ctx.org_id.clone(),
        label: req.label.clone(),
        exp: Utc::now().timestamp() + OAUTH_STATE_TTL_SECS,
    });

    let url = url::Url::parse_with_params(
        "https://accounts.google.com/o/oauth2/v2/auth",
        &[
            ("client_id", cfg.client_id.as_str()),
            ("redirect_uri", cfg.redirect_uri.as_str()),
            ("response_type", "code"),
            ("scope", google_calendar::SCOPES),
            ("access_type", "offline"),
            ("prompt", "consent"),
            ("state", oauth_state.as_str()),
        ],
    )
    .map_err(|e| {
        tracing::error!("Failed to build auth URL: {e}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    Ok(Json(CalendarReauthResponse { url: url.into() }))
}
