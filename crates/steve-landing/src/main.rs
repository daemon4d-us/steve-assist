use std::net::SocketAddr;
use std::sync::Arc;

use steve_landing::demo::{DemoGuard, DemoLimits};
use steve_landing::leads::{FirestoreLeads, LeadMailer, LeadStore};
use steve_landing::relay::SteveLink;
use steve_landing::{App, router};

#[tokio::main]
async fn main() {
    dotenvy::dotenv().ok();
    tracing_subscriber::fmt::init();

    let limits =
        DemoLimits::from_env().expect("DEMO_ORIGINS must name the pages that may use this service");
    let mailer = match LeadMailer::from_env() {
        Some(mailer) => {
            let store = FirestoreLeads::from_env().await;
            if store.is_none() {
                tracing::info!("No GCP_PROJECT_ID: onboarding requests are emailed, not recorded");
            }
            Some(match store {
                Some(store) => mailer.with_store(Arc::new(store) as Arc<dyn LeadStore>),
                None => mailer,
            })
        }
        None => {
            tracing::info!("No SMTP_HOST: no onboarding call is offered and the form is off");
            None
        }
    };
    tracing::info!(
        "Demo calls: on for {:?}, {}s per call",
        limits.origins,
        limits.max_call.as_secs()
    );
    let app = Arc::new(App {
        guard: DemoGuard::new(limits, mailer.map(Arc::new)),
        steve: SteveLink::from_env(),
    });

    let port: u16 = std::env::var("SERVER_PORT")
        .unwrap_or_else(|_| "8081".to_string())
        .trim()
        .parse()
        .expect("SERVER_PORT must be a valid port number");
    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{port}"))
        .await
        .expect("Failed to bind to port");
    tracing::info!("steve-landing running on port {port}");
    axum::serve(
        listener,
        router(app).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .expect("server error");
}
