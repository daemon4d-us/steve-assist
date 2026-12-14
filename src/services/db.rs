use chrono::{DateTime, Utc};
use firestore::*;
use serde::{Deserialize, Serialize};

// Top-level (platform) collections.
const USERS_COLLECTION: &str = "users";
const ORGS_COLLECTION: &str = "orgs";
const INVITES_COLLECTION: &str = "invites";
const PHONE_NUMBERS_COLLECTION: &str = "phone_numbers";
const STRIPE_CUSTOMERS_COLLECTION: &str = "stripe_customers";
const STRIPE_EVENTS_COLLECTION: &str = "stripe_events";

// Collections that live under `orgs/{org_id}/`. Every function that touches
// them takes an `OrgDb`, so tenant data cannot be read without naming the org.
const MEMBERS_COLLECTION: &str = "members";
const API_TOKENS_COLLECTION: &str = "api_tokens";
const AGENT_PROFILES_COLLECTION: &str = "agent_profiles";
const ASSIGNMENTS_COLLECTION: &str = "assignments";
const CALLERS_COLLECTION: &str = "callers";
const SESSIONS_COLLECTION: &str = "call_sessions";
const MESSAGES_COLLECTION: &str = "messages";
const MEMORIES_COLLECTION: &str = "memories";
const CALENDAR_TOKENS_COLLECTION: &str = "calendar_tokens";
const BOOKINGS_COLLECTION: &str = "bookings";
const BOT_CALL_GROUPS_COLLECTION: &str = "bot_call_groups";
const USAGE_COLLECTION: &str = "usage";

/// The profile an organization's calls use unless a number or assignment
/// names another one. Created with the organization and never deleted.
pub const DEFAULT_PROFILE_ID: &str = "default";

pub type DbError = Box<dyn std::error::Error + Send + Sync>;
pub type DbResult<T> = Result<T, DbError>;

/// True for ids that are safe to use as a Firestore document id and in URLs.
pub fn is_valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// `bytes` random bytes as lowercase hex.
pub fn random_hex(bytes: usize) -> String {
    use rand::RngCore;
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn doc_id(doc: &FirestoreDocument) -> String {
    doc.name.rsplit('/').next().unwrap_or_default().to_string()
}

/// A Firestore handle scoped to one organization: every tenant collection is
/// addressed relative to `orgs/{org_id}`.
#[derive(Clone)]
pub struct OrgDb {
    db: FirestoreDb,
    org_id: String,
    parent: String,
}

impl OrgDb {
    pub fn new(db: &FirestoreDb, org_id: &str) -> DbResult<Self> {
        if !is_valid_id(org_id) {
            return Err(format!("invalid organization id {org_id:?}").into());
        }
        let parent = db.parent_path(ORGS_COLLECTION, org_id)?.to_string();
        Ok(Self {
            db: db.clone(),
            org_id: org_id.to_string(),
            parent,
        })
    }

    pub fn org_id(&self) -> &str {
        &self.org_id
    }

    /// The unscoped handle, for the platform collections.
    pub fn global(&self) -> &FirestoreDb {
        &self.db
    }

    fn session_path(&self, call_sid: &str) -> DbResult<String> {
        Ok(self
            .db
            .parent_path(ORGS_COLLECTION, &self.org_id)?
            .at(SESSIONS_COLLECTION, call_sid)?
            .to_string())
    }
}

// --- Users, organizations, members, invites ---

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    pub email: String,
    pub name: Option<String>,
    /// Index of the organizations this user belongs to. The membership
    /// documents under each org are the authority; this only lists them.
    #[serde(default)]
    pub org_ids: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub last_login_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Org {
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default = "default_timezone")]
    pub timezone: String,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub billing: OrgBilling,
}

/// Billing state of an organization, mirrored from Stripe by
/// `services::billing`. Stripe is the authority; this copy exists so that
/// answering a call never waits on Stripe.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OrgBilling {
    /// Never charged and never limited: the platform operator's own org.
    #[serde(default)]
    pub exempt: bool,
    #[serde(default)]
    pub stripe_customer_id: Option<String>,
    #[serde(default)]
    pub stripe_subscription_id: Option<String>,
    /// Stripe's subscription status (`trialing`, `active`, `past_due`,
    /// `canceled`, ...). `None` until the organization first subscribes.
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub trial_end: Option<DateTime<Utc>>,
    #[serde(default)]
    pub current_period_end: Option<DateTime<Utc>>,
    /// The subscription is set to end at `current_period_end`.
    #[serde(default)]
    pub cancel_at_period_end: bool,
    /// Set on a dispute or fraud warning; cleared by hand after review.
    #[serde(default)]
    pub outbound_suspended: bool,
    #[serde(default)]
    pub synced_at: Option<DateTime<Utc>>,
}

pub const ROLE_OWNER: &str = "owner";
pub const ROLE_MEMBER: &str = "member";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Member {
    #[serde(default)]
    pub user_id: String,
    pub email: String,
    pub name: Option<String>,
    pub role: String,
    pub joined_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Invite {
    #[serde(default)]
    pub token: String,
    pub org_id: String,
    pub org_name: String,
    pub email: String,
    pub role: String,
    pub invited_by: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub accepted_at: Option<DateTime<Utc>>,
}

/// Routing entry for a phone number the platform owns: which organization
/// (and optionally which agent profile) answers it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhoneNumber {
    #[serde(default)]
    pub number: String,
    pub org_id: String,
    pub profile_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiToken {
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub revoked: bool,
}

pub async fn get_user(db: &FirestoreDb, user_id: &str) -> DbResult<Option<User>> {
    Ok(db
        .fluent()
        .select()
        .by_id_in(USERS_COLLECTION)
        .obj()
        .one(user_id)
        .await?)
}

async fn put_user(db: &FirestoreDb, user_id: &str, user: &User) -> DbResult<()> {
    let _: User = db
        .fluent()
        .update()
        .in_col(USERS_COLLECTION)
        .document_id(user_id)
        .object(user)
        .execute()
        .await?;
    Ok(())
}

/// Record a sign-in: create the user on first sight, otherwise refresh the
/// email, name and last-login time. Returns the stored user.
pub async fn touch_user(
    db: &FirestoreDb,
    user_id: &str,
    email: &str,
    name: Option<&str>,
) -> DbResult<User> {
    let now = Utc::now();
    let user = match get_user(db, user_id).await? {
        Some(existing) => User {
            email: email.to_string(),
            name: name.map(str::to_string).or(existing.name),
            last_login_at: now,
            ..existing
        },
        None => User {
            email: email.to_string(),
            name: name.map(str::to_string),
            org_ids: Vec::new(),
            created_at: now,
            last_login_at: now,
        },
    };
    put_user(db, user_id, &user).await?;
    Ok(user)
}

async fn set_user_org(
    db: &FirestoreDb,
    user_id: &str,
    org_id: &str,
    present: bool,
) -> DbResult<()> {
    let Some(mut user) = get_user(db, user_id).await? else {
        return Ok(());
    };
    user.org_ids.retain(|o| o != org_id);
    if present {
        user.org_ids.push(org_id.to_string());
    }
    put_user(db, user_id, &user).await
}

pub async fn get_org(db: &FirestoreDb, org_id: &str) -> DbResult<Option<Org>> {
    if !is_valid_id(org_id) {
        return Ok(None);
    }
    let org: Option<Org> = db
        .fluent()
        .select()
        .by_id_in(ORGS_COLLECTION)
        .obj()
        .one(org_id)
        .await?;
    Ok(org.map(|mut o| {
        o.id = org_id.to_string();
        o
    }))
}

pub async fn list_orgs(db: &FirestoreDb) -> DbResult<Vec<Org>> {
    use futures_util::StreamExt;
    let mut stream = db
        .fluent()
        .list()
        .from(ORGS_COLLECTION)
        .page_size(200)
        .stream_all()
        .await?;
    let mut orgs = Vec::new();
    while let Some(doc) = stream.next().await {
        if let Ok(mut org) = FirestoreDb::deserialize_doc_to::<Org>(&doc) {
            org.id = doc_id(&doc);
            orgs.push(org);
        }
    }
    Ok(orgs)
}

/// Create the organization document alone. Fails if the id is taken.
pub async fn insert_org(db: &FirestoreDb, org: &Org) -> DbResult<OrgDb> {
    let odb = OrgDb::new(db, &org.id)?;
    let _: Org = db
        .fluent()
        .insert()
        .into(ORGS_COLLECTION)
        .document_id(&org.id)
        .object(org)
        .execute()
        .await?;
    Ok(odb)
}

/// Change an organization's billing state. Returns the new state, or `None`
/// if the organization does not exist.
pub async fn update_org_billing(
    db: &FirestoreDb,
    org_id: &str,
    change: impl FnOnce(&mut OrgBilling),
) -> DbResult<Option<OrgBilling>> {
    let Some(mut org) = get_org(db, org_id).await? else {
        return Ok(None);
    };
    change(&mut org.billing);
    let _: Org = db
        .fluent()
        .update()
        .in_col(ORGS_COLLECTION)
        .document_id(org_id)
        .object(&org)
        .execute()
        .await?;
    Ok(Some(org.billing))
}

// --- Stripe bookkeeping ---

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StripeCustomer {
    org_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StripeEvent {
    event_type: String,
    processed_at: DateTime<Utc>,
}

/// The organization a Stripe customer belongs to. Webhook events are mapped
/// to organizations through this table, never through event metadata.
pub async fn get_stripe_customer_org(
    db: &FirestoreDb,
    customer_id: &str,
) -> DbResult<Option<String>> {
    if !is_valid_id(customer_id) {
        return Ok(None);
    }
    let entry: Option<StripeCustomer> = db
        .fluent()
        .select()
        .by_id_in(STRIPE_CUSTOMERS_COLLECTION)
        .obj()
        .one(customer_id)
        .await?;
    Ok(entry.map(|e| e.org_id))
}

pub async fn put_stripe_customer(
    db: &FirestoreDb,
    customer_id: &str,
    org_id: &str,
) -> DbResult<()> {
    if !is_valid_id(customer_id) {
        return Err(format!("unusable Stripe customer id {customer_id:?}").into());
    }
    let _: StripeCustomer = db
        .fluent()
        .update()
        .in_col(STRIPE_CUSTOMERS_COLLECTION)
        .document_id(customer_id)
        .object(&StripeCustomer {
            org_id: org_id.to_string(),
        })
        .execute()
        .await?;
    Ok(())
}

pub async fn stripe_event_processed(db: &FirestoreDb, event_id: &str) -> DbResult<bool> {
    if !is_valid_id(event_id) {
        return Ok(false);
    }
    let entry: Option<StripeEvent> = db
        .fluent()
        .select()
        .by_id_in(STRIPE_EVENTS_COLLECTION)
        .obj()
        .one(event_id)
        .await?;
    Ok(entry.is_some())
}

pub async fn mark_stripe_event_processed(
    db: &FirestoreDb,
    event_id: &str,
    event_type: &str,
) -> DbResult<()> {
    if !is_valid_id(event_id) {
        return Ok(());
    }
    let _: StripeEvent = db
        .fluent()
        .update()
        .in_col(STRIPE_EVENTS_COLLECTION)
        .document_id(event_id)
        .object(&StripeEvent {
            event_type: event_type.to_string(),
            processed_at: Utc::now(),
        })
        .execute()
        .await?;
    Ok(())
}

/// The user who signed in with this email address, if they ever have.
pub async fn find_user_by_email(db: &FirestoreDb, email: &str) -> DbResult<Option<(String, User)>> {
    let docs = db
        .fluent()
        .select()
        .from(USERS_COLLECTION)
        .filter(|q| q.field(path!(User::email)).eq(email))
        .limit(1)
        .query()
        .await?;
    Ok(docs.first().and_then(|doc| {
        FirestoreDb::deserialize_doc_to::<User>(doc)
            .ok()
            .map(|user| (doc_id(doc), user))
    }))
}

/// Create an organization owned by `owner`, with its default agent profile.
pub async fn create_org(
    db: &FirestoreDb,
    org: &Org,
    owner: &Member,
    default_profile: &AgentProfile,
) -> DbResult<OrgDb> {
    let odb = insert_org(db, org).await?;
    put_member(&odb, owner).await?;
    update_profile(&odb, DEFAULT_PROFILE_ID, default_profile).await?;
    Ok(odb)
}

pub async fn get_member(odb: &OrgDb, user_id: &str) -> DbResult<Option<Member>> {
    let member: Option<Member> = odb
        .db
        .fluent()
        .select()
        .by_id_in(MEMBERS_COLLECTION)
        .parent(&odb.parent)
        .obj()
        .one(user_id)
        .await?;
    Ok(member.map(|mut m| {
        m.user_id = user_id.to_string();
        m
    }))
}

pub async fn list_members(odb: &OrgDb) -> DbResult<Vec<Member>> {
    use futures_util::StreamExt;
    let mut stream = odb
        .db
        .fluent()
        .list()
        .from(MEMBERS_COLLECTION)
        .parent(&odb.parent)
        .page_size(200)
        .stream_all()
        .await?;
    let mut members = Vec::new();
    while let Some(doc) = stream.next().await {
        if let Ok(mut m) = FirestoreDb::deserialize_doc_to::<Member>(&doc) {
            m.user_id = doc_id(&doc);
            members.push(m);
        }
    }
    members.sort_by(|a, b| a.joined_at.cmp(&b.joined_at));
    Ok(members)
}

/// Add or update a membership, and keep the user's org index in step.
pub async fn put_member(odb: &OrgDb, member: &Member) -> DbResult<()> {
    let _: Member = odb
        .db
        .fluent()
        .update()
        .in_col(MEMBERS_COLLECTION)
        .document_id(&member.user_id)
        .parent(&odb.parent)
        .object(member)
        .execute()
        .await?;
    set_user_org(&odb.db, &member.user_id, &odb.org_id, true).await
}

pub async fn remove_member(odb: &OrgDb, user_id: &str) -> DbResult<()> {
    odb.db
        .fluent()
        .delete()
        .from(MEMBERS_COLLECTION)
        .parent(&odb.parent)
        .document_id(user_id)
        .execute()
        .await?;
    set_user_org(&odb.db, user_id, &odb.org_id, false).await
}

pub async fn create_invite(db: &FirestoreDb, invite: &Invite) -> DbResult<()> {
    let _: Invite = db
        .fluent()
        .insert()
        .into(INVITES_COLLECTION)
        .document_id(&invite.token)
        .object(invite)
        .execute()
        .await?;
    Ok(())
}

pub async fn get_invite(db: &FirestoreDb, token: &str) -> DbResult<Option<Invite>> {
    if !is_valid_id(token) {
        return Ok(None);
    }
    let invite: Option<Invite> = db
        .fluent()
        .select()
        .by_id_in(INVITES_COLLECTION)
        .obj()
        .one(token)
        .await?;
    Ok(invite.map(|mut i| {
        i.token = token.to_string();
        i
    }))
}

pub async fn update_invite(db: &FirestoreDb, invite: &Invite) -> DbResult<()> {
    let _: Invite = db
        .fluent()
        .update()
        .in_col(INVITES_COLLECTION)
        .document_id(&invite.token)
        .object(invite)
        .execute()
        .await?;
    Ok(())
}

pub async fn delete_invite(db: &FirestoreDb, token: &str) -> DbResult<()> {
    db.fluent()
        .delete()
        .from(INVITES_COLLECTION)
        .document_id(token)
        .execute()
        .await?;
    Ok(())
}

/// Invites of one organization that have not been accepted yet.
pub async fn list_pending_invites(odb: &OrgDb) -> DbResult<Vec<Invite>> {
    let org_id = odb.org_id.clone();
    let docs = odb
        .db
        .fluent()
        .select()
        .from(INVITES_COLLECTION)
        .filter(|q| q.field(path!(Invite::org_id)).eq(org_id.as_str()))
        .query()
        .await?;
    let mut invites = Vec::new();
    for doc in docs {
        if let Ok(mut invite) = FirestoreDb::deserialize_doc_to::<Invite>(&doc) {
            invite.token = doc_id(&doc);
            if invite.accepted_at.is_none() {
                invites.push(invite);
            }
        }
    }
    invites.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    Ok(invites)
}

// --- Phone number routing ---

pub async fn get_phone_number(db: &FirestoreDb, number: &str) -> DbResult<Option<PhoneNumber>> {
    if number.is_empty() || number.contains('/') {
        return Ok(None);
    }
    let entry: Option<PhoneNumber> = db
        .fluent()
        .select()
        .by_id_in(PHONE_NUMBERS_COLLECTION)
        .obj()
        .one(number)
        .await?;
    Ok(entry.map(|mut e| {
        e.number = number.to_string();
        e
    }))
}

/// Normalize a phone number to E.164, the form Twilio sends in `To` and the
/// key of `phone_numbers`. Bare 10-digit numbers are taken as US/Canada.
pub fn normalize_e164(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let digits: String = trimmed.chars().filter(|c| c.is_ascii_digit()).collect();
    let valid_chars = trimmed
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '+' | ' ' | '-' | '(' | ')' | '.'));
    if !valid_chars {
        return None;
    }
    if trimmed.starts_with('+') {
        return (8..=15)
            .contains(&digits.len())
            .then(|| format!("+{digits}"));
    }
    match digits.len() {
        10 => Some(format!("+1{digits}")),
        11 if digits.starts_with('1') => Some(format!("+{digits}")),
        _ => None,
    }
}

pub async fn delete_phone_number(db: &FirestoreDb, number: &str) -> DbResult<()> {
    db.fluent()
        .delete()
        .from(PHONE_NUMBERS_COLLECTION)
        .document_id(number)
        .execute()
        .await?;
    Ok(())
}

/// Route a phone number to this organization.
pub async fn put_phone_number(odb: &OrgDb, number: &str, profile_id: Option<&str>) -> DbResult<()> {
    let entry = PhoneNumber {
        number: number.to_string(),
        org_id: odb.org_id.clone(),
        profile_id: profile_id.map(str::to_string),
    };
    let _: PhoneNumber = odb
        .db
        .fluent()
        .update()
        .in_col(PHONE_NUMBERS_COLLECTION)
        .document_id(number)
        .object(&entry)
        .execute()
        .await?;
    Ok(())
}

pub async fn list_phone_numbers(odb: &OrgDb) -> DbResult<Vec<PhoneNumber>> {
    let org_id = odb.org_id.clone();
    let docs = odb
        .db
        .fluent()
        .select()
        .from(PHONE_NUMBERS_COLLECTION)
        .filter(|q| q.field(path!(PhoneNumber::org_id)).eq(org_id.as_str()))
        .query()
        .await?;
    let mut numbers = Vec::new();
    for doc in docs {
        if let Ok(mut n) = FirestoreDb::deserialize_doc_to::<PhoneNumber>(&doc) {
            n.number = doc_id(&doc);
            numbers.push(n);
        }
    }
    numbers.sort_by(|a, b| a.number.cmp(&b.number));
    Ok(numbers)
}

// --- API tokens (bridge, test harness) ---

pub async fn put_api_token(odb: &OrgDb, token: &ApiToken) -> DbResult<()> {
    let _: ApiToken = odb
        .db
        .fluent()
        .update()
        .in_col(API_TOKENS_COLLECTION)
        .document_id(&token.id)
        .parent(&odb.parent)
        .object(token)
        .execute()
        .await?;
    Ok(())
}

pub async fn get_api_token(odb: &OrgDb, token_id: &str) -> DbResult<Option<ApiToken>> {
    if !is_valid_id(token_id) {
        return Ok(None);
    }
    let token: Option<ApiToken> = odb
        .db
        .fluent()
        .select()
        .by_id_in(API_TOKENS_COLLECTION)
        .parent(&odb.parent)
        .obj()
        .one(token_id)
        .await?;
    Ok(token.map(|mut t| {
        t.id = token_id.to_string();
        t
    }))
}

pub async fn list_api_tokens(odb: &OrgDb) -> DbResult<Vec<ApiToken>> {
    use futures_util::StreamExt;
    let mut stream = odb
        .db
        .fluent()
        .list()
        .from(API_TOKENS_COLLECTION)
        .parent(&odb.parent)
        .page_size(100)
        .stream_all()
        .await?;
    let mut tokens = Vec::new();
    while let Some(doc) = stream.next().await {
        if let Ok(mut t) = FirestoreDb::deserialize_doc_to::<ApiToken>(&doc) {
            t.id = doc_id(&doc);
            tokens.push(t);
        }
    }
    tokens.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    Ok(tokens)
}

fn default_timezone() -> String {
    "America/Los_Angeles".to_string()
}

fn default_working_hours_start() -> u32 {
    9
}

fn default_working_hours_end() -> u32 {
    18
}

fn default_working_days() -> Vec<u32> {
    vec![1, 2, 3, 4, 5]
}

// --- Agent profile ---

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentProfile {
    /// The name the agent introduces itself with. Available to every prompt
    /// field as `{agent_name}`; empty means the prompts manage the name
    /// themselves.
    #[serde(default)]
    pub agent_name: String,
    pub base_prompt: String,
    pub new_caller_prompt: String,
    pub returning_caller_prompt: String,
    pub memory_prompt: String,
    #[serde(default)]
    pub outbound_prompt: String,
    pub model: String,
    pub max_tokens: u32,
    #[serde(default = "default_timezone")]
    pub timezone: String,
    #[serde(default = "default_working_hours_start")]
    pub working_hours_start: u32,
    #[serde(default = "default_working_hours_end")]
    pub working_hours_end: u32,
    #[serde(default = "default_working_days")]
    pub working_days: Vec<u32>,
    #[serde(default)]
    pub calendar_prompt: String,
    #[serde(default)]
    pub voice_id: Option<String>,
}

impl AgentProfile {
    /// The starting profile of a new organization, and the fallback for a
    /// call whose profile cannot be loaded.
    pub fn template(org_name: &str, model: &str) -> Self {
        let whose = if org_name.trim().is_empty() {
            String::new()
        } else {
            format!(" for {}", org_name.trim())
        };
        Self {
            agent_name: "Steve".to_string(),
            base_prompt: format!(
                "You are {{agent_name}}, a friendly and helpful phone assistant{whose}. Keep your responses concise and conversational: you are speaking on a phone call, not writing an essay. Aim for 1-3 sentences per response. Be warm, natural, and to the point."
            ),
            new_caller_prompt: "\n\nThis is a new caller from phone number {phone}. You haven't spoken with them before. Greet them warmly and ask who they are, in your own varied words. Once they tell you their name, use it naturally in the conversation.".to_string(),
            returning_caller_prompt: "\n\nThe caller's phone number is {phone}. Based on previous calls, this is likely {name}. Greet them warmly and confirm who they are, varying your words from call to call.".to_string(),
            memory_prompt: "\n\nHere are things you remember from previous conversations with {name}:\n{memories}\nReference these naturally when relevant, but don't force them into conversation and don't list them out.".to_string(),
            outbound_prompt: "\n\nYou are making an outbound phone call to {name} (phone: {phone}). Your objective for this call: {objective}\nIntroduce yourself first, then guide the conversation toward completing this objective. Be polite but focused.\n\nIf you reach an automated voice menu (IVR), you can press phone keys by including [PRESS X] in your response, where X is the digit(s) to press, for example [PRESS 1] or [PRESS 123#].".to_string(),
            model: model.to_string(),
            max_tokens: 300,
            timezone: default_timezone(),
            working_hours_start: default_working_hours_start(),
            working_hours_end: default_working_hours_end(),
            working_days: default_working_days(),
            calendar_prompt: String::new(),
            voice_id: None,
        }
    }
}

// --- Bot call groups ---

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BotCallGroup {
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub phone_numbers: Vec<String>,
    pub latest_summary: Option<String>,
    pub latest_call_sid: Option<String>,
    pub latest_call_at: DateTime<Utc>,
    pub call_count: u32,
    pub created_at: DateTime<Utc>,
}

// --- Assignments ---

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssignmentContact {
    pub phone: String,
    pub name: Option<String>,
    pub status: String,
    pub attempts: u32,
    pub last_attempt_at: Option<DateTime<Utc>>,
    pub call_sid: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Assignment {
    #[serde(default)]
    pub id: String,
    pub objective: String,
    pub profile_id: String,
    pub scheduled_at: DateTime<Utc>,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub contacts: Vec<AssignmentContact>,
}

// --- Data types ---

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallerProfile {
    pub name: String,
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    pub call_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallSession {
    #[serde(default)]
    pub call_sid: String,
    pub caller_phone: String,
    pub caller_name: Option<String>,
    #[serde(default = "default_direction")]
    pub direction: String,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub summary: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallMessage {
    pub role: String,
    pub content: String,
    pub timestamp: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Memory {
    pub caller_phone: String,
    pub call_sid: String,
    pub content: String,
    pub created_at: DateTime<Utc>,
    pub active: bool,
}

fn default_direction() -> String {
    "inbound".to_string()
}

// --- Initialization ---

pub async fn init(project_id: &str) -> DbResult<FirestoreDb> {
    let db = FirestoreDb::new(project_id).await?;
    Ok(db)
}

// --- Agent profile operations ---

pub async fn get_agent_profile(odb: &OrgDb, profile_id: &str) -> DbResult<Option<AgentProfile>> {
    let result: Option<AgentProfile> = odb
        .db
        .fluent()
        .select()
        .by_id_in(AGENT_PROFILES_COLLECTION)
        .parent(&odb.parent)
        .obj()
        .one(profile_id)
        .await?;
    Ok(result)
}

pub async fn list_profiles(odb: &OrgDb) -> DbResult<Vec<(String, AgentProfile)>> {
    use futures_util::StreamExt;

    let mut stream = odb
        .db
        .fluent()
        .list()
        .from(AGENT_PROFILES_COLLECTION)
        .parent(&odb.parent)
        .page_size(100)
        .stream_all()
        .await?;

    let mut entries = Vec::new();
    while let Some(doc) = stream.next().await {
        let id = doc.name.rsplit('/').next().unwrap_or_default().to_string();
        if let Ok(profile) = FirestoreDb::deserialize_doc_to::<AgentProfile>(&doc) {
            entries.push((id, profile));
        }
    }

    Ok(entries)
}

pub async fn update_profile(odb: &OrgDb, profile_id: &str, profile: &AgentProfile) -> DbResult<()> {
    let _: AgentProfile = odb
        .db
        .fluent()
        .update()
        .in_col(AGENT_PROFILES_COLLECTION)
        .document_id(profile_id)
        .parent(&odb.parent)
        .object(profile)
        .execute()
        .await?;
    Ok(())
}

pub async fn delete_profile(odb: &OrgDb, profile_id: &str) -> DbResult<()> {
    odb.db
        .fluent()
        .delete()
        .from(AGENT_PROFILES_COLLECTION)
        .parent(&odb.parent)
        .document_id(profile_id)
        .execute()
        .await?;
    Ok(())
}

// --- Caller operations ---

pub async fn get_caller(odb: &OrgDb, phone: &str) -> DbResult<Option<CallerProfile>> {
    let result: Option<CallerProfile> = odb
        .db
        .fluent()
        .select()
        .by_id_in(CALLERS_COLLECTION)
        .parent(&odb.parent)
        .obj()
        .one(phone)
        .await?;
    Ok(result)
}

pub async fn upsert_caller(odb: &OrgDb, phone: &str, name: &str) -> DbResult<()> {
    let now = Utc::now();

    match get_caller(odb, phone).await? {
        Some(existing) => {
            let updated = CallerProfile {
                name: name.to_string(),
                last_seen: now,
                call_count: existing.call_count + 1,
                ..existing
            };
            let _: CallerProfile = odb
                .db
                .fluent()
                .update()
                .in_col(CALLERS_COLLECTION)
                .document_id(phone)
                .parent(&odb.parent)
                .object(&updated)
                .execute()
                .await?;
        }
        None => {
            let profile = CallerProfile {
                name: name.to_string(),
                first_seen: now,
                last_seen: now,
                call_count: 1,
            };
            let _: CallerProfile = odb
                .db
                .fluent()
                .insert()
                .into(CALLERS_COLLECTION)
                .document_id(phone)
                .parent(&odb.parent)
                .object(&profile)
                .execute()
                .await?;
        }
    }
    Ok(())
}

pub async fn update_caller_last_seen(odb: &OrgDb, phone: &str) -> DbResult<()> {
    if let Some(mut caller) = get_caller(odb, phone).await? {
        caller.last_seen = Utc::now();
        caller.call_count += 1;
        let _: CallerProfile = odb
            .db
            .fluent()
            .update()
            .in_col(CALLERS_COLLECTION)
            .document_id(phone)
            .parent(&odb.parent)
            .object(&caller)
            .execute()
            .await?;
    }
    Ok(())
}

// --- Session operations ---

pub async fn create_session(
    odb: &OrgDb,
    call_sid: &str,
    caller_phone: &str,
    direction: &str,
) -> DbResult<()> {
    let session = CallSession {
        call_sid: call_sid.to_string(),
        caller_phone: caller_phone.to_string(),
        caller_name: None,
        direction: direction.to_string(),
        started_at: Utc::now(),
        ended_at: None,
        summary: None,
    };
    let _: CallSession = odb
        .db
        .fluent()
        .insert()
        .into(SESSIONS_COLLECTION)
        .document_id(call_sid)
        .parent(&odb.parent)
        .object(&session)
        .execute()
        .await?;
    Ok(())
}

pub async fn end_session(
    odb: &OrgDb,
    call_sid: &str,
    caller_name: Option<&str>,
    summary: Option<&str>,
) -> DbResult<()> {
    if let Some(mut session) = odb
        .db
        .fluent()
        .select()
        .by_id_in(SESSIONS_COLLECTION)
        .parent(&odb.parent)
        .obj::<CallSession>()
        .one(call_sid)
        .await?
    {
        session.ended_at = Some(Utc::now());
        if let Some(name) = caller_name {
            session.caller_name = Some(name.to_string());
        }
        if let Some(s) = summary {
            session.summary = Some(s.to_string());
        }
        let _: CallSession = odb
            .db
            .fluent()
            .update()
            .in_col(SESSIONS_COLLECTION)
            .document_id(call_sid)
            .parent(&odb.parent)
            .object(&session)
            .execute()
            .await?;
    }
    Ok(())
}

// --- Call-minute usage ---

/// Call time an organization has used in one metering period
/// (`usage/{period}`; `services::billing::usage_period` names the period).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub seconds: i64,
    #[serde(default)]
    pub calls: i64,
}

/// Usage in a period; zero when nothing has been recorded in it yet.
pub async fn get_usage(odb: &OrgDb, period: &str) -> DbResult<Usage> {
    let usage: Option<Usage> = odb
        .db
        .fluent()
        .select()
        .by_id_in(USAGE_COLLECTION)
        .parent(&odb.parent)
        .obj()
        .one(period)
        .await?;
    Ok(usage.unwrap_or_default())
}

/// Every period the organization has usage recorded in, by period name.
pub async fn list_usage(odb: &OrgDb) -> DbResult<Vec<(String, Usage)>> {
    use futures_util::StreamExt;
    let mut stream = odb
        .db
        .fluent()
        .list()
        .from(USAGE_COLLECTION)
        .parent(&odb.parent)
        .page_size(200)
        .stream_all()
        .await?;
    let mut periods = Vec::new();
    while let Some(doc) = stream.next().await {
        if let Ok(usage) = FirestoreDb::deserialize_doc_to::<Usage>(&doc) {
            periods.push((doc_id(&doc), usage));
        }
    }
    Ok(periods)
}

/// Add one call of `seconds` to a period. The increments are applied by
/// Firestore, so calls that end at the same moment are all counted.
pub async fn add_usage(odb: &OrgDb, period: &str, seconds: i64) -> DbResult<()> {
    let transforms = |field: &str, by: i64| {
        firestore::FirestoreFieldTransform::new(
            field.to_string(),
            firestore::FirestoreFieldTransformType::Increment(by.into()),
        )
    };
    let mut transaction = odb.db.begin_transaction().await?;
    transaction.transform_at(
        &odb.parent,
        USAGE_COLLECTION,
        period,
        None,
        vec![transforms("seconds", seconds), transforms("calls", 1)],
    )?;
    transaction.commit().await?;
    Ok(())
}

// --- Message operations ---

pub async fn save_message(odb: &OrgDb, call_sid: &str, role: &str, content: &str) -> DbResult<()> {
    let msg = CallMessage {
        role: role.to_string(),
        content: content.to_string(),
        timestamp: Utc::now(),
    };

    let parent_path = odb.session_path(call_sid)?;
    let _: CallMessage = odb
        .db
        .fluent()
        .insert()
        .into(MESSAGES_COLLECTION)
        .document_id(format!("{}_{}", role, Utc::now().timestamp_millis()))
        .parent(&parent_path)
        .object(&msg)
        .execute()
        .await?;
    Ok(())
}

// --- Session list operations ---

pub async fn list_sessions(odb: &OrgDb, limit: u32) -> DbResult<Vec<CallSession>> {
    let sessions: Vec<CallSession> = odb
        .db
        .fluent()
        .select()
        .from(SESSIONS_COLLECTION)
        .parent(&odb.parent)
        .order_by([(
            path!(CallSession::started_at),
            FirestoreQueryDirection::Descending,
        )])
        .limit(limit)
        .obj()
        .query()
        .await?;
    Ok(sessions)
}

// --- Memory operations ---

pub async fn get_memories(odb: &OrgDb, phone: &str, limit: u32) -> DbResult<Vec<Memory>> {
    let memories: Vec<Memory> = odb
        .db
        .fluent()
        .select()
        .from(MEMORIES_COLLECTION)
        .parent(&odb.parent)
        .filter(|q| {
            q.for_all([
                q.field(path!(Memory::caller_phone)).eq(phone),
                q.field(path!(Memory::active)).eq(true),
            ])
        })
        .order_by([(
            path!(Memory::created_at),
            FirestoreQueryDirection::Descending,
        )])
        .limit(limit)
        .obj()
        .query()
        .await?;
    Ok(memories)
}

pub async fn save_memory(odb: &OrgDb, phone: &str, call_sid: &str, content: &str) -> DbResult<()> {
    let memory = Memory {
        caller_phone: phone.to_string(),
        call_sid: call_sid.to_string(),
        content: content.to_string(),
        created_at: Utc::now(),
        active: true,
    };
    let _: Memory = odb
        .db
        .fluent()
        .insert()
        .into(MEMORIES_COLLECTION)
        .generate_document_id()
        .parent(&odb.parent)
        .object(&memory)
        .execute()
        .await?;
    Ok(())
}

// --- Assignment operations ---

pub async fn create_assignment(odb: &OrgDb, assignment: &Assignment) -> DbResult<String> {
    let result: Assignment = odb
        .db
        .fluent()
        .insert()
        .into(ASSIGNMENTS_COLLECTION)
        .generate_document_id()
        .parent(&odb.parent)
        .object(assignment)
        .execute()
        .await?;
    // The document ID is returned in the result; extract from Firestore response
    // Since generate_document_id doesn't give us the ID directly, we use a workaround
    Ok(result.id)
}

pub async fn get_assignment(odb: &OrgDb, id: &str) -> DbResult<Option<Assignment>> {
    let result: Option<Assignment> = odb
        .db
        .fluent()
        .select()
        .by_id_in(ASSIGNMENTS_COLLECTION)
        .parent(&odb.parent)
        .obj()
        .one(id)
        .await?;
    Ok(result)
}

pub async fn list_assignments(odb: &OrgDb, limit: u32) -> DbResult<Vec<Assignment>> {
    use futures_util::StreamExt;

    let mut stream = odb
        .db
        .fluent()
        .list()
        .from(ASSIGNMENTS_COLLECTION)
        .parent(&odb.parent)
        .page_size(limit as usize)
        .stream_all()
        .await?;

    let mut entries = Vec::new();
    while let Some(doc) = stream.next().await {
        let id = doc.name.rsplit('/').next().unwrap_or_default().to_string();
        if let Ok(mut assignment) = FirestoreDb::deserialize_doc_to::<Assignment>(&doc) {
            assignment.id = id;
            entries.push(assignment);
        }
    }

    // Sort by scheduled_at descending
    entries.sort_by(|a, b| b.scheduled_at.cmp(&a.scheduled_at));
    Ok(entries)
}

pub async fn update_assignment(odb: &OrgDb, id: &str, assignment: &Assignment) -> DbResult<()> {
    let _: Assignment = odb
        .db
        .fluent()
        .update()
        .in_col(ASSIGNMENTS_COLLECTION)
        .document_id(id)
        .parent(&odb.parent)
        .object(assignment)
        .execute()
        .await?;
    Ok(())
}

pub async fn delete_assignment(odb: &OrgDb, id: &str) -> DbResult<()> {
    odb.db
        .fluent()
        .delete()
        .from(ASSIGNMENTS_COLLECTION)
        .parent(&odb.parent)
        .document_id(id)
        .execute()
        .await?;
    Ok(())
}

// --- Calendar token operations ---

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalendarTokens {
    pub label: String,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: DateTime<Utc>,
    pub scope: String,
    pub account_email: Option<String>,
    pub calendar_ids: Vec<String>,
    pub updated_at: DateTime<Utc>,
}

pub async fn get_calendar_tokens(odb: &OrgDb, label: &str) -> DbResult<Option<CalendarTokens>> {
    let result: Option<CalendarTokens> = odb
        .db
        .fluent()
        .select()
        .by_id_in(CALENDAR_TOKENS_COLLECTION)
        .parent(&odb.parent)
        .obj()
        .one(label)
        .await?;
    Ok(result)
}

pub async fn list_calendar_tokens(odb: &OrgDb) -> DbResult<Vec<CalendarTokens>> {
    use futures_util::StreamExt;

    let mut stream = odb
        .db
        .fluent()
        .list()
        .from(CALENDAR_TOKENS_COLLECTION)
        .parent(&odb.parent)
        .page_size(20)
        .stream_all()
        .await?;

    let mut entries = Vec::new();
    while let Some(doc) = stream.next().await {
        if let Ok(tokens) = FirestoreDb::deserialize_doc_to::<CalendarTokens>(&doc) {
            entries.push(tokens);
        }
    }
    Ok(entries)
}

pub async fn upsert_calendar_tokens(odb: &OrgDb, tokens: &CalendarTokens) -> DbResult<()> {
    let existing = get_calendar_tokens(odb, &tokens.label).await?;
    if existing.is_some() {
        let _: CalendarTokens = odb
            .db
            .fluent()
            .update()
            .in_col(CALENDAR_TOKENS_COLLECTION)
            .document_id(&tokens.label)
            .parent(&odb.parent)
            .object(tokens)
            .execute()
            .await?;
    } else {
        let _: CalendarTokens = odb
            .db
            .fluent()
            .insert()
            .into(CALENDAR_TOKENS_COLLECTION)
            .document_id(&tokens.label)
            .parent(&odb.parent)
            .object(tokens)
            .execute()
            .await?;
    }
    Ok(())
}

// --- Booking audit log ---

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookingRecord {
    pub call_sid: String,
    pub caller_phone: String,
    pub calendar_label: String,
    pub event_id: String,
    pub title: String,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub attendee_email: Option<String>,
    pub created_at: DateTime<Utc>,
}

pub async fn save_booking(odb: &OrgDb, booking: &BookingRecord) -> DbResult<()> {
    let _: BookingRecord = odb
        .db
        .fluent()
        .insert()
        .into(BOOKINGS_COLLECTION)
        .generate_document_id()
        .parent(&odb.parent)
        .object(booking)
        .execute()
        .await?;
    Ok(())
}

pub async fn list_due_assignments(odb: &OrgDb) -> DbResult<Vec<Assignment>> {
    use futures_util::StreamExt;

    let mut stream = odb
        .db
        .fluent()
        .list()
        .from(ASSIGNMENTS_COLLECTION)
        .parent(&odb.parent)
        .page_size(100)
        .stream_all()
        .await?;

    let now = Utc::now();
    let mut entries = Vec::new();
    while let Some(doc) = stream.next().await {
        let id = doc.name.rsplit('/').next().unwrap_or_default().to_string();
        if let Ok(mut assignment) = FirestoreDb::deserialize_doc_to::<Assignment>(&doc) {
            assignment.id = id;
            if assignment.status == "pending" && assignment.scheduled_at <= now {
                entries.push(assignment);
            }
        }
    }

    Ok(entries)
}

// --- Bot call group operations ---

pub async fn list_bot_groups(odb: &OrgDb) -> DbResult<Vec<BotCallGroup>> {
    use futures_util::StreamExt;

    let mut stream = odb
        .db
        .fluent()
        .list()
        .from(BOT_CALL_GROUPS_COLLECTION)
        .parent(&odb.parent)
        .page_size(200)
        .stream_all()
        .await?;

    let mut entries = Vec::new();
    while let Some(doc) = stream.next().await {
        let id = doc.name.rsplit('/').next().unwrap_or_default().to_string();
        if let Ok(mut group) = FirestoreDb::deserialize_doc_to::<BotCallGroup>(&doc) {
            group.id = id;
            entries.push(group);
        }
    }

    entries.sort_by(|a, b| b.latest_call_at.cmp(&a.latest_call_at));
    Ok(entries)
}

pub async fn create_bot_group(odb: &OrgDb, group: &BotCallGroup) -> DbResult<String> {
    let result: BotCallGroup = odb
        .db
        .fluent()
        .insert()
        .into(BOT_CALL_GROUPS_COLLECTION)
        .generate_document_id()
        .parent(&odb.parent)
        .object(group)
        .execute()
        .await?;
    Ok(result.id)
}

pub async fn update_bot_group(odb: &OrgDb, id: &str, group: &BotCallGroup) -> DbResult<()> {
    let _: BotCallGroup = odb
        .db
        .fluent()
        .update()
        .in_col(BOT_CALL_GROUPS_COLLECTION)
        .document_id(id)
        .parent(&odb.parent)
        .object(group)
        .execute()
        .await?;
    Ok(())
}

// --- Test-harness helpers (used by the steve-e2e binary) ---

pub async fn list_messages(odb: &OrgDb, call_sid: &str) -> DbResult<Vec<CallMessage>> {
    let parent_path = odb.session_path(call_sid)?;
    let mut messages: Vec<CallMessage> = odb
        .db
        .fluent()
        .select()
        .from(MESSAGES_COLLECTION)
        .parent(&parent_path)
        .obj()
        .query()
        .await?;
    messages.sort_by_key(|m| m.timestamp);
    Ok(messages)
}

pub async fn get_session(odb: &OrgDb, call_sid: &str) -> DbResult<Option<CallSession>> {
    let session = odb
        .db
        .fluent()
        .select()
        .by_id_in(SESSIONS_COLLECTION)
        .parent(&odb.parent)
        .obj::<CallSession>()
        .one(call_sid)
        .await?;
    Ok(session)
}

pub async fn list_memories_for_call(odb: &OrgDb, call_sid: &str) -> DbResult<Vec<Memory>> {
    let memories: Vec<Memory> = odb
        .db
        .fluent()
        .select()
        .from(MEMORIES_COLLECTION)
        .parent(&odb.parent)
        .filter(|q| q.field(path!(Memory::call_sid)).eq(call_sid))
        .obj()
        .query()
        .await?;
    Ok(memories)
}

pub async fn list_bookings_for_call(odb: &OrgDb, call_sid: &str) -> DbResult<Vec<BookingRecord>> {
    let bookings: Vec<BookingRecord> = odb
        .db
        .fluent()
        .select()
        .from(BOOKINGS_COLLECTION)
        .parent(&odb.parent)
        .filter(|q| q.field(path!(BookingRecord::call_sid)).eq(call_sid))
        .obj()
        .query()
        .await?;
    Ok(bookings)
}

/// Remove everything Steve knows about a phone number: the caller profile and
/// all memories. Used to put a test number back into the "new caller" state.
pub async fn forget_caller(odb: &OrgDb, phone: &str) -> DbResult<usize> {
    odb.db
        .fluent()
        .delete()
        .from(CALLERS_COLLECTION)
        .parent(&odb.parent)
        .document_id(phone)
        .execute()
        .await?;

    let docs = odb
        .db
        .fluent()
        .select()
        .from(MEMORIES_COLLECTION)
        .parent(&odb.parent)
        .filter(|q| q.field(path!(Memory::caller_phone)).eq(phone))
        .query()
        .await?;
    let mut removed = 0;
    for doc in docs {
        let id = doc.name.rsplit('/').next().unwrap_or_default().to_string();
        odb.db
            .fluent()
            .delete()
            .from(MEMORIES_COLLECTION)
            .parent(&odb.parent)
            .document_id(&id)
            .execute()
            .await?;
        removed += 1;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Talks to the Firestore project named by `GCP_PROJECT_ID`, under an
    /// organization id nothing else uses, and removes what it wrote:
    /// `cargo test live_usage -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn live_usage_counter_adds_up() {
        dotenvy::dotenv().ok();
        let db = init(&std::env::var("GCP_PROJECT_ID").expect("GCP_PROJECT_ID"))
            .await
            .unwrap();
        let odb = OrgDb::new(&db, "live-test-usage").unwrap();
        let period = format!("test-{}", random_hex(6));

        assert_eq!(get_usage(&odb, &period).await.unwrap(), Usage::default());
        // The first increment creates the document; concurrent ones all land.
        add_usage(&odb, &period, 61).await.unwrap();
        let (a, b, c) = tokio::join!(
            add_usage(&odb, &period, 10),
            add_usage(&odb, &period, 20),
            add_usage(&odb, &period, 30),
        );
        a.and(b).and(c).unwrap();
        let usage = get_usage(&odb, &period).await;

        db.fluent()
            .delete()
            .from(USAGE_COLLECTION)
            .parent(&odb.parent)
            .document_id(&period)
            .execute()
            .await
            .unwrap();
        assert_eq!(
            usage.unwrap(),
            Usage {
                seconds: 121,
                calls: 4
            }
        );
    }
}
