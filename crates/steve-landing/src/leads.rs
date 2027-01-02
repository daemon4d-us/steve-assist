//! Onboarding requests from the landing page.
//!
//! A visitor asks for an onboarding call either on a demo call, where the
//! agent collects the details, or with the page's form. Either way the
//! request is a [`Lead`]: a name, an email address or a phone number, a
//! company name and a type of business. [`LeadMailer`] emails it to the team
//! and, when a [`LeadStore`] is configured, records it.
//!
//! The mailer speaks SMTP, so any mail service works. It is off unless
//! `SMTP_HOST` is set, and without it the demo agent makes no offer.

use std::sync::Arc;
use std::time::Duration;

use lettre::message::Mailbox;
use lettre::message::header::ContentType;
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use serde_json::Value;

/// Where onboarding requests go unless `LEADS_EMAIL_TO` says otherwise.
pub const TEAM_ADDRESS: &str = "hello@creativecaptains.com";

/// Longest one field of a request may be. The text comes from a stranger's
/// speech by way of the model, so it is bounded before it is mailed.
const MAX_FIELD_CHARS: usize = 200;

/// How long one attempt to hand the email to the mail server may take. The
/// caller is waiting on the line meanwhile.
const SEND_TIMEOUT: Duration = Duration::from_secs(12);

/// What a visitor gave when asking for an onboarding call.
#[derive(Debug, Clone, PartialEq)]
pub struct Lead {
    pub name: String,
    pub email: Option<String>,
    pub phone: Option<String>,
    pub company: String,
    pub business_type: String,
}

/// One line of text: no control characters, single spaces, bounded length.
fn clean(value: &Value) -> String {
    let text = value.as_str().unwrap_or("");
    let one_line: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    one_line
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_FIELD_CHARS)
        .collect()
}

/// An address the team could write to: `local@domain.tld`, nothing fancier.
fn valid_email(email: &str) -> bool {
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    let plain = |s: &str| {
        s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._%+-".contains(c))
    };
    !local.is_empty()
        && plain(local)
        && plain(domain)
        && domain
            .split('.')
            .all(|part| !part.is_empty() && !part.starts_with('-'))
        && domain.split('.').count() >= 2
        && email.parse::<lettre::Address>().is_ok()
}

/// Why what a visitor gave does not make a request.
#[derive(Debug, Clone, PartialEq)]
pub enum LeadError {
    /// Fields that were left out.
    Missing(Vec<Field>),
    /// The email address is not one the team could write to.
    Email(String),
    /// The phone number is too short to be one.
    Phone(String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Field {
    Name,
    Company,
    BusinessType,
    /// An email address or a phone number: one of the two is enough.
    Contact,
}

impl LeadError {
    /// For the model on a demo call: what to ask the caller for.
    pub fn for_model(&self) -> String {
        match self {
            Self::Missing(fields) => {
                let names: Vec<&str> = fields
                    .iter()
                    .map(|f| match f {
                        Field::Name => "the caller's name",
                        Field::Company => "the company name",
                        Field::BusinessType => "the type of business",
                        Field::Contact => "an email address or a phone number",
                    })
                    .collect();
                format!("Still needed: {}. Ask for it.", names.join(", "))
            }
            Self::Email(email) => format!(
                "\"{email}\" is not a complete email address. Ask the caller to spell it, or take a phone number instead."
            ),
            Self::Phone(phone) => format!(
                "\"{phone}\" is too short for a phone number. Ask the caller to repeat it with the area code."
            ),
        }
    }

    /// For a visitor filling in the form on the landing page.
    pub fn for_visitor(&self) -> String {
        match self {
            Self::Missing(fields) => {
                let names: Vec<&str> = fields
                    .iter()
                    .map(|f| match f {
                        Field::Name => "your name",
                        Field::Company => "your company's name",
                        Field::BusinessType => "your type of business",
                        Field::Contact => "an email address or a phone number",
                    })
                    .collect();
                format!("Please add {}.", names.join(", "))
            }
            Self::Email(_) => "That email address does not look complete. Please check it.".into(),
            Self::Phone(_) => {
                "That phone number looks too short. Please include the area code.".into()
            }
        }
    }
}

/// Where a request came from, for the team reading the email.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LeadSource<'a> {
    /// Taken by the agent at the end of a demo call.
    DemoCall { business: &'a str, call_id: &'a str },
    /// Typed into the form on the landing page.
    Form,
}

impl Lead {
    /// Read a request from JSON with the fields `name`, `email`, `phone`,
    /// `company` and `business_type`: the arguments of the
    /// `request_onboarding_call` tool, and what the landing page's form
    /// posts.
    pub fn parse(input: &Value) -> Result<Self, LeadError> {
        let name = clean(&input["name"]);
        let company = clean(&input["company"]);
        let business_type = clean(&input["business_type"]);
        // Spoken addresses arrive with stray spaces and capitals.
        let email = clean(&input["email"]).replace(' ', "").to_lowercase();
        let phone = clean(&input["phone"]);

        let missing: Vec<Field> = [
            (Field::Name, name.is_empty()),
            (Field::Company, company.is_empty()),
            (Field::BusinessType, business_type.is_empty()),
            (Field::Contact, email.is_empty() && phone.is_empty()),
        ]
        .into_iter()
        .filter_map(|(field, is_missing)| is_missing.then_some(field))
        .collect();
        if !missing.is_empty() {
            return Err(LeadError::Missing(missing));
        }
        if !email.is_empty() && !valid_email(&email) {
            return Err(LeadError::Email(email));
        }
        if !phone.is_empty() && phone.chars().filter(char::is_ascii_digit).count() < 7 {
            return Err(LeadError::Phone(phone));
        }
        Ok(Self {
            name,
            email: Some(email).filter(|e| !e.is_empty()),
            phone: Some(phone).filter(|p| !p.is_empty()),
            company,
            business_type,
        })
    }

    /// [`Lead::parse`] for the demo agent's tool. The error is written for
    /// the model: it says what to ask the caller for.
    pub fn from_tool_input(input: &Value) -> Result<Self, String> {
        Self::parse(input).map_err(|e| e.for_model())
    }

    pub fn subject(&self) -> String {
        format!("Onboarding call request: {} ({})", self.company, self.name)
    }

    /// The email's text.
    pub fn body(&self, source: LeadSource) -> String {
        let or_none = |v: &Option<String>| v.clone().unwrap_or_else(|| "not given".to_string());
        let (intro, origin, note) = match source {
            LeadSource::DemoCall { business, call_id } => (
                "A visitor asked for an onboarding call at the end of a demo call on the landing page.",
                format!("Demo: {business} (call DEMO{call_id})"),
                "These details were taken by voice, so check the spelling.",
            ),
            LeadSource::Form => (
                "A visitor asked for an onboarding call with the form on the landing page.",
                "Source: the request form".to_string(),
                "The visitor typed these details.",
            ),
        };
        format!(
            "{intro}\n\
             \n\
             Name: {}\n\
             Email: {}\n\
             Phone: {}\n\
             Company: {}\n\
             Type of business: {}\n\
             \n\
             {origin}\n\
             Received: {}\n\
             \n\
             {note}\n",
            self.name,
            or_none(&self.email),
            or_none(&self.phone),
            self.company,
            self.business_type,
            chrono::Utc::now()
                .with_timezone(&chrono_tz::America::Los_Angeles)
                .format("%A, %B %-d, %Y, %-I:%M %p %Z"),
        )
    }
}

/// A setting's value without the quotes someone put around it. An env file
/// loaded by a shell or dotenv loses them, one loaded as a Kubernetes secret
/// (`kubectl create secret --from-env-file`) keeps them as part of the value.
fn unquote(value: &str) -> &str {
    let v = value.trim();
    for quote in ['"', '\''] {
        if let Some(inner) = v
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
            && !inner.contains(quote)
        {
            return inner.trim();
        }
    }
    v
}

/// `address` or `Name <address>`. Apostrophes around the name are dropped:
/// they are not quoting in an email header and would be shown to the reader.
fn parse_mailbox(value: &str) -> Result<Mailbox, String> {
    let mailbox: Mailbox = unquote(value).parse().map_err(|e| format!("{e}"))?;
    let name = mailbox
        .name
        .map(|n| n.trim().trim_matches('\'').trim().to_string())
        .filter(|n| !n.is_empty());
    Ok(Mailbox::new(name, mailbox.email))
}

/// Sends onboarding requests to the team.
pub struct LeadMailer {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    from: Mailbox,
    to: Mailbox,
    /// Where requests are recorded, next to being emailed.
    store: Option<Arc<dyn LeadStore>>,
}

/// One request as it is recorded: what the visitor gave, where it came from
/// and whether the team was emailed about it.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LeadRecord {
    pub name: String,
    pub email: Option<String>,
    pub phone: Option<String>,
    pub company: String,
    pub business_type: String,
    /// `demo_call` or `form`.
    pub source: String,
    /// For a demo call: the business the agent played and the call's id.
    pub demo_business: Option<String>,
    pub call_id: Option<String>,
    /// False when the email to the team could not be sent.
    pub emailed: bool,
    /// Where the team is with it. Every request starts as `new`.
    pub status: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

impl LeadRecord {
    fn new(lead: &Lead, source: LeadSource<'_>, emailed: bool) -> Self {
        let (source, demo_business, call_id) = match source {
            LeadSource::DemoCall { business, call_id } => (
                "demo_call",
                Some(business.to_string()),
                Some(format!("DEMO{call_id}")),
            ),
            LeadSource::Form => ("form", None, None),
        };
        Self {
            name: lead.name.clone(),
            email: lead.email.clone(),
            phone: lead.phone.clone(),
            company: lead.company.clone(),
            business_type: lead.business_type.clone(),
            source: source.to_string(),
            demo_business,
            call_id,
            emailed,
            status: "new".to_string(),
            created_at: chrono::Utc::now(),
        }
    }
}

/// Keeps onboarding requests.
#[async_trait::async_trait]
pub trait LeadStore: Send + Sync {
    async fn record(&self, record: &LeadRecord) -> Result<(), String>;
}

/// The Firestore collection requests are recorded in.
pub const LEADS_COLLECTION: &str = "leads";

/// Requests as documents of the top-level `leads` collection.
pub struct FirestoreLeads {
    db: firestore::FirestoreDb,
}

impl FirestoreLeads {
    /// `None` when `GCP_PROJECT_ID` is unset: requests are emailed only.
    /// Credentials come from `GOOGLE_APPLICATION_CREDENTIALS`.
    pub async fn from_env() -> Option<Self> {
        let project = std::env::var("GCP_PROJECT_ID").ok()?;
        let project = unquote(&project);
        if project.is_empty() {
            return None;
        }
        let db = firestore::FirestoreDb::new(project)
            .await
            .unwrap_or_else(|e| panic!("Firestore for project {project:?}: {e}"));
        tracing::info!("Onboarding requests are recorded in Firestore project {project}");
        Some(Self { db })
    }
}

#[async_trait::async_trait]
impl LeadStore for FirestoreLeads {
    async fn record(&self, record: &LeadRecord) -> Result<(), String> {
        let _: LeadRecord = self
            .db
            .fluent()
            .insert()
            .into(LEADS_COLLECTION)
            .generate_document_id()
            .object(record)
            .execute()
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

impl LeadMailer {
    /// `None` when `SMTP_HOST` is unset: no email can be sent, so no
    /// onboarding call is offered. Other mistakes in the settings stop the
    /// server at start, where they are seen.
    ///
    /// - `SMTP_HOST`, `SMTP_PORT` (default 587): the mail server. Port 465
    ///   means TLS from the first byte; any other port starts in the clear and
    ///   must upgrade with STARTTLS.
    /// - `SMTP_USERNAME`, `SMTP_PASSWORD`: the account to send as.
    /// - `LEADS_EMAIL_FROM` (default `SMTP_USERNAME`) and `LEADS_EMAIL_TO`
    ///   (default [`TEAM_ADDRESS`]).
    pub fn from_env() -> Option<Self> {
        let var = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|v| unquote(&v).to_string())
                .filter(|v| !v.is_empty())
        };
        let host = var("SMTP_HOST")?;
        let port: u16 = var("SMTP_PORT").map_or(587, |p| {
            p.parse()
                .unwrap_or_else(|_| panic!("SMTP_PORT must be a port number, got {p:?}"))
        });
        let username = var("SMTP_USERNAME");
        let from = var("LEADS_EMAIL_FROM")
            .or_else(|| username.clone())
            .expect("LEADS_EMAIL_FROM or SMTP_USERNAME must be set when SMTP_HOST is");
        let from = parse_mailbox(&from)
            .unwrap_or_else(|e| panic!("the sender address {from:?} is not valid: {e}"));
        let to = var("LEADS_EMAIL_TO").unwrap_or_else(|| TEAM_ADDRESS.to_string());
        let to = parse_mailbox(&to)
            .unwrap_or_else(|e| panic!("LEADS_EMAIL_TO {to:?} is not valid: {e}"));

        let builder = if port == 465 {
            AsyncSmtpTransport::<Tokio1Executor>::relay(&host)
        } else {
            AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&host)
        }
        .unwrap_or_else(|e| panic!("SMTP_HOST {host:?} cannot be used: {e}"));
        let mut builder = builder.port(port).timeout(Some(SEND_TIMEOUT));
        if let (Some(user), Some(password)) = (username, var("SMTP_PASSWORD")) {
            builder = builder.credentials(Credentials::new(user, password));
        }
        tracing::info!("Onboarding requests go to {to} through {host}:{port}");
        Some(Self {
            transport: builder.build(),
            from,
            to,
            store: None,
        })
    }

    /// A mailer for a server that takes mail without TLS or a login: a local
    /// relay, or the fake server of a test.
    pub fn unencrypted(host: &str, port: u16, from: &str, to: &str) -> Self {
        Self {
            transport: AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(host)
                .port(port)
                .timeout(Some(SEND_TIMEOUT))
                .build(),
            from: from.parse().expect("valid sender address"),
            to: to.parse().expect("valid recipient address"),
            store: None,
        }
    }

    /// Also record every request in `store`.
    pub fn with_store(mut self, store: Arc<dyn LeadStore>) -> Self {
        self.store = Some(store);
        self
    }

    /// Email one request to the team and record it. The result is the
    /// email's: the record is written in the background either way, marked
    /// with whether the email went out, and a failure to write it is logged.
    pub async fn send(&self, lead: &Lead, source: LeadSource<'_>) -> Result<(), String> {
        let emailed = self.email(lead, source).await;
        if let Some(store) = self.store.clone() {
            let record = LeadRecord::new(lead, source, emailed.is_ok());
            tokio::spawn(async move {
                if let Err(e) = store.record(&record).await {
                    tracing::error!("Onboarding request was NOT recorded ({e}): {record:?}");
                }
            });
        }
        emailed
    }

    /// Email one request to the team. Replying to it writes to the visitor,
    /// when they gave an address.
    async fn email(&self, lead: &Lead, source: LeadSource<'_>) -> Result<(), String> {
        let mut message = Message::builder()
            .from(self.from.clone())
            .to(self.to.clone())
            .subject(lead.subject());
        if let Some(reply_to) = lead
            .email
            .as_deref()
            .and_then(|e| e.parse::<Mailbox>().ok())
        {
            message = message.reply_to(reply_to);
        }
        let message = message
            .header(ContentType::TEXT_PLAIN)
            .body(lead.body(source))
            .map_err(|e| format!("could not build the email: {e}"))?;
        match tokio::time::timeout(SEND_TIMEOUT, self.transport.send(message)).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(format!("the mail server refused the email: {e}")),
            Err(_) => Err("the mail server did not answer in time".to_string()),
        }
    }
}

/// A mail server for tests: takes one message without TLS and hands back
/// what it was sent.
#[cfg(test)]
pub mod fake_smtp {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    /// Start the server. Returns its port and, once a message has been
    /// delivered, everything the client sent.
    pub async fn start() -> (u16, oneshot::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("address").port();
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            let (read, mut write) = socket.into_split();
            let mut lines = BufReader::new(read).lines();
            let mut seen = String::new();
            let mut in_data = false;
            let _ = write.write_all(b"220 fake ESMTP\r\n").await;
            while let Ok(Some(line)) = lines.next_line().await {
                seen.push_str(&line);
                seen.push('\n');
                let upper = line.to_uppercase();
                let reply: &[u8] = if in_data {
                    if line != "." {
                        continue;
                    }
                    in_data = false;
                    b"250 queued\r\n"
                } else if upper.starts_with("EHLO") {
                    b"250-fake\r\n250 8BITMIME\r\n"
                } else if upper.starts_with("DATA") {
                    in_data = true;
                    b"354 go ahead\r\n"
                } else if upper.starts_with("QUIT") {
                    let _ = write.write_all(b"221 bye\r\n").await;
                    break;
                } else {
                    b"250 ok\r\n"
                };
                let _ = write.write_all(reply).await;
                if reply.starts_with(b"250 queued") {
                    break;
                }
            }
            let _ = tx.send(seen);
        });
        (port, rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn full() -> Value {
        json!({
            "name": "Ana  Lopez",
            "email": "Ana.Lopez @Example.com",
            "phone": "626 555 0100",
            "company": "Lopez Family Dental",
            "business_type": "dental practice",
        })
    }

    #[test]
    fn a_complete_request_is_read_and_tidied() {
        let lead = Lead::from_tool_input(&full()).unwrap();
        assert_eq!(lead.name, "Ana Lopez");
        assert_eq!(lead.email.as_deref(), Some("ana.lopez@example.com"));
        assert_eq!(lead.phone.as_deref(), Some("626 555 0100"));
        assert_eq!(
            lead.subject(),
            "Onboarding call request: Lopez Family Dental (Ana Lopez)"
        );
        let body = lead.body(LeadSource::DemoCall {
            business: "Brightside Dental",
            call_id: "abc",
        });
        for line in [
            "Name: Ana Lopez",
            "Email: ana.lopez@example.com",
            "Phone: 626 555 0100",
            "Company: Lopez Family Dental",
            "Type of business: dental practice",
            "Demo: Brightside Dental (call DEMOabc)",
        ] {
            assert!(body.contains(line), "{line} missing from:\n{body}");
        }
    }

    #[test]
    fn either_an_email_or_a_phone_number_is_enough() {
        let mut input = full();
        input["phone"] = Value::Null;
        let lead = Lead::from_tool_input(&input).unwrap();
        assert_eq!(lead.phone, None);
        let typed = lead.body(LeadSource::Form);
        assert!(typed.contains("Phone: not given"));
        assert!(
            typed.contains("with the form on the landing page"),
            "{typed}"
        );
        assert!(!typed.contains("by voice"), "{typed}");

        let mut input = full();
        input["email"] = json!("");
        assert_eq!(Lead::from_tool_input(&input).unwrap().email, None);

        input["phone"] = json!(" ");
        let err = Lead::from_tool_input(&input).unwrap_err();
        assert!(err.contains("an email address or a phone number"), "{err}");
    }

    #[test]
    fn the_model_is_told_what_is_missing_or_wrong() {
        let err =
            Lead::from_tool_input(&json!({ "name": "Ana", "phone": "626 555 0100" })).unwrap_err();
        assert!(err.contains("the company name"), "{err}");
        assert!(err.contains("the type of business"), "{err}");
        assert!(!err.contains("caller's name"), "{err}");
        assert!(!err.contains("phone number"), "{err}");

        for bad in [
            "ana at example dot com",
            "ana@",
            "@example.com",
            "ana@example",
            "ana@exa mple..com",
            "ana@example.com, boss@example.com",
            "ana@example.com\nBcc: x@example.com",
        ] {
            let mut input = full();
            input["email"] = json!(bad);
            let err = Lead::from_tool_input(&input).unwrap_err();
            assert!(err.contains("email address"), "{bad}: {err}");
        }

        let mut input = full();
        input["phone"] = json!("555");
        assert!(Lead::from_tool_input(&input).unwrap_err().contains("phone"));
    }

    #[test]
    fn a_visitor_is_told_what_to_fix_in_plain_words() {
        let err = Lead::parse(&json!({ "name": "Ana", "company": "Lopez Auto" })).unwrap_err();
        assert_eq!(
            err,
            LeadError::Missing(vec![Field::BusinessType, Field::Contact])
        );
        assert_eq!(
            err.for_visitor(),
            "Please add your type of business, an email address or a phone number."
        );
        let mut input = full();
        input["email"] = json!("ana@example");
        assert!(
            Lead::parse(&input)
                .unwrap_err()
                .for_visitor()
                .contains("email address")
        );
    }

    #[test]
    fn fields_are_one_bounded_line_each() {
        let mut input = full();
        input["company"] = json!(format!("Acme\r\nSubject: spam {}", "x".repeat(500)));
        let lead = Lead::from_tool_input(&input).unwrap();
        assert!(!lead.company.contains(['\r', '\n']));
        assert_eq!(lead.company.chars().count(), MAX_FIELD_CHARS);
        assert!(!lead.subject().contains('\n'));
    }

    #[test]
    fn sender_settings_may_be_quoted_the_way_env_files_quote() {
        let plain = "Creative Captains <hello@creativecaptains.com>";
        for written in [
            plain,
            "\"Creative Captains <hello@creativecaptains.com>\"",
            // As a Kubernetes secret keeps it, quotes and all.
            "\"'Creative Captains' <hello@creativecaptains.com>\"",
            "'Creative Captains' <hello@creativecaptains.com>",
            "  \"Creative Captains\" <hello@creativecaptains.com> ",
        ] {
            let m = parse_mailbox(written).unwrap_or_else(|e| panic!("{written}: {e}"));
            assert_eq!(m.name.as_deref(), Some("Creative Captains"), "{written}");
            assert_eq!(m.email.to_string(), "hello@creativecaptains.com");
        }
        let bare = parse_mailbox("'hello@creativecaptains.com'").unwrap();
        assert_eq!(bare.name, None);
        assert!(parse_mailbox("Creative Captains").is_err());
        assert_eq!(unquote("\"p@ss'word\""), "p@ss'word");
        assert_eq!(unquote("it's"), "it's");
    }

    #[tokio::test]
    async fn a_request_is_mailed_to_the_team() {
        let (port, received) = fake_smtp::start().await;
        let mailer = LeadMailer::unencrypted("127.0.0.1", port, "agent@example.test", TEAM_ADDRESS);
        let lead = Lead::from_tool_input(&full()).unwrap();
        mailer.send(&lead, LeadSource::Form).await.unwrap();

        let seen = received.await.unwrap();
        assert!(
            seen.contains("RCPT TO:<hello@creativecaptains.com>"),
            "{seen}"
        );
        assert!(seen.contains("MAIL FROM:<agent@example.test>"), "{seen}");
        assert!(seen.contains("Reply-To: ana.lopez@example.com"), "{seen}");
        assert!(
            seen.contains("Subject: Onboarding call request: Lopez Family Dental (Ana Lopez)"),
            "{seen}"
        );
        assert!(seen.contains("Type of business: dental practice"), "{seen}");
    }

    /// Sends one marked test request through the mail server named by the
    /// `SMTP_*` settings, to `LEADS_EMAIL_TO`:
    /// `cargo test live_smtp -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn live_smtp_send() {
        dotenvy::dotenv().ok();
        let mailer = LeadMailer::from_env().expect("SMTP_HOST");
        let lead = Lead::from_tool_input(&json!({
            "name": "Test Caller (please ignore)",
            "email": "test@example.com",
            "phone": "626 555 0100",
            "company": "Test Company",
            "business_type": "test of the demo's onboarding email",
        }))
        .unwrap();
        mailer.send(&lead, LeadSource::Form).await.unwrap();
    }

    /// A store that keeps what it is given.
    #[derive(Default)]
    pub struct MemoryLeads(pub std::sync::Mutex<Vec<LeadRecord>>);

    #[async_trait::async_trait]
    impl LeadStore for MemoryLeads {
        async fn record(&self, record: &LeadRecord) -> Result<(), String> {
            self.0.lock().unwrap().push(record.clone());
            Ok(())
        }
    }

    async fn recorded(store: &MemoryLeads) -> LeadRecord {
        for _ in 0..100 {
            if let Some(r) = store.0.lock().unwrap().first().cloned() {
                return r;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("nothing was recorded");
    }

    #[tokio::test]
    async fn a_request_is_recorded_whether_or_not_the_email_went_out() {
        let lead = Lead::from_tool_input(&full()).unwrap();

        let (port, _received) = fake_smtp::start().await;
        let store = Arc::new(MemoryLeads::default());
        let mailer = LeadMailer::unencrypted("127.0.0.1", port, "agent@example.test", TEAM_ADDRESS)
            .with_store(store.clone());
        let source = LeadSource::DemoCall {
            business: "Brightside Dental",
            call_id: "abc",
        };
        mailer.send(&lead, source).await.unwrap();
        let r = recorded(&store).await;
        assert_eq!(
            (r.company.as_str(), r.source.as_str(), r.status.as_str()),
            ("Lopez Family Dental", "demo_call", "new")
        );
        assert_eq!(r.call_id.as_deref(), Some("DEMOabc"));
        assert_eq!(r.demo_business.as_deref(), Some("Brightside Dental"));
        assert!(r.emailed);

        // The mail server is down: the request is kept, marked as not emailed.
        let dead = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let store = Arc::new(MemoryLeads::default());
        let mailer = LeadMailer::unencrypted("127.0.0.1", dead, "agent@example.test", TEAM_ADDRESS)
            .with_store(store.clone());
        assert!(mailer.send(&lead, LeadSource::Form).await.is_err());
        let r = recorded(&store).await;
        assert_eq!((r.source.as_str(), r.emailed), ("form", false));
        assert_eq!(r.call_id, None);
    }

    #[tokio::test]
    async fn a_mail_server_that_is_down_is_an_error_not_a_hang() {
        // Nothing listens on this port once the listener is dropped.
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let mailer = LeadMailer::unencrypted("127.0.0.1", port, "agent@example.test", TEAM_ADDRESS);
        let lead = Lead::from_tool_input(&full()).unwrap();
        assert!(mailer.send(&lead, LeadSource::Form).await.is_err());
    }
}
