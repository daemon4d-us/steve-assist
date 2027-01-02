//! The landing page's own service: demo calls and onboarding requests.
//!
//! A visitor of the landing page can talk to the agent from the browser and
//! ask for an onboarding call, by voice or with a form. This service owns
//! both: who may call and for how long (`demo.rs`), what the agent plays and
//! its canned tools, and what happens to a request (`leads.rs`).
//!
//! It does not hold a conversation itself. Each demo call is relayed to Steve
//! (`relay.rs`), which runs it as an evaluation call: this service supplies
//! the scenario and answers the tool calls, Steve listens, thinks and speaks.

use std::sync::Arc;

use axum::Router;
use axum::http::{HeaderName, HeaderValue, Method};
use axum::routing::{get, post};
use tower_http::cors::{AllowOrigin, CorsLayer};

pub mod demo;
pub mod handlers;
pub mod leads;
pub mod relay;

/// What every request of the service shares.
pub struct App {
    /// Admission control, and the mailer for onboarding requests.
    pub guard: Arc<demo::DemoGuard>,
    /// Where demo calls are run.
    pub steve: relay::SteveLink,
}

/// The service's routes. Serve them with connect info: the limits are by
/// address (`into_make_service_with_connect_info::<SocketAddr>()`).
pub fn router(app: Arc<App>) -> Router {
    let origins: Vec<HeaderValue> = app
        .guard
        .limits
        .origins
        .iter()
        .map(|o| {
            o.parse()
                .unwrap_or_else(|e| panic!("invalid origin {o:?} in DEMO_ORIGINS: {e}"))
        })
        .collect();
    // Browsers ask before posting JSON from another origin. The stream is a
    // WebSocket, which has no such check: the handler reads its Origin.
    let posts = Router::new()
        .route("/demo/session", post(handlers::create_session))
        .route("/demo/onboarding", post(handlers::request_onboarding))
        .layer(
            CorsLayer::new()
                .allow_origin(AllowOrigin::list(origins))
                .allow_methods([Method::POST, Method::OPTIONS])
                .allow_headers([HeaderName::from_static("content-type")]),
        );
    Router::new()
        .route("/demo/stream", get(relay::stream))
        .route("/healthz", get(|| async { "ok" }))
        .merge(posts)
        .with_state(app)
}
