use std::env;
use std::sync::Arc;

use firestore::FirestoreDb;

use crate::services::db::{self, AgentProfile, OrgDb};
use crate::services::demo::DemoGuard;
use crate::services::llm::{self, LlmProvider};
use crate::services::stripe::StripeClient;
use crate::services::tokens::Signer;

pub struct GoogleOAuthConfig {
    pub client_id: String,
    pub client_secret: String,
    pub redirect_uri: String,
    pub setup_secret: String,
}

pub struct AppState {
    pub llm: Arc<dyn LlmProvider>,
    pub elevenlabs_api_key: String,
    pub elevenlabs_voice_id: String,
    pub server_port: u16,
    pub firestore_db: FirestoreDb,
    pub memory_depth: u32,
    pub deepgram_api_key: Option<String>,
    /// Platform operators (`ALLOWED_EMAILS`). They may create organizations
    /// even while signup is closed.
    pub platform_admins: Vec<String>,
    /// `OPEN_SIGNUP=true`: any signed-in user may create an organization.
    pub open_signup: bool,
    /// Organization that answers calls to numbers with no `phone_numbers`
    /// entry (`DEFAULT_ORG_ID`). Unset means such calls are turned away.
    pub default_org_id: Option<String>,
    /// Signs stream tokens, API tokens and OAuth state.
    pub signer: Signer,
    pub twilio_account_sid: String,
    pub twilio_auth_token: String,
    pub twilio_phone_number: String,
    pub server_host: String,
    pub google_oauth: Option<GoogleOAuthConfig>,
    /// Browser origin of the dashboard (`DASHBOARD_ORIGIN`): the CORS origin
    /// and where Stripe sends people back to.
    pub dashboard_origin: String,
    /// Stripe billing. `None` (no `STRIPE_API_KEY`) means nothing is billed
    /// and no organization is ever limited.
    pub stripe: Option<StripeClient>,
    /// Public demo calls from the landing page and their limits. `None` (no
    /// `DEMO_ORIGINS`) means the demo is off.
    pub demo: Option<Arc<DemoGuard>>,
}

impl AppState {
    pub async fn new() -> Self {
        let gcp_project_id = env::var("GCP_PROJECT_ID").expect("GCP_PROJECT_ID must be set");

        let firestore_db = db::init(&gcp_project_id)
            .await
            .expect("Failed to initialize Firestore");

        tracing::info!("Firestore initialized for project {gcp_project_id}");

        let llm = llm::from_env();
        tracing::info!(
            "LLM provider: {} (default model {})",
            llm.name(),
            llm.default_model()
        );

        Self {
            llm,
            elevenlabs_api_key: env::var("ELEVENLABS_API_KEY")
                .expect("ELEVENLABS_API_KEY must be set"),
            elevenlabs_voice_id: env::var("ELEVENLABS_VOICE_ID")
                .expect("ELEVENLABS_VOICE_ID must be set"),
            server_port: env::var("SERVER_PORT")
                .unwrap_or_else(|_| "8080".to_string())
                .parse()
                .expect("SERVER_PORT must be a valid port number"),
            firestore_db,
            memory_depth: env::var("MEMORY_DEPTH")
                .unwrap_or_else(|_| "5".to_string())
                .parse()
                .expect("MEMORY_DEPTH must be a valid number"),
            deepgram_api_key: env::var("DEEPGRAM_API_KEY").ok(),
            twilio_account_sid: env::var("TWILIO_ACCOUNT_SID")
                .expect("TWILIO_ACCOUNT_SID must be set"),
            twilio_auth_token: env::var("TWILIO_AUTH_TOKEN")
                .expect("TWILIO_AUTH_TOKEN must be set"),
            twilio_phone_number: env::var("TWILIO_PHONE_NUMBER")
                .expect("TWILIO_PHONE_NUMBER must be set"),
            server_host: env::var("SERVER_HOST")
                .unwrap_or_else(|_| "steve.creativecaptains.com".to_string()),
            platform_admins: env::var("ALLOWED_EMAILS")
                .unwrap_or_default()
                .split(',')
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
            open_signup: env::var("OPEN_SIGNUP")
                .map(|v| matches!(v.trim().to_lowercase().as_str(), "1" | "true" | "yes"))
                .unwrap_or(false),
            default_org_id: env::var("DEFAULT_ORG_ID")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| db::is_valid_id(s)),
            signer: Signer::from_env(),
            google_oauth: load_google_oauth(),
            dashboard_origin: env::var("DASHBOARD_ORIGIN")
                .unwrap_or_else(|_| "https://dashboard.steve.creativecaptains.com".to_string())
                .trim_end_matches('/')
                .to_string(),
            stripe: StripeClient::from_env(),
            demo: DemoGuard::from_env(),
        }
    }
}

impl AppState {
    /// A Firestore handle scoped to one organization.
    pub fn org_db(&self, org_id: &str) -> db::DbResult<OrgDb> {
        OrgDb::new(&self.firestore_db, org_id)
    }

    /// The profile for a new organization, and the fallback for a call whose
    /// profile cannot be loaded. Uses the provider's default model so it
    /// works with whichever LLM this deployment runs.
    pub fn template_profile(&self, org_name: &str) -> AgentProfile {
        AgentProfile::template(org_name, self.llm.default_model())
    }

    pub fn is_platform_admin(&self, email: &str) -> bool {
        self.platform_admins.iter().any(|e| e == email)
    }

    pub fn may_create_org(&self, email: &str) -> bool {
        self.open_signup || self.is_platform_admin(email)
    }
}

fn load_google_oauth() -> Option<GoogleOAuthConfig> {
    let client_id = env::var("GOOGLE_OAUTH_CLIENT_ID").ok()?;
    let client_secret = env::var("GOOGLE_OAUTH_CLIENT_SECRET").ok()?;
    let redirect_uri = env::var("GOOGLE_OAUTH_REDIRECT_URI").ok()?;
    let setup_secret = env::var("GOOGLE_OAUTH_SETUP_SECRET").ok()?;
    if client_id.is_empty()
        || client_secret.is_empty()
        || redirect_uri.is_empty()
        || setup_secret.is_empty()
    {
        return None;
    }
    Some(GoogleOAuthConfig {
        client_id,
        client_secret,
        redirect_uri,
        setup_secret,
    })
}
