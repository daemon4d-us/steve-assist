//! `POST /demo/session`: a landing-page visitor asks for one demo call.
//!
//! The only public, unauthenticated endpoint that leads to a conversation.
//! It hands out a short-lived token for `/media-stream` after the limits in
//! `services/demo.rs` allow it; the call itself is checked again when the
//! stream opens.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use axum::Json;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;

use crate::services::demo::{self, Denied};
use crate::services::tokens::Claims;
use crate::state::AppState;

#[derive(Deserialize)]
pub struct SessionRequest {
    role: String,
}

fn refusal(status: StatusCode, code: &str, message: &str) -> Response {
    (status, Json(json!({ "error": code, "message": message }))).into_response()
}

pub async fn create_session(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<SessionRequest>,
) -> Response {
    let Some(guard) = state.demo.as_ref() else {
        return refusal(
            StatusCode::NOT_FOUND,
            "unavailable",
            "The demo is not available.",
        );
    };
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    if !guard.origin_allowed(origin) {
        return refusal(
            StatusCode::FORBIDDEN,
            "forbidden",
            "The demo cannot be used from this page.",
        );
    }
    let Some(role) = demo::role(&req.role) else {
        return refusal(StatusCode::BAD_REQUEST, "unknown_role", "Unknown demo.");
    };

    let ip = demo::ip_key(demo::client_ip(
        &headers,
        peer.ip(),
        guard.limits.proxy_hops,
    ));
    let call_id = match guard.admit(&ip, role, Instant::now()) {
        Ok(id) => id,
        Err(denied) => {
            tracing::info!("Demo call refused for {ip}: {denied:?}");
            return match denied {
                Denied::RateLimited(wait) => {
                    let minutes = wait.as_secs().div_ceil(60).max(1);
                    let when = if minutes > 90 {
                        "tomorrow".to_string()
                    } else {
                        format!("in about {minutes} minutes")
                    };
                    let mut res = refusal(
                        StatusCode::TOO_MANY_REQUESTS,
                        "rate_limited",
                        &format!("You have used your demo calls for now. Try again {when}."),
                    );
                    if let Ok(v) = wait.as_secs().max(1).to_string().parse() {
                        res.headers_mut().insert(header::RETRY_AFTER, v);
                    }
                    res
                }
                Denied::Busy => refusal(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "busy",
                    "All demo lines are busy right now. Try again in a few minutes.",
                ),
                Denied::BudgetSpent => refusal(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "budget_spent",
                    "The demo has had a busy day and is resting. Try again tomorrow.",
                ),
            };
        }
    };

    tracing::info!("Demo call {call_id} admitted: role={} ip={ip}", role.id);
    let token = state.signer.sign(&Claims::Demo {
        call_id,
        exp: chrono::Utc::now().timestamp() + demo::TOKEN_TTL.as_secs() as i64,
    });
    Json(json!({
        "token": token,
        "maxSeconds": guard.limits.max_call.as_secs(),
        "business": role.business,
        "agentName": role.agent_name,
    }))
    .into_response()
}
