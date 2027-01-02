use std::sync::Arc;

use axum::Router;
use axum::http::{HeaderName, Method};
use axum::middleware;
use axum::routing::{any, delete, get, post};
use tokio::net::TcpListener;
use tower_http::cors::{AllowOrigin, CorsLayer};

use steve_assist::handlers;
use steve_assist::services;
use steve_assist::state::AppState;

#[tokio::main]
async fn main() {
    dotenvy::dotenv().ok();
    tracing_subscriber::fmt::init();

    let state = Arc::new(AppState::new().await);
    let port = state.server_port;

    // Spawn background scheduler for outbound call assignments. A second
    // instance on the same Firestore (a local benchmark server) must not run
    // it, or both would dial the same assignments: SCHEDULER=off skips it.
    if std::env::var("SCHEDULER").is_ok_and(|v| v.eq_ignore_ascii_case("off")) {
        tracing::info!("Assignment scheduler disabled (SCHEDULER=off)");
    } else {
        let scheduler_state = state.clone();
        tokio::spawn(async move {
            services::scheduler::run(scheduler_state).await;
        });
    }

    // Browser origin of the dashboard frontend; each deployment (Cloud Run, Nebius VM)
    // serves its dashboard from a different host.
    let dashboard_origin = state.dashboard_origin.clone();
    tracing::info!(
        "Billing: {}",
        if state.billing_enabled() {
            "Stripe"
        } else {
            "off (no STRIPE_API_KEY)"
        }
    );
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::exact(dashboard_origin.parse().unwrap_or_else(
            |e| panic!("invalid DASHBOARD_ORIGIN {dashboard_origin:?}: {e}"),
        )))
        .allow_methods([
            Method::GET,
            Method::PUT,
            Method::POST,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([
            HeaderName::from_static("content-type"),
            HeaderName::from_static("authorization"),
        ]);

    // Everything a member does inside one organization. Handlers reach the
    // organization's data only through the `OrgContext` extractor, which
    // checks membership.
    let org_routes = Router::new()
        .route("/", get(handlers::orgs::get_org))
        .route("/members", get(handlers::orgs::list_members))
        .route("/members/:user_id", delete(handlers::orgs::remove_member))
        .route(
            "/invites",
            get(handlers::orgs::list_invites).post(handlers::orgs::create_invite),
        )
        .route("/invites/:token", delete(handlers::orgs::revoke_invite))
        .route(
            "/api-tokens",
            get(handlers::orgs::list_api_tokens).post(handlers::orgs::create_api_token),
        )
        .route(
            "/api-tokens/:token_id",
            delete(handlers::orgs::revoke_api_token),
        )
        .route("/sessions", get(handlers::api::list_sessions))
        .route(
            "/profiles",
            get(handlers::api::list_profiles).post(handlers::api::create_profile),
        )
        .route(
            "/profiles/:profile_id",
            get(handlers::api::get_profile)
                .put(handlers::api::update_profile)
                .delete(handlers::api::delete_profile),
        )
        .route(
            "/assignments",
            get(handlers::api::list_assignments).post(handlers::api::create_assignment),
        )
        .route(
            "/assignments/:id",
            get(handlers::api::get_assignment)
                .put(handlers::api::update_assignment)
                .delete(handlers::api::delete_assignment),
        )
        .route("/calendar/status", get(handlers::api::list_calendar_status))
        .route("/calendar/reauth", post(handlers::api::calendar_reauth_url))
        .route("/bot-groups", get(handlers::api::list_bot_groups))
        .route("/billing", get(handlers::billing::get_billing))
        .route("/billing/usage", get(handlers::billing::get_usage))
        .route(
            "/billing/checkout",
            post(handlers::billing::create_checkout),
        )
        .route("/billing/portal", post(handlers::billing::create_portal));

    let api_routes = Router::new()
        .route("/api/me", get(handlers::orgs::me))
        .route("/api/orgs", post(handlers::orgs::create_org))
        .route("/api/invites/:token", get(handlers::orgs::preview_invite))
        .route(
            "/api/invites/:token/accept",
            post(handlers::orgs::accept_invite),
        )
        .route("/api/voices", get(handlers::api::list_voices))
        .nest("/api/orgs/:org_id", org_routes)
        .route_layer(middleware::from_fn(handlers::auth::require_auth));

    // Webhooks only Twilio may call: each request must carry a valid
    // X-Twilio-Signature.
    let twilio_routes = Router::new()
        .route(
            "/incoming-call",
            post(handlers::incoming_call::incoming_call),
        )
        .route(
            "/outbound-call",
            post(handlers::outbound_call::outbound_call),
        )
        .route(
            "/outbound-call-status",
            post(handlers::outbound_call::outbound_call_status),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            steve_assist::twilio::signature::require_twilio_signature,
        ));

    // The public demo on the landing page: its own CORS, for the pages named
    // in DEMO_ORIGINS. Without that variable the route answers 404.
    let demo_origins: Vec<axum::http::HeaderValue> = state
        .demo
        .as_ref()
        .map(|g| {
            tracing::info!(
                "Demo calls: on for {:?}, {}s per call",
                g.limits.origins,
                g.limits.max_call.as_secs()
            );
            g.limits
                .origins
                .iter()
                .map(|o| {
                    o.parse()
                        .unwrap_or_else(|e| panic!("invalid origin {o:?} in DEMO_ORIGINS: {e}"))
                })
                .collect()
        })
        .unwrap_or_default();
    let demo_routes = Router::new()
        .route("/demo/session", post(handlers::demo::create_session))
        .route("/demo/onboarding", post(handlers::demo::request_onboarding))
        .with_state(state.clone())
        .layer(
            CorsLayer::new()
                .allow_origin(AllowOrigin::list(demo_origins))
                .allow_methods([Method::POST, Method::OPTIONS])
                .allow_headers([HeaderName::from_static("content-type")]),
        );

    let app = Router::new()
        .route("/media-stream", any(handlers::media_stream::media_stream))
        // Authenticated by Stripe's signature over the raw body.
        .route("/stripe/webhook", post(handlers::billing::webhook))
        .route("/auth/google/start", get(handlers::google_auth::start))
        .route(
            "/auth/google/callback",
            get(handlers::google_auth::callback),
        )
        .merge(twilio_routes)
        .merge(api_routes)
        .with_state(state)
        .layer(cors)
        .merge(demo_routes);

    let listener = TcpListener::bind(format!("0.0.0.0:{port}"))
        .await
        .expect("Failed to bind to port");

    tracing::info!("Server running on port {port}");
    // Handlers that limit by address (the demo) read the peer address.
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await
    .expect("Server error");
}
