//! The handful of Stripe calls billing needs, over plain HTTP: customers,
//! Checkout and Customer Portal sessions, subscription lookups and webhook
//! signature verification. There is no official Stripe SDK for Rust.
//!
//! The API version is pinned, so the response shapes below do not move when
//! the account's default version does.

use chrono::{DateTime, TimeZone, Utc};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::Sha256;

const API_BASE: &str = "https://api.stripe.com/v1";
const API_VERSION: &str = "2026-09-30.endive";

/// How far a webhook's timestamp may be from now. Bounds replay of a
/// captured request.
pub const WEBHOOK_TOLERANCE_SECS: i64 = 300;

pub type StripeError = Box<dyn std::error::Error + Send + Sync>;
pub type StripeResult<T> = Result<T, StripeError>;

pub struct StripeClient {
    http: reqwest::Client,
    api_key: String,
    webhook_secret: Option<String>,
    pub price_id: String,
}

#[derive(Debug, Deserialize)]
struct Created {
    id: String,
}

#[derive(Debug, Deserialize)]
struct SessionUrl {
    url: String,
}

#[derive(Debug, Clone, Deserialize)]
struct List<T> {
    data: Vec<T>,
}

#[derive(Debug, Clone, Deserialize)]
struct SubscriptionItem {
    current_period_end: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawSubscription {
    id: String,
    status: String,
    created: i64,
    trial_end: Option<i64>,
    #[serde(default)]
    cancel_at_period_end: bool,
    cancel_at: Option<i64>,
    items: List<SubscriptionItem>,
}

/// The parts of a Stripe subscription that decide what an organization may do.
#[derive(Debug, Clone, PartialEq)]
pub struct Subscription {
    pub id: String,
    pub status: String,
    pub created: i64,
    pub trial_end: Option<DateTime<Utc>>,
    pub current_period_end: Option<DateTime<Utc>>,
    /// The subscription will end instead of renewing.
    pub cancel_at_period_end: bool,
}

fn timestamp(secs: i64) -> Option<DateTime<Utc>> {
    Utc.timestamp_opt(secs, 0).single()
}

impl From<RawSubscription> for Subscription {
    fn from(raw: RawSubscription) -> Self {
        // Since the 2025 API versions the billing period lives on the
        // subscription's items, not on the subscription.
        let period_end = raw
            .items
            .data
            .iter()
            .filter_map(|i| i.current_period_end)
            .max();
        Self {
            id: raw.id,
            status: raw.status,
            created: raw.created,
            trial_end: raw.trial_end.and_then(timestamp),
            current_period_end: period_end.and_then(timestamp),
            cancel_at_period_end: raw.cancel_at_period_end || raw.cancel_at.is_some(),
        }
    }
}

impl Subscription {
    /// Statuses in which the subscription is over for good.
    pub fn is_terminal(&self) -> bool {
        matches!(self.status.as_str(), "canceled" | "incomplete_expired")
    }
}

/// Parse a subscription object as Stripe returns it.
pub fn parse_subscription(json: &str) -> StripeResult<Subscription> {
    let raw: RawSubscription = serde_json::from_str(json)?;
    Ok(raw.into())
}

/// The subscription that describes a customer's standing: the newest one
/// that is still alive, otherwise the newest one of all.
pub fn pick_subscription(mut subs: Vec<Subscription>) -> Option<Subscription> {
    subs.sort_by_key(|s| (!s.is_terminal(), s.created));
    subs.pop()
}

#[derive(Debug, Deserialize)]
struct Charge {
    customer: Option<String>,
}

impl StripeClient {
    /// Billing is on when `STRIPE_API_KEY` and `STRIPE_PRICE_ID` are set.
    /// Use a restricted key (`rk_...`).
    pub fn from_env() -> Option<Self> {
        let api_key = non_empty_env("STRIPE_API_KEY")?;
        let Some(price_id) = non_empty_env("STRIPE_PRICE_ID") else {
            tracing::error!("STRIPE_API_KEY is set but STRIPE_PRICE_ID is not; billing is off");
            return None;
        };
        let webhook_secret = non_empty_env("STRIPE_WEBHOOK_SECRET");
        if webhook_secret.is_none() {
            tracing::warn!("STRIPE_WEBHOOK_SECRET is not set; Stripe webhooks will be rejected");
        }
        Some(Self {
            http: reqwest::Client::new(),
            api_key,
            webhook_secret,
            price_id,
        })
    }

    async fn send<T: serde::de::DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
    ) -> StripeResult<T> {
        let response = request
            .basic_auth(&self.api_key, None::<&str>)
            .header("Stripe-Version", API_VERSION)
            .send()
            .await?;
        let status = response.status();
        let body = response.text().await?;
        if !status.is_success() {
            return Err(format!("Stripe returned {status}: {}", error_message(&body)).into());
        }
        Ok(serde_json::from_str(&body)?)
    }

    async fn post<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        form: &[(&str, &str)],
        idempotency_key: Option<&str>,
    ) -> StripeResult<T> {
        let mut request = self.http.post(format!("{API_BASE}{path}")).form(form);
        if let Some(key) = idempotency_key {
            request = request.header("Idempotency-Key", key);
        }
        self.send(request).await
    }

    async fn get<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> StripeResult<T> {
        self.send(self.http.get(format!("{API_BASE}{path}")).query(query))
            .await
    }

    /// Create the Stripe customer of an organization. The idempotency key
    /// makes a retried request return the same customer.
    pub async fn create_customer(
        &self,
        org_id: &str,
        org_name: &str,
        email: &str,
    ) -> StripeResult<String> {
        let created: Created = self
            .post(
                "/customers",
                &[
                    ("name", org_name),
                    ("email", email),
                    ("metadata[org_id]", org_id),
                ],
                Some(&format!("steve-customer-{org_id}")),
            )
            .await?;
        Ok(created.id)
    }

    /// A Checkout page that starts the subscription. The card is collected
    /// up front; with `trial_days` the first charge comes after the trial.
    pub async fn create_checkout_session(
        &self,
        customer_id: &str,
        org_id: &str,
        trial_days: Option<u32>,
        success_url: &str,
        cancel_url: &str,
    ) -> StripeResult<String> {
        // A label for comparing checkout flows in the Stripe dashboard.
        let label = format!("steve_subscribe_{}", random_letters(8));
        let trial = trial_days.map(|d| d.to_string());
        let mut form = vec![
            ("mode", "subscription"),
            ("customer", customer_id),
            ("client_reference_id", org_id),
            ("line_items[0][price]", self.price_id.as_str()),
            ("line_items[0][quantity]", "1"),
            ("integration_identifier", label.as_str()),
            ("success_url", success_url),
            ("cancel_url", cancel_url),
        ];
        if let Some(days) = &trial {
            form.push(("subscription_data[trial_period_days]", days.as_str()));
        }
        // `payment_method_types` is deliberately absent: the payment methods
        // offered are configured in the Stripe dashboard.
        let session: SessionUrl = self.post("/checkout/sessions", &form, None).await?;
        Ok(session.url)
    }

    /// A Customer Portal page: card, invoices, cancellation.
    pub async fn create_portal_session(
        &self,
        customer_id: &str,
        return_url: &str,
    ) -> StripeResult<String> {
        let session: SessionUrl = self
            .post(
                "/billing_portal/sessions",
                &[("customer", customer_id), ("return_url", return_url)],
                None,
            )
            .await?;
        Ok(session.url)
    }

    /// The subscription that describes the customer's standing, if they ever
    /// had one.
    pub async fn current_subscription(
        &self,
        customer_id: &str,
    ) -> StripeResult<Option<Subscription>> {
        let list: List<RawSubscription> = self
            .get(
                "/subscriptions",
                &[
                    ("customer", customer_id),
                    ("status", "all"),
                    ("limit", "20"),
                ],
            )
            .await?;
        Ok(pick_subscription(
            list.data.into_iter().map(Subscription::from).collect(),
        ))
    }

    /// The customer a charge belongs to (disputes and fraud warnings name
    /// only the charge).
    pub async fn charge_customer(&self, charge_id: &str) -> StripeResult<Option<String>> {
        if !charge_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err("unusable charge id".into());
        }
        let charge: Charge = self.get(&format!("/charges/{charge_id}"), &[]).await?;
        Ok(charge.customer)
    }

    /// Check a webhook's `Stripe-Signature` header against the raw body.
    pub fn verify_webhook(&self, payload: &[u8], signature_header: &str) -> bool {
        match &self.webhook_secret {
            Some(secret) => webhook_signature_is_valid(
                secret,
                payload,
                signature_header,
                Utc::now().timestamp(),
            ),
            None => false,
        }
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn random_letters(n: usize) -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    (0..n).map(|_| rng.gen_range(b'a'..=b'z') as char).collect()
}

/// The human-readable part of a Stripe error body.
fn error_message(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
        .unwrap_or_else(|| "(no error message)".to_string())
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// Stripe signs `"{t}.{body}"` with HMAC-SHA256 under the endpoint secret
/// and sends `t=<unix>,v1=<hex>[,v1=<hex>...]`. Any matching `v1` passes
/// (there are two while a secret is being rolled).
pub fn webhook_signature_is_valid(
    secret: &str,
    payload: &[u8],
    signature_header: &str,
    now: i64,
) -> bool {
    let mut timestamp = None;
    let mut signatures = Vec::new();
    for part in signature_header.split(',') {
        match part.trim().split_once('=') {
            Some(("t", value)) => timestamp = value.parse::<i64>().ok(),
            Some(("v1", value)) => signatures.push(value),
            _ => {}
        }
    }
    let Some(timestamp) = timestamp else {
        return false;
    };
    if (now - timestamp).abs() > WEBHOOK_TOLERANCE_SECS {
        return false;
    }
    signatures.into_iter().any(|signature| {
        let Some(expected) = decode_hex(signature) else {
            return false;
        };
        let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
            return false;
        };
        mac.update(timestamp.to_string().as_bytes());
        mac.update(b".");
        mac.update(payload);
        // Constant-time comparison.
        mac.verify_slice(&expected).is_ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sign(secret: &str, timestamp: i64, payload: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(format!("{timestamp}.").as_bytes());
        mac.update(payload);
        mac.finalize()
            .into_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    #[test]
    fn webhook_signature_round_trip() {
        let body = br#"{"id":"evt_1"}"#;
        let sig = sign("whsec_test", 1_000, body);
        let header = format!("t=1000,v1={sig}");
        assert!(webhook_signature_is_valid(
            "whsec_test",
            body,
            &header,
            1_100
        ));
        // A second, unrelated v1 (secret being rolled) does not matter.
        let rolled = format!("t=1000,v1={},v1={sig}", "00".repeat(32));
        assert!(webhook_signature_is_valid(
            "whsec_test",
            body,
            &rolled,
            1_100
        ));
    }

    #[test]
    fn webhook_signature_rejects_tampering_and_replay() {
        let body = br#"{"id":"evt_1"}"#;
        let sig = sign("whsec_test", 1_000, body);
        let header = format!("t=1000,v1={sig}");
        assert!(!webhook_signature_is_valid(
            "whsec_other",
            body,
            &header,
            1_000
        ));
        assert!(!webhook_signature_is_valid(
            "whsec_test",
            b"{}",
            &header,
            1_000
        ));
        // Same signature, claimed for another time.
        let moved = format!("t=1001,v1={sig}");
        assert!(!webhook_signature_is_valid(
            "whsec_test",
            body,
            &moved,
            1_001
        ));
        // Too old.
        assert!(!webhook_signature_is_valid(
            "whsec_test",
            body,
            &header,
            1_000 + WEBHOOK_TOLERANCE_SECS + 1
        ));
        assert!(!webhook_signature_is_valid("whsec_test", body, "", 1_000));
        assert!(!webhook_signature_is_valid(
            "whsec_test",
            body,
            "t=1000,v1=zz",
            1_000
        ));
    }

    /// Trimmed from a real `2026-09-30.endive` response: the period end is on
    /// the item, and the top-level field is null.
    const TRIALING: &str = r#"{
        "id": "sub_1", "object": "subscription", "status": "trialing",
        "created": 1795672393, "trial_end": 1796277193,
        "current_period_end": null, "cancel_at_period_end": false, "cancel_at": null,
        "items": {"object": "list", "data": [
            {"id": "si_1", "current_period_start": 1795672393, "current_period_end": 1796277193}
        ]}
    }"#;

    #[test]
    fn subscription_period_comes_from_the_item() {
        let sub = parse_subscription(TRIALING).unwrap();
        assert_eq!(sub.status, "trialing");
        assert_eq!(sub.trial_end.unwrap().timestamp(), 1796277193);
        assert_eq!(sub.current_period_end.unwrap().timestamp(), 1796277193);
        assert!(!sub.cancel_at_period_end);
    }

    #[test]
    fn a_live_subscription_wins_over_a_newer_cancelled_one() {
        let sub = |id: &str, status: &str, created: i64| Subscription {
            id: id.to_string(),
            status: status.to_string(),
            created,
            trial_end: None,
            current_period_end: None,
            cancel_at_period_end: false,
        };
        let picked = pick_subscription(vec![
            sub("old", "canceled", 1),
            sub("live", "active", 2),
            sub("newer", "canceled", 3),
        ]);
        assert_eq!(picked.unwrap().id, "live");
        let picked = pick_subscription(vec![sub("a", "canceled", 1), sub("b", "canceled", 2)]);
        assert_eq!(picked.unwrap().id, "b");
        assert!(pick_subscription(vec![]).is_none());
    }

    /// Talks to the Stripe sandbox named by `STRIPE_API_KEY` /
    /// `STRIPE_PRICE_ID`: `cargo test live_sandbox -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn live_sandbox_round_trip() {
        dotenvy::dotenv().ok();
        let stripe = StripeClient::from_env().expect("STRIPE_API_KEY and STRIPE_PRICE_ID");
        let org = format!("live-test-{}", random_letters(6));
        let customer = stripe
            .create_customer(&org, "Live Test Org", "owner@example.com")
            .await
            .unwrap();
        assert!(customer.starts_with("cus_"));
        // Same idempotency key, same customer.
        let again = stripe
            .create_customer(&org, "Live Test Org", "owner@example.com")
            .await
            .unwrap();
        assert_eq!(customer, again);
        assert!(
            stripe
                .current_subscription(&customer)
                .await
                .unwrap()
                .is_none()
        );

        let checkout = stripe
            .create_checkout_session(
                &customer,
                &org,
                Some(7),
                "https://example.com/?billing=success",
                "https://example.com/?billing=cancelled",
            )
            .await
            .unwrap();
        assert!(checkout.starts_with("https://checkout.stripe.com/"));
        let portal = stripe
            .create_portal_session(&customer, "https://example.com/")
            .await
            .unwrap();
        assert!(portal.starts_with("https://billing.stripe.com/"));

        if let Ok(existing) = std::env::var("STRIPE_TEST_CUSTOMER") {
            let sub = stripe
                .current_subscription(&existing)
                .await
                .unwrap()
                .unwrap();
            println!("{existing}: {sub:?}");
            assert!(sub.current_period_end.is_some());
        }
        let err = stripe
            .charge_customer("ch_does_not_exist")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");
    }

    /// Checks a delivery captured from Stripe itself: the files hold the raw
    /// body, the `Stripe-Signature` header and the endpoint secret.
    #[test]
    #[ignore]
    fn captured_webhook_verifies() {
        let read = |var: &str| std::fs::read(std::env::var(var).expect(var)).unwrap();
        let body = read("STRIPE_CAPTURED_BODY");
        let header = String::from_utf8(read("STRIPE_CAPTURED_SIGNATURE")).unwrap();
        let secret = String::from_utf8(read("STRIPE_CAPTURED_SECRET")).unwrap();
        let t: i64 = header
            .split(',')
            .find_map(|p| p.trim().strip_prefix("t="))
            .unwrap()
            .parse()
            .unwrap();
        assert!(webhook_signature_is_valid(
            secret.trim(),
            &body,
            header.trim(),
            t
        ));
        let mut tampered = body.clone();
        tampered[10] ^= 1;
        assert!(!webhook_signature_is_valid(
            secret.trim(),
            &tampered,
            header.trim(),
            t
        ));
    }
}
