//! Billing endpoints: the organization's billing state, the hand-offs to
//! Stripe Checkout and the Customer Portal, and the Stripe webhook.

use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::handlers::auth::OrgContext;
use crate::services::billing::{self, Entitlement, TRIAL_DAYS};
use crate::services::db;
use crate::services::stripe::StripeClient;
use crate::state::AppState;

fn internal<E: std::fmt::Display>(what: &'static str) -> impl Fn(E) -> StatusCode {
    move |e| {
        tracing::error!("{what}: {e}");
        StatusCode::INTERNAL_SERVER_ERROR
    }
}

/// Stripe could not be reached or refused the request.
fn upstream<E: std::fmt::Display>(what: &'static str) -> impl Fn(E) -> StatusCode {
    move |e| {
        tracing::error!("{what}: {e}");
        StatusCode::BAD_GATEWAY
    }
}

fn stripe(state: &AppState) -> Result<&StripeClient, StatusCode> {
    state.stripe.as_ref().ok_or(StatusCode::NOT_FOUND)
}

#[derive(Serialize)]
pub struct BillingResponse {
    /// False on deployments without Stripe: nothing is billed or limited.
    pub enabled: bool,
    pub exempt: bool,
    pub status: Option<String>,
    pub trial_end: Option<DateTime<Utc>>,
    pub current_period_end: Option<DateTime<Utc>>,
    pub cancel_at_period_end: bool,
    pub outbound_suspended: bool,
    /// The organization has subscribed before, so it gets no second trial
    /// and has a Customer Portal to open.
    pub has_subscribed: bool,
    pub trial_days: u32,
    pub entitlement: Entitlement,
    /// Whole call minutes used in the current period, against
    /// `entitlement.minute_cap`.
    pub minutes_used: u32,
}

#[derive(Deserialize)]
pub struct BillingQuery {
    /// Re-read the subscription from Stripe first. The dashboard asks for
    /// this on return from Checkout, where the webhook may not have landed.
    #[serde(default)]
    pub refresh: bool,
}

pub async fn get_billing(
    State(state): State<Arc<AppState>>,
    ctx: OrgContext,
    Query(query): Query<BillingQuery>,
) -> Result<Json<BillingResponse>, StatusCode> {
    let mut org = db::get_org(ctx.db.global(), &ctx.org_id)
        .await
        .map_err(internal("Failed to load organization"))?
        .ok_or(StatusCode::NOT_FOUND)?;
    if let (true, Some(stripe)) = (query.refresh, state.stripe.as_ref()) {
        match billing::sync_org(&state, stripe, &ctx.org_id).await {
            Ok(Some(fresh)) => org.billing = fresh,
            Ok(None) => {}
            // Stale state is still an answer.
            Err(e) => tracing::error!("Billing refresh for {} failed: {e}", ctx.org_id),
        }
    }
    let allowance = billing::allowance(&state, &org)
        .await
        .map_err(internal("Failed to load usage"))?;
    let billing = org.billing;
    Ok(Json(BillingResponse {
        enabled: state.billing_enabled(),
        exempt: billing.exempt,
        minutes_used: allowance.minutes_used(),
        entitlement: allowance.entitlement,
        has_subscribed: billing.stripe_subscription_id.is_some(),
        status: billing.status,
        trial_end: billing.trial_end,
        current_period_end: billing.current_period_end,
        cancel_at_period_end: billing.cancel_at_period_end,
        outbound_suspended: billing.outbound_suspended,
        trial_days: TRIAL_DAYS,
    }))
}

/// Call time in one metering period.
#[derive(Serialize)]
pub struct UsagePeriod {
    pub period: String,
    /// Known for calendar months only; a Stripe period is named by its end.
    pub starts_at: Option<DateTime<Utc>>,
    pub ends_at: DateTime<Utc>,
    pub seconds: i64,
    /// Whole minutes, counted the way the cap is.
    pub minutes: i64,
    pub calls: i64,
    /// The period calls are being recorded in now.
    pub current: bool,
}

#[derive(Serialize)]
pub struct UsageResponse {
    /// Newest first; the current period is always present, even when empty.
    pub periods: Vec<UsagePeriod>,
}

/// Periods shown in the dashboard's usage history.
const USAGE_HISTORY_PERIODS: usize = 24;

pub async fn get_usage(ctx: OrgContext) -> Result<Json<UsageResponse>, StatusCode> {
    let org = db::get_org(ctx.db.global(), &ctx.org_id)
        .await
        .map_err(internal("Failed to load organization"))?
        .ok_or(StatusCode::NOT_FOUND)?;
    let current = billing::usage_period(&org.billing, Utc::now());
    let mut recorded = db::list_usage(&ctx.db)
        .await
        .map_err(internal("Failed to load usage"))?;
    if !recorded.iter().any(|(period, _)| *period == current) {
        recorded.push((current.clone(), db::Usage::default()));
    }
    let mut periods: Vec<UsagePeriod> = recorded
        .into_iter()
        .filter_map(|(period, usage)| {
            let span = billing::usage_period_span(&period)?;
            Some(UsagePeriod {
                current: period == current,
                period,
                starts_at: span.starts_at,
                ends_at: span.ends_at,
                seconds: usage.seconds,
                minutes: usage.seconds.max(0) / 60,
                calls: usage.calls,
            })
        })
        .collect();
    periods.sort_by(|a, b| b.current.cmp(&a.current).then(b.ends_at.cmp(&a.ends_at)));
    periods.truncate(USAGE_HISTORY_PERIODS);
    Ok(Json(UsageResponse { periods }))
}

#[derive(Serialize)]
pub struct RedirectResponse {
    pub url: String,
}

/// Statuses in which the organization already has a subscription to manage,
/// so a second Checkout would double-bill it.
fn has_live_subscription(status: Option<&str>) -> bool {
    matches!(
        status,
        Some("trialing" | "active" | "past_due" | "unpaid" | "incomplete" | "paused")
    )
}

/// Start (or restart) the subscription: returns a Stripe Checkout URL.
pub async fn create_checkout(
    State(state): State<Arc<AppState>>,
    ctx: OrgContext,
) -> Result<Json<RedirectResponse>, StatusCode> {
    ctx.require_owner()?;
    let stripe = stripe(&state)?;
    let mut org = db::get_org(ctx.db.global(), &ctx.org_id)
        .await
        .map_err(internal("Failed to load organization"))?
        .ok_or(StatusCode::NOT_FOUND)?;
    if org.billing.exempt {
        return Err(StatusCode::CONFLICT);
    }

    let customer_id = billing::ensure_customer(&state, stripe, &org, &ctx.user.email)
        .await
        .map_err(upstream("Failed to create Stripe customer"))?;
    // Decide on Stripe's current state, not on our copy of it.
    if let Some(fresh) = billing::sync_org(&state, stripe, &ctx.org_id)
        .await
        .map_err(upstream("Failed to read subscription"))?
    {
        org.billing = fresh;
    }
    if has_live_subscription(org.billing.status.as_deref()) {
        return Err(StatusCode::CONFLICT);
    }
    // One trial per organization.
    let trial = org
        .billing
        .stripe_subscription_id
        .is_none()
        .then_some(TRIAL_DAYS);

    let origin = &state.dashboard_origin;
    let url = stripe
        .create_checkout_session(
            &customer_id,
            &ctx.org_id,
            trial,
            &format!("{origin}/?billing=success"),
            &format!("{origin}/?billing=cancelled"),
        )
        .await
        .map_err(upstream("Failed to create Checkout session"))?;
    tracing::info!(
        "Checkout started for {} by {} (trial: {})",
        ctx.org_id,
        ctx.user.email,
        trial.is_some()
    );
    Ok(Json(RedirectResponse { url }))
}

/// Card, invoices and cancellation: returns a Stripe Customer Portal URL.
pub async fn create_portal(
    State(state): State<Arc<AppState>>,
    ctx: OrgContext,
) -> Result<Json<RedirectResponse>, StatusCode> {
    ctx.require_owner()?;
    let stripe = stripe(&state)?;
    let org = db::get_org(ctx.db.global(), &ctx.org_id)
        .await
        .map_err(internal("Failed to load organization"))?
        .ok_or(StatusCode::NOT_FOUND)?;
    let customer_id = org.billing.stripe_customer_id.ok_or(StatusCode::CONFLICT)?;
    let url = stripe
        .create_portal_session(&customer_id, &format!("{}/", state.dashboard_origin))
        .await
        .map_err(upstream("Failed to create portal session"))?;
    Ok(Json(RedirectResponse { url }))
}

#[derive(Deserialize)]
struct Event {
    id: String,
    #[serde(rename = "type")]
    event_type: String,
    data: EventData,
}

#[derive(Deserialize)]
struct EventData {
    object: serde_json::Value,
}

/// `POST /stripe/webhook`. Verified against the raw body, deduplicated by
/// event id, and acknowledged only once the event has been acted on, so a
/// failure here makes Stripe deliver it again.
pub async fn webhook(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    let Some(stripe) = state.stripe.as_ref() else {
        return StatusCode::NOT_FOUND;
    };
    let signature = headers
        .get("stripe-signature")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !stripe.verify_webhook(&body, signature) {
        tracing::warn!("Rejected a Stripe webhook with a bad signature");
        return StatusCode::BAD_REQUEST;
    }
    let event: Event = match serde_json::from_slice(&body) {
        Ok(event) => event,
        Err(e) => {
            tracing::error!("Unreadable Stripe event: {e}");
            return StatusCode::BAD_REQUEST;
        }
    };

    match db::stripe_event_processed(&state.firestore_db, &event.id).await {
        Ok(true) => return StatusCode::OK,
        Ok(false) => {}
        Err(e) => {
            tracing::error!("Stripe event lookup failed: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
    }
    if let Err(e) =
        billing::handle_event(&state, stripe, &event.event_type, &event.data.object).await
    {
        tracing::error!(
            "Stripe event {} ({}) failed: {e}",
            event.id,
            event.event_type
        );
        return StatusCode::INTERNAL_SERVER_ERROR;
    }
    if let Err(e) =
        db::mark_stripe_event_processed(&state.firestore_db, &event.id, &event.event_type).await
    {
        // Already acted on; a redelivery only repeats an idempotent sync.
        tracing::error!("Failed to record Stripe event {}: {e}", event.id);
    }
    StatusCode::OK
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_is_refused_while_a_subscription_is_live() {
        for status in [
            "trialing",
            "active",
            "past_due",
            "unpaid",
            "incomplete",
            "paused",
        ] {
            assert!(has_live_subscription(Some(status)), "{status}");
        }
        for status in [None, Some("canceled"), Some("incomplete_expired")] {
            assert!(!has_live_subscription(status), "{status:?}");
        }
    }
}
