//! The landing page's two public endpoints.
//!
//! `POST /demo/session`: a visitor asks for one demo call. The only public,
//! unauthenticated endpoint that leads to a conversation. It hands out a
//! short-lived token for `/media-stream` after the limits in
//! `services/demo.rs` allow it; the call itself is checked again when the
//! stream opens.
//!
//! `POST /demo/onboarding`: a visitor asks for an onboarding call with the
//! page's form. It emails the team what the demo agent's
//! `request_onboarding_call` tool emails (`services/leads.rs`), under limits
//! of its own.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use axum::Json;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::services::demo::{self, Denied};
use crate::services::leads::{Lead, LeadSource, TEAM_ADDRESS};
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

/// `POST /demo/onboarding`: the landing page's request form. The body has
/// the fields of [`Lead::parse`], plus `website`, which the page hides from
/// people: whatever fills it in is not one.
pub async fn request_onboarding(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(form): Json<Value>,
) -> Response {
    onboarding_response(state.demo.as_ref(), peer, &headers, &form).await
}

/// [`request_onboarding`] without the server around it.
async fn onboarding_response(
    guard: Option<&Arc<demo::DemoGuard>>,
    peer: SocketAddr,
    headers: &HeaderMap,
    form: &Value,
) -> Response {
    let unavailable = || {
        refusal(
            StatusCode::NOT_FOUND,
            "unavailable",
            &format!("Requests cannot be taken here right now. Please write to {TEAM_ADDRESS}."),
        )
    };
    let Some(guard) = guard else {
        return unavailable();
    };
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    if !guard.origin_allowed(origin) {
        return refusal(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Requests cannot be sent from this page.",
        );
    }
    let Some(mailer) = guard.mailer() else {
        return unavailable();
    };
    let ip = demo::ip_key(demo::client_ip(headers, peer.ip(), guard.limits.proxy_hops));
    // A bot is told what a person would be, and nothing is sent.
    if form["website"]
        .as_str()
        .is_some_and(|v| !v.trim().is_empty())
    {
        tracing::info!("Onboarding form from {ip} dropped: the hidden field was filled in");
        return Json(json!({ "sent": true })).into_response();
    }
    let lead = match Lead::parse(form) {
        Ok(lead) => lead,
        Err(e) => return refusal(StatusCode::BAD_REQUEST, "invalid", &e.for_visitor()),
    };
    if let Err(denied) = guard.admit_request(&ip, Instant::now()) {
        tracing::warn!("Onboarding form from {ip} refused: {denied:?}");
        return refusal(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            &format!(
                "We cannot take more requests from here right now. Please write to {TEAM_ADDRESS}."
            ),
        );
    }
    match mailer.send(&lead, LeadSource::Form).await {
        Ok(()) => {
            tracing::info!("Onboarding request from the form sent (ip={ip})");
            Json(json!({ "sent": true })).into_response()
        }
        Err(e) => {
            // The email is the only record, so keep the request in the log.
            tracing::error!("Onboarding request from the form was NOT sent ({e}): {lead:?}");
            refusal(
                StatusCode::BAD_GATEWAY,
                "not_sent",
                &format!("Your request could not be sent. Please write to {TEAM_ADDRESS}."),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::demo::{DemoGuard, DemoLimits};
    use crate::services::leads::{LeadMailer, fake_smtp};

    const PAGE: &str = "https://example.test";

    fn guard(mailer: Option<LeadMailer>) -> Arc<DemoGuard> {
        DemoGuard::new(
            DemoLimits {
                origins: vec![PAGE.into()],
                proxy_hops: 0,
                requests_per_ip_hour: 2,
                ..DemoLimits::default()
            },
            mailer.map(Arc::new),
        )
    }

    fn mailer(port: u16) -> LeadMailer {
        LeadMailer::unencrypted("127.0.0.1", port, "agent@example.test", TEAM_ADDRESS)
    }

    fn form() -> Value {
        json!({
            "name": "Ana Lopez",
            "email": "ana@lopezauto.com",
            "phone": "",
            "company": "Lopez Auto",
            "business_type": "mobile mechanic",
            "website": "",
        })
    }

    /// Post `form` from the page at `origin` and the address 1.2.3.<host>.
    async fn post(
        guard: Option<&Arc<DemoGuard>>,
        origin: &str,
        host: u8,
        form: &Value,
    ) -> (StatusCode, Value) {
        let mut headers = HeaderMap::new();
        headers.insert(header::ORIGIN, origin.parse().unwrap());
        let peer = SocketAddr::from(([1, 2, 3, host], 40000));
        let res = onboarding_response(guard, peer, &headers, form).await;
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn the_form_sends_the_same_email_as_the_demo_agent() {
        let (port, received) = fake_smtp::start().await;
        let g = guard(Some(mailer(port)));
        let (status, body) = post(Some(&g), PAGE, 4, &form()).await;
        assert_eq!(
            (status, &body["sent"]),
            (StatusCode::OK, &json!(true)),
            "{body}"
        );

        let mail = received.await.unwrap();
        assert!(
            mail.contains("RCPT TO:<hello@creativecaptains.com>"),
            "{mail}"
        );
        assert!(
            mail.contains("Subject: Onboarding call request: Lopez Auto (Ana Lopez)"),
            "{mail}"
        );
        assert!(mail.contains("Reply-To: ana@lopezauto.com"), "{mail}");
        assert!(mail.contains("Type of business: mobile mechanic"), "{mail}");
        assert!(mail.contains("Source: the request form"), "{mail}");
    }

    #[tokio::test]
    async fn the_form_refuses_what_it_should() {
        // Nothing listens here: a request that got as far as the mail server
        // answers 502, so anything else below never reached it.
        let dead = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let g = guard(Some(mailer(dead)));

        // Another page, and a server without the demo or without email.
        let (status, _) = post(Some(&g), "https://evil.test", 4, &form()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, body) = post(None, PAGE, 4, &form()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body["message"].as_str().unwrap().contains(TEAM_ADDRESS));
        let (status, _) = post(Some(&guard(None)), PAGE, 4, &form()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Incomplete or mistyped: the visitor is told, and it costs no quota.
        for _ in 0..5 {
            let mut bad = form();
            bad["email"] = json!("ana@lopezauto");
            let (status, body) = post(Some(&g), PAGE, 4, &bad).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(body["message"].as_str().unwrap().contains("email address"));
        }
        let (status, body) = post(Some(&g), PAGE, 4, &json!({ "name": "Ana" })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            body["message"]
                .as_str()
                .unwrap()
                .contains("your company's name")
        );

        // A bot that fills in the hidden field hears "sent"; nothing is.
        let mut bot = form();
        bot["website"] = json!("https://spam.example");
        let (status, body) = post(Some(&g), PAGE, 4, &bot).await;
        assert_eq!((status, &body["sent"]), (StatusCode::OK, &json!(true)));

        // The mail server is down: not reported as sent.
        let (status, body) = post(Some(&g), PAGE, 4, &form()).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        assert!(body["message"].as_str().unwrap().contains(TEAM_ADDRESS));

        // Two an hour from one address in this test; others are unaffected.
        let (status, _) = post(Some(&g), PAGE, 4, &form()).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        let (status, body) = post(Some(&g), PAGE, 4, &form()).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        let (status, _) = post(Some(&g), PAGE, 5, &form()).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
    }
}
