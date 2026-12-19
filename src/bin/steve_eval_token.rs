//! steve-eval-token: issue the organization API token a benchmark harness
//! (EVA-Bench's `steve` assistant server) uses to open evaluation-mode calls.
//!
//! Usage: steve-eval-token [--org <org-id>]
//!
//! Shares the server's environment (`GCP_PROJECT_ID`, `APP_SECRET` or
//! `TWILIO_AUTH_TOKEN`), records the token under `orgs/{org}/api_tokens/eva-bench`
//! (revoke it there or from the dashboard) and prints it on stdout.

use steve_assist::services::db::{self, OrgDb};
use steve_assist::services::tokens::{Claims, Signer};

const TOKEN_ID: &str = "eva-bench";

type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[tokio::main]
async fn main() {
    dotenvy::dotenv().ok();
    if let Err(e) = run().await {
        eprintln!("steve-eval-token: {e}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), BoxError> {
    let mut org = None;
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--org" => org = it.next(),
            _ => return Err("usage: steve-eval-token [--org <org-id>]".into()),
        }
    }
    let org_id = org
        .or_else(|| std::env::var("E2E_ORG_ID").ok())
        .or_else(|| std::env::var("DEFAULT_ORG_ID").ok())
        .filter(|s| !s.trim().is_empty())
        .ok_or("no organization: pass --org or set E2E_ORG_ID / DEFAULT_ORG_ID")?;
    let project_id = std::env::var("GCP_PROJECT_ID").map_err(|_| "GCP_PROJECT_ID must be set")?;

    let global = db::init(&project_id).await?;
    if db::get_org(&global, &org_id).await?.is_none() {
        return Err(format!("organization {org_id:?} does not exist").into());
    }
    let odb = OrgDb::new(&global, &org_id)?;
    db::put_api_token(
        &odb,
        &db::ApiToken {
            id: TOKEN_ID.to_string(),
            name: "EVA-Bench harness".to_string(),
            created_by: "steve-eval-token".to_string(),
            created_at: chrono::Utc::now(),
            revoked: false,
        },
    )
    .await?;
    println!(
        "{}",
        Signer::from_env().sign(&Claims::Api {
            org_id,
            token_id: TOKEN_ID.to_string(),
        })
    );
    Ok(())
}
