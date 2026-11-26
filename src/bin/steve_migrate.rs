//! steve-migrate: move a single-tenant deployment's data into an organization.
//!
//! Before multi-tenancy every collection was top-level. This copies those
//! collections under `orgs/{org_id}/`, creates the organization, routes the
//! existing Twilio number to it and gives the listed people owner access.
//!
//! It only ever adds: the old collections are left untouched, and a document
//! that already exists at the destination is skipped, never overwritten. That
//! makes it safe to run again after a partial run or after the new server has
//! started writing. Without `--apply` nothing is written at all.
//!
//!   steve-migrate --org-name "Creative Captains" [--org-id creative-captains]
//!                 [--owner you@example.com]... [--phone +1...] [--apply]
//!
//! Defaults: owners from `ALLOWED_EMAILS`, the number from
//! `TWILIO_PHONE_NUMBER`. The organization is marked billing-exempt.

use std::collections::HashSet;

use chrono::{Duration, Utc};
use firestore::{FirestoreDb, FirestoreDocument};
use futures_util::StreamExt;

use steve_assist::services::db::{self, OrgDb};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Collections that move under the organization as they are.
const FLAT_COLLECTIONS: [&str; 7] = [
    "agent_profiles",
    "callers",
    "memories",
    "assignments",
    "calendar_tokens",
    "bookings",
    "bot_call_groups",
];
const SESSIONS: &str = "call_sessions";
const MESSAGES: &str = "messages";
/// Writes in flight at once.
const CONCURRENCY: usize = 16;
const INVITE_TTL_DAYS: i64 = 14;

struct Args {
    org_name: String,
    org_id: Option<String>,
    owners: Vec<String>,
    phone: Option<String>,
    apply: bool,
}

const USAGE: &str = "Usage: steve-migrate --org-name <name> [--org-id <id>] \
[--owner <email>]... [--phone <e164>] [--apply]";

fn parse_args() -> Result<Args, String> {
    let mut org_name = None;
    let mut org_id = None;
    let mut owners = Vec::new();
    let mut phone = None;
    let mut apply = false;

    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut next = || it.next().ok_or_else(|| format!("missing value for {a}"));
        match a.as_str() {
            "--org-name" => org_name = Some(next()?),
            "--org-id" => org_id = Some(next()?),
            "--owner" => owners.push(next()?.trim().to_lowercase()),
            "--phone" => phone = Some(next()?),
            "--apply" => apply = true,
            "-h" | "--help" => return Err("help".to_string()),
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(Args {
        org_name: org_name.ok_or("--org-name is required")?,
        org_id,
        owners,
        phone,
        apply,
    })
}

/// The name as a document id: lowercase words joined by dashes.
fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').chars().take(48).collect()
}

fn doc_id(doc: &FirestoreDocument) -> String {
    doc.name.rsplit('/').next().unwrap_or_default().to_string()
}

/// Every document of a collection, optionally one nested under `parent`.
/// A collection that does not exist is simply empty.
async fn list_docs(
    db: &FirestoreDb,
    collection: &str,
    parent: Option<&str>,
) -> Result<Vec<FirestoreDocument>, BoxError> {
    let builder = db.fluent().list().from(collection).page_size(300);
    let builder = match parent {
        Some(p) => builder.parent(p),
        None => builder,
    };
    let mut stream = builder.stream_all().await?;
    let mut docs = Vec::new();
    while let Some(doc) = stream.next().await {
        docs.push(doc);
    }
    Ok(docs)
}

#[derive(Default, Clone, Copy)]
struct Tally {
    source: usize,
    already_there: usize,
    copied: usize,
    failed: usize,
}

impl Tally {
    fn add(&mut self, other: Tally) {
        self.source += other.source;
        self.already_there += other.already_there;
        self.copied += other.copied;
        self.failed += other.failed;
    }
}

/// Copy the documents of `collection` from `src_parent` to `dst_parent`,
/// field for field and under the same ids, skipping ids already present at
/// the destination. In a dry run, `copied` counts what would be written.
async fn copy_collection(
    db: &FirestoreDb,
    collection: &str,
    src_parent: Option<&str>,
    dst_parent: &str,
    apply: bool,
) -> Result<Tally, BoxError> {
    let source = list_docs(db, collection, src_parent).await?;
    let existing: HashSet<String> = list_docs(db, collection, Some(dst_parent))
        .await?
        .iter()
        .map(doc_id)
        .collect();

    let mut tally = Tally {
        source: source.len(),
        ..Tally::default()
    };
    let missing: Vec<FirestoreDocument> = source
        .into_iter()
        .filter(|doc| {
            let there = existing.contains(&doc_id(doc));
            tally.already_there += usize::from(there);
            !there
        })
        .collect();

    if !apply {
        tally.copied = missing.len();
        return Ok(tally);
    }

    let results: Vec<Result<(), String>> = futures_util::stream::iter(missing)
        .map(|doc| async move {
            let id = doc_id(&doc);
            // An insert, not an update: if the new server created this id in
            // the meantime, its copy wins and this one fails harmlessly.
            db.fluent()
                .insert()
                .into(collection)
                .document_id(&id)
                .parent(dst_parent)
                .document(FirestoreDocument {
                    fields: doc.fields,
                    ..Default::default()
                })
                .execute()
                .await
                .map(|_| ())
                .map_err(|e| format!("{collection}/{id}: {e}"))
        })
        .buffer_unordered(CONCURRENCY)
        .collect()
        .await;

    for result in results {
        match result {
            Ok(()) => tally.copied += 1,
            Err(e) => {
                tally.failed += 1;
                eprintln!("  ! {e}");
            }
        }
    }
    Ok(tally)
}

fn report(label: &str, tally: Tally, apply: bool) {
    let verb = if apply { "copied" } else { "to copy" };
    let failed = if tally.failed > 0 {
        format!(", {} FAILED", tally.failed)
    } else {
        String::new()
    };
    println!(
        "  {label:<26} {:>5} in source, {:>5} already there, {:>5} {verb}{failed}",
        tally.source, tally.already_there, tally.copied
    );
}

#[tokio::main]
async fn main() {
    dotenvy::dotenv().ok();
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .init();

    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("steve-migrate: {e}\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    match run(args).await {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(e) => {
            eprintln!("steve-migrate: fatal: {e}");
            std::process::exit(1);
        }
    }
}

/// Returns whether everything that should exist at the destination does.
async fn run(args: Args) -> Result<bool, BoxError> {
    let project_id = std::env::var("GCP_PROJECT_ID").map_err(|_| "GCP_PROJECT_ID must be set")?;
    let org_id = args.org_id.clone().unwrap_or_else(|| slug(&args.org_name));
    if !db::is_valid_id(&org_id) {
        return Err(format!("{org_id:?} is not a usable organization id; pass --org-id").into());
    }
    let owners: Vec<String> = if args.owners.is_empty() {
        std::env::var("ALLOWED_EMAILS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        args.owners.clone()
    };
    let raw_phone = args
        .phone
        .clone()
        .or_else(|| std::env::var("TWILIO_PHONE_NUMBER").ok())
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty());
    // Twilio sends the dialed number in E.164, so that is the only form the
    // routing table may hold.
    let phone = match &raw_phone {
        Some(raw) => Some(db::normalize_e164(raw).ok_or_else(|| {
            format!("{raw:?} is not a phone number; use E.164, e.g. +18005550100")
        })?),
        None => None,
    };
    let apply = args.apply;

    println!(
        "{} project {project_id} into organization {org_id:?} ({})",
        if apply { "MIGRATING" } else { "DRY RUN for" },
        args.org_name
    );
    if !apply {
        println!("Nothing will be written. Re-run with --apply to perform it.");
    }
    let mut ok = true;

    let global = db::init(&project_id).await?;
    let odb = OrgDb::new(&global, &org_id)?;
    let dst_parent = global.parent_path("orgs", &org_id)?.to_string();

    // 1. The organization itself.
    println!("\nOrganization");
    match db::get_org(&global, &org_id).await? {
        Some(org) => println!(
            "  exists: {} (billing exempt: {})",
            org.name, org.billing.exempt
        ),
        None if apply => {
            db::insert_org(
                &global,
                &db::Org {
                    id: org_id.clone(),
                    name: args.org_name.clone(),
                    timezone: "America/Los_Angeles".to_string(),
                    created_by: "steve-migrate".to_string(),
                    created_at: Utc::now(),
                    billing: db::OrgBilling {
                        exempt: true,
                        ..Default::default()
                    },
                },
            )
            .await?;
            println!("  created, billing exempt");
        }
        None => println!("  to create, billing exempt"),
    }

    // 2. The data.
    println!("\nData");
    for collection in FLAT_COLLECTIONS {
        let tally = copy_collection(&global, collection, None, &dst_parent, apply).await?;
        report(collection, tally, apply);
        ok &= tally.failed == 0;
    }
    // Sessions first, so every message has its session at the destination.
    let sessions = list_docs(&global, SESSIONS, None).await?;
    let tally = copy_collection(&global, SESSIONS, None, &dst_parent, apply).await?;
    report(SESSIONS, tally, apply);
    ok &= tally.failed == 0;

    let per_session: Vec<Result<Tally, BoxError>> = futures_util::stream::iter(sessions.iter())
        .map(|session| {
            let global = &global;
            let org_id = &org_id;
            async move {
                let sid = doc_id(session);
                let src = global.parent_path(SESSIONS, &sid)?.to_string();
                let dst = global
                    .parent_path("orgs", org_id)?
                    .at(SESSIONS, &sid)?
                    .to_string();
                copy_collection(global, MESSAGES, Some(&src), &dst, apply).await
            }
        })
        .buffer_unordered(4)
        .collect()
        .await;
    let mut messages = Tally::default();
    for result in per_session {
        messages.add(result?);
    }
    report("call_sessions/*/messages", messages, apply);
    ok &= messages.failed == 0;

    // 3. The phone number.
    println!("\nPhone number");
    match &phone {
        None => println!(
            "  none given (no --phone and no TWILIO_PHONE_NUMBER); inbound calls need DEFAULT_ORG_ID={org_id}"
        ),
        Some(number) => match db::get_phone_number(&global, number).await? {
            Some(entry) if entry.org_id == org_id => println!("  {number} already routes here"),
            Some(entry) => {
                ok = false;
                println!(
                    "  ! {number} already routes to organization {:?}; left as it is",
                    entry.org_id
                );
            }
            None if apply => {
                db::put_phone_number(&odb, number, None).await?;
                println!("  {number} now routes here");
            }
            None => println!("  {number} to route here"),
        },
    }
    // An earlier run may have stored the number as it was typed. Twilio never
    // sends that form, so the entry routes nothing; drop it if it is ours.
    if let (Some(number), Some(raw)) = (&phone, &raw_phone) {
        if raw != number {
            if let Some(entry) = db::get_phone_number(&global, raw).await? {
                if entry.org_id != org_id {
                    println!(
                        "  (entry {raw:?} belongs to {:?}; left alone)",
                        entry.org_id
                    );
                } else if apply {
                    db::delete_phone_number(&global, raw).await?;
                    println!("  removed the unusable entry {raw:?}");
                } else {
                    println!("  unusable entry {raw:?} to remove");
                }
            }
        }
    }

    // 4. Owners. Members are keyed by Google account id, which is only known
    // once someone has signed in; everyone else gets an invite link.
    println!("\nOwners");
    if owners.is_empty() {
        println!(
            "  ! none given (no --owner and no ALLOWED_EMAILS): nobody will be able to open this organization"
        );
        ok = false;
    }
    let dashboard =
        std::env::var("DASHBOARD_ORIGIN").unwrap_or_else(|_| "https://<dashboard>".to_string());
    // The organization does not exist yet in a dry run, so nothing to look up.
    let org_exists = db::get_org(&global, &org_id).await?.is_some();
    let pending = if org_exists {
        db::list_pending_invites(&odb).await?
    } else {
        Vec::new()
    };
    for email in &owners {
        let signed_in = db::find_user_by_email(&global, email).await?;
        let member = match (&signed_in, org_exists) {
            (Some((user_id, _)), true) => db::get_member(&odb, user_id).await?,
            _ => None,
        };
        if let Some(member) = member {
            println!("  {email}: already a member ({})", member.role);
            continue;
        }
        if let Some((user_id, user)) = signed_in {
            if apply {
                db::put_member(
                    &odb,
                    &db::Member {
                        user_id,
                        email: email.clone(),
                        name: user.name,
                        role: db::ROLE_OWNER.to_string(),
                        joined_at: Utc::now(),
                    },
                )
                .await?;
                println!("  {email}: added as owner");
            } else {
                println!("  {email}: to add as owner");
            }
            continue;
        }
        let live = pending
            .iter()
            .find(|i| &i.email == email && i.expires_at > Utc::now());
        if let Some(invite) = live {
            println!(
                "  {email}: invite already waiting: {dashboard}/?invite={}",
                invite.token
            );
        } else if apply {
            let now = Utc::now();
            let invite = db::Invite {
                token: db::random_hex(24),
                org_id: org_id.clone(),
                org_name: args.org_name.clone(),
                email: email.clone(),
                role: db::ROLE_OWNER.to_string(),
                invited_by: "steve-migrate".to_string(),
                created_at: now,
                expires_at: now + Duration::days(INVITE_TTL_DAYS),
                accepted_at: None,
            };
            db::create_invite(&global, &invite).await?;
            println!(
                "  {email}: has not signed in yet. Owner invite (valid {INVITE_TTL_DAYS} days): {dashboard}/?invite={}",
                invite.token
            );
        } else {
            println!("  {email}: has not signed in yet; an owner invite link will be printed");
        }
    }

    println!();
    if !apply {
        println!("Dry run complete. Nothing was written.");
    } else if ok {
        println!("Migration complete. Set DEFAULT_ORG_ID={org_id} on the server.");
        println!("The old top-level collections were not touched.");
    } else {
        println!("Migration finished WITH PROBLEMS (marked ! above). It is safe to run again.");
    }
    Ok(ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_are_valid_ids() {
        assert_eq!(slug("Creative Captains"), "creative-captains");
        assert_eq!(slug("  Acme, Inc.  "), "acme-inc");
        assert!(db::is_valid_id(&slug("Creative Captains")));
    }

    #[test]
    fn phone_numbers_are_normalized() {
        assert_eq!(
            db::normalize_e164("8555010082").as_deref(),
            Some("+18555010082")
        );
        assert_eq!(
            db::normalize_e164("1 (855) 501-0082").as_deref(),
            Some("+18555010082")
        );
        assert_eq!(
            db::normalize_e164("+44 20 7946 0958").as_deref(),
            Some("+442079460958")
        );
        assert_eq!(db::normalize_e164("12345"), None);
        assert_eq!(db::normalize_e164("call me"), None);
    }
}
