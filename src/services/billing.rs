//! What an organization may do given its billing state, and keeping that
//! state in step with Stripe.
//!
//! Stripe is the authority. Webhooks and the dashboard only ever trigger
//! `sync_org`, which re-reads the customer's subscription from Stripe and
//! writes what it finds, so late, repeated or out-of-order events are
//! harmless.

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::services::db::{self, OrgBilling};
use crate::services::stripe::{StripeClient, StripeResult};
use crate::state::AppState;

pub const TRIAL_DAYS: u32 = 7;
pub const TRIAL_MINUTES: u32 = 60;
pub const PLAN_MINUTES: u32 = 500;

/// What an organization is allowed to do right now.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Entitlement {
    /// Inbound calls are answered.
    pub inbound: bool,
    /// The scheduler places outbound assignment calls.
    pub outbound: bool,
    /// Members may change things in the dashboard (otherwise read-only).
    pub write: bool,
    /// Call minutes included per billing period; `None` is unlimited.
    /// Enforced through `Allowance`.
    pub minute_cap: Option<u32>,
}

impl Entitlement {
    const FULL: Self = Self {
        inbound: true,
        outbound: true,
        write: true,
        minute_cap: None,
    };
    const NONE: Self = Self {
        inbound: false,
        outbound: false,
        write: false,
        minute_cap: None,
    };
}

/// The entitlement table. `billing_enabled` is false on deployments without
/// Stripe, where nothing is ever limited.
pub fn entitlement(billing: &OrgBilling, billing_enabled: bool) -> Entitlement {
    if !billing_enabled || billing.exempt {
        return Entitlement::FULL;
    }
    let mut entitlement = match billing.status.as_deref() {
        Some("trialing") => Entitlement {
            minute_cap: Some(TRIAL_MINUTES),
            ..Entitlement::FULL
        },
        Some("active") => Entitlement {
            minute_cap: Some(PLAN_MINUTES),
            ..Entitlement::FULL
        },
        // Stripe is still retrying the payment: keep answering, stop dialing.
        Some("past_due") => Entitlement {
            outbound: false,
            minute_cap: Some(PLAN_MINUTES),
            ..Entitlement::FULL
        },
        _ => Entitlement::NONE,
    };
    if billing.outbound_suspended {
        entitlement.outbound = false;
    }
    entitlement
}

/// The metering period usage is recorded under. A subscribed organization
/// is metered per Stripe period (the trial is one), named by the period's
/// end, so usage starts from zero when Stripe moves the subscription to its
/// next period. Everyone else is recorded per calendar month.
pub fn usage_period(billing: &OrgBilling, now: DateTime<Utc>) -> String {
    match billing.current_period_end {
        Some(end) => format!("until-{}", end.timestamp()),
        None => now.format("month-%Y-%m").to_string(),
    }
}

/// The span of a metering period, read back from the name `usage_period`
/// gave it. A Stripe period is named by its end alone, so its start is not
/// known; a calendar month has both.
#[derive(Debug, Clone, PartialEq)]
pub struct PeriodSpan {
    pub starts_at: Option<DateTime<Utc>>,
    pub ends_at: DateTime<Utc>,
}

pub fn usage_period_span(period: &str) -> Option<PeriodSpan> {
    use chrono::{Months, NaiveDate, TimeZone};
    if let Some(timestamp) = period.strip_prefix("until-") {
        let ends_at = Utc.timestamp_opt(timestamp.parse().ok()?, 0).single()?;
        return Some(PeriodSpan {
            starts_at: None,
            ends_at,
        });
    }
    let month = period.strip_prefix("month-")?;
    let first = NaiveDate::parse_from_str(&format!("{month}-01"), "%Y-%m-%d").ok()?;
    let next = first.checked_add_months(Months::new(1))?;
    let midnight = |date: NaiveDate| date.and_hms_opt(0, 0, 0).map(|t| t.and_utc());
    Some(PeriodSpan {
        starts_at: Some(midnight(first)?),
        ends_at: midnight(next)?,
    })
}

/// An entitlement together with the call time used against its minute cap.
#[derive(Debug, Clone, PartialEq)]
pub struct Allowance {
    pub entitlement: Entitlement,
    pub used_seconds: i64,
}

impl Allowance {
    /// Whole minutes used in the current period.
    pub fn minutes_used(&self) -> u32 {
        (self.used_seconds.max(0) / 60) as u32
    }

    /// The period's included minutes are used up: no calls in or out until
    /// the next period.
    pub fn cap_reached(&self) -> bool {
        self.entitlement
            .minute_cap
            .is_some_and(|cap| self.minutes_used() >= cap)
    }

    pub fn inbound(&self) -> bool {
        self.entitlement.inbound && !self.cap_reached()
    }

    pub fn outbound(&self) -> bool {
        self.entitlement.outbound && !self.cap_reached()
    }
}

/// The organization's entitlement and its usage in the current period.
pub async fn allowance(state: &AppState, org: &db::Org) -> db::DbResult<Allowance> {
    let odb = state.org_db(&org.id)?;
    let period = usage_period(&org.billing, Utc::now());
    Ok(Allowance {
        entitlement: entitlement(&org.billing, state.billing_enabled()),
        used_seconds: db::get_usage(&odb, &period).await?.seconds,
    })
}

/// Count a finished call against the organization's current period. Every
/// media stream counts, whatever carried it: inbound, outbound or the bridge.
pub async fn record_call(state: &AppState, odb: &db::OrgDb, seconds: u64) {
    if seconds == 0 {
        return;
    }
    let org_id = odb.org_id();
    let result = async {
        let billing = db::get_org(&state.firestore_db, org_id)
            .await?
            .map(|org| org.billing)
            .unwrap_or_default();
        let period = usage_period(&billing, Utc::now());
        db::add_usage(odb, &period, seconds as i64).await?;
        db::DbResult::Ok(period)
    }
    .await;
    match result {
        Ok(period) => tracing::info!("Usage for {org_id}: +{seconds}s in {period}"),
        // Logged with the amount so it can be added by hand.
        Err(e) => tracing::error!("Failed to record {seconds}s of usage for {org_id}: {e}"),
    }
}

impl AppState {
    pub fn billing_enabled(&self) -> bool {
        self.stripe.is_some()
    }

    /// The entitlement of an organization, read from Firestore. An
    /// organization that cannot be loaded is entitled to nothing.
    pub async fn org_entitlement(&self, org_id: &str) -> db::DbResult<Entitlement> {
        if !self.billing_enabled() {
            return Ok(Entitlement::FULL);
        }
        Ok(match db::get_org(&self.firestore_db, org_id).await? {
            Some(org) => entitlement(&org.billing, true),
            None => Entitlement::NONE,
        })
    }

    /// The allowance of an organization, read from Firestore. Without
    /// billing nothing is limited, so nothing is read.
    pub async fn org_allowance(&self, org_id: &str) -> db::DbResult<Allowance> {
        if !self.billing_enabled() {
            return Ok(Allowance {
                entitlement: Entitlement::FULL,
                used_seconds: 0,
            });
        }
        match db::get_org(&self.firestore_db, org_id).await? {
            Some(org) => allowance(self, &org).await,
            None => Ok(Allowance {
                entitlement: Entitlement::NONE,
                used_seconds: 0,
            }),
        }
    }
}

/// Re-read the organization's subscription from Stripe and store it.
pub async fn sync_org(
    state: &AppState,
    stripe: &StripeClient,
    org_id: &str,
) -> StripeResult<Option<OrgBilling>> {
    let Some(org) = db::get_org(&state.firestore_db, org_id).await? else {
        return Ok(None);
    };
    let Some(customer_id) = org.billing.stripe_customer_id else {
        return Ok(Some(org.billing));
    };
    let subscription = stripe.current_subscription(&customer_id).await?;
    let billing = db::update_org_billing(&state.firestore_db, org_id, |b| {
        if let Some(sub) = subscription {
            b.stripe_subscription_id = Some(sub.id);
            b.status = Some(sub.status);
            b.trial_end = sub.trial_end;
            b.current_period_end = sub.current_period_end;
            b.cancel_at_period_end = sub.cancel_at_period_end;
        }
        b.synced_at = Some(Utc::now());
    })
    .await?;
    if let Some(b) = &billing {
        tracing::info!(
            "Billing for {org_id} synced: status={}",
            b.status.as_deref().unwrap_or("none")
        );
    }
    Ok(billing)
}

/// The Stripe customer of an organization, created on first use.
pub async fn ensure_customer(
    state: &AppState,
    stripe: &StripeClient,
    org: &db::Org,
    email: &str,
) -> StripeResult<String> {
    if let Some(id) = &org.billing.stripe_customer_id {
        return Ok(id.clone());
    }
    let customer_id = stripe.create_customer(&org.id, &org.name, email).await?;
    // The lookup table first: an event for this customer must never arrive
    // before we can tell whose it is.
    db::put_stripe_customer(&state.firestore_db, &customer_id, &org.id).await?;
    db::update_org_billing(&state.firestore_db, &org.id, |b| {
        b.stripe_customer_id = Some(customer_id.clone());
    })
    .await?;
    Ok(customer_id)
}

/// What a webhook event asks us to do, worked out from its type alone.
#[derive(Debug, PartialEq)]
pub enum EventAction {
    /// Re-read the subscription of this customer.
    Sync {
        customer: String,
    },
    /// A dispute or fraud warning on this charge: stop outbound calling.
    Suspend {
        charge: String,
    },
    /// A refund was issued; recorded for reconciliation.
    Refund {
        customer: Option<String>,
        charge: String,
    },
    Ignore,
}

fn str_field(object: &serde_json::Value, key: &str) -> Option<String> {
    object.get(key)?.as_str().map(str::to_string)
}

pub fn classify_event(event_type: &str, object: &serde_json::Value) -> EventAction {
    match event_type {
        "checkout.session.completed"
        | "checkout.session.async_payment_succeeded"
        | "customer.subscription.created"
        | "customer.subscription.updated"
        | "customer.subscription.deleted"
        | "customer.subscription.paused"
        | "customer.subscription.resumed"
        | "customer.subscription.trial_will_end"
        | "invoice.paid"
        | "invoice.payment_failed" => match str_field(object, "customer") {
            Some(customer) => EventAction::Sync { customer },
            None => EventAction::Ignore,
        },
        "charge.dispute.created" | "radar.early_fraud_warning.created" => {
            match str_field(object, "charge") {
                Some(charge) => EventAction::Suspend { charge },
                None => EventAction::Ignore,
            }
        }
        "charge.refunded" => match str_field(object, "id") {
            Some(charge) => EventAction::Refund {
                customer: str_field(object, "customer"),
                charge,
            },
            None => EventAction::Ignore,
        },
        _ => EventAction::Ignore,
    }
}

/// Act on a verified webhook event. An error means "deliver it again".
pub async fn handle_event(
    state: &AppState,
    stripe: &StripeClient,
    event_type: &str,
    object: &serde_json::Value,
) -> StripeResult<()> {
    match classify_event(event_type, object) {
        EventAction::Sync { customer } => {
            match db::get_stripe_customer_org(&state.firestore_db, &customer).await? {
                Some(org_id) => {
                    sync_org(state, stripe, &org_id).await?;
                }
                None => tracing::warn!("{event_type} for unknown Stripe customer {customer}"),
            }
        }
        EventAction::Suspend { charge } => {
            let Some(customer) = stripe.charge_customer(&charge).await? else {
                tracing::error!("{event_type} on charge {charge}, which has no customer");
                return Ok(());
            };
            match db::get_stripe_customer_org(&state.firestore_db, &customer).await? {
                Some(org_id) => {
                    db::update_org_billing(&state.firestore_db, &org_id, |b| {
                        b.outbound_suspended = true;
                    })
                    .await?;
                    tracing::error!(
                        "{event_type} on charge {charge}: outbound calling suspended for {org_id}; review it"
                    );
                }
                None => tracing::error!("{event_type} for unknown Stripe customer {customer}"),
            }
        }
        EventAction::Refund { customer, charge } => {
            let org = match &customer {
                Some(c) => db::get_stripe_customer_org(&state.firestore_db, c).await?,
                None => None,
            };
            tracing::info!(
                "Refund on charge {charge} (organization {})",
                org.as_deref().unwrap_or("unknown")
            );
        }
        EventAction::Ignore => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn billing(status: Option<&str>) -> OrgBilling {
        OrgBilling {
            status: status.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn entitlement_table() {
        let trial = entitlement(&billing(Some("trialing")), true);
        assert!(trial.inbound && trial.outbound && trial.write);
        assert_eq!(trial.minute_cap, Some(TRIAL_MINUTES));

        let active = entitlement(&billing(Some("active")), true);
        assert!(active.inbound && active.outbound && active.write);
        assert_eq!(active.minute_cap, Some(PLAN_MINUTES));

        let past_due = entitlement(&billing(Some("past_due")), true);
        assert!(past_due.inbound && !past_due.outbound && past_due.write);

        for status in [None, Some("canceled"), Some("unpaid"), Some("incomplete")] {
            assert_eq!(entitlement(&billing(status), true), Entitlement::NONE);
        }
    }

    #[test]
    fn calls_stop_when_the_included_minutes_are_used() {
        let trial = |used_seconds| Allowance {
            entitlement: entitlement(&billing(Some("trialing")), true),
            used_seconds,
        };
        let almost = trial(i64::from(TRIAL_MINUTES) * 60 - 1);
        assert!(!almost.cap_reached() && almost.inbound() && almost.outbound());
        assert_eq!(almost.minutes_used(), TRIAL_MINUTES - 1);
        let spent = trial(i64::from(TRIAL_MINUTES) * 60);
        assert!(spent.cap_reached() && !spent.inbound() && !spent.outbound());
        // The dashboard stays writable: the cap limits calls, not the account.
        assert!(spent.entitlement.write);

        // The same usage is well within the paid plan.
        let paid = Allowance {
            entitlement: entitlement(&billing(Some("active")), true),
            used_seconds: spent.used_seconds,
        };
        assert!(paid.inbound() && paid.outbound());

        let exempt = Allowance {
            entitlement: Entitlement::FULL,
            used_seconds: 1_000_000,
        };
        assert!(!exempt.cap_reached());
    }

    #[test]
    fn usage_is_metered_per_stripe_period_or_calendar_month() {
        use chrono::TimeZone;
        let now = Utc.with_ymd_and_hms(2026, 11, 26, 12, 0, 0).unwrap();
        assert_eq!(usage_period(&billing(None), now), "month-2026-11");
        let end = Utc.timestamp_opt(1796277193, 0).unwrap();
        let subscribed = OrgBilling {
            current_period_end: Some(end),
            ..billing(Some("trialing"))
        };
        assert_eq!(usage_period(&subscribed, now), "until-1796277193");
        assert!(db::is_valid_id(&usage_period(&subscribed, now)));
        assert!(db::is_valid_id(&usage_period(&billing(None), now)));
    }

    #[test]
    fn a_period_name_gives_back_its_span() {
        use chrono::TimeZone;
        let now = Utc.with_ymd_and_hms(2026, 12, 14, 12, 0, 0).unwrap();
        let month = usage_period_span(&usage_period(&billing(None), now)).unwrap();
        assert_eq!(
            month.starts_at,
            Some(Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap())
        );
        assert_eq!(
            month.ends_at,
            Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap()
        );

        let end = Utc.timestamp_opt(1796277193, 0).unwrap();
        let subscribed = OrgBilling {
            current_period_end: Some(end),
            ..billing(Some("active"))
        };
        assert_eq!(
            usage_period_span(&usage_period(&subscribed, now)),
            Some(PeriodSpan {
                starts_at: None,
                ends_at: end
            })
        );

        for bad in ["", "until-", "until-soon", "month-2026-13", "live-test"] {
            assert_eq!(usage_period_span(bad), None, "{bad}");
        }
    }

    #[test]
    fn exempt_orgs_and_unbilled_deployments_are_unlimited() {
        let exempt = OrgBilling {
            exempt: true,
            ..Default::default()
        };
        assert_eq!(entitlement(&exempt, true), Entitlement::FULL);
        assert_eq!(entitlement(&billing(None), false), Entitlement::FULL);
    }

    #[test]
    fn a_dispute_stops_outbound_only() {
        let disputed = OrgBilling {
            status: Some("active".to_string()),
            outbound_suspended: true,
            ..Default::default()
        };
        let e = entitlement(&disputed, true);
        assert!(e.inbound && !e.outbound && e.write);
    }

    #[test]
    fn events_are_classified_by_type() {
        let sub = json!({"id": "sub_1", "customer": "cus_1"});
        assert_eq!(
            classify_event("customer.subscription.updated", &sub),
            EventAction::Sync {
                customer: "cus_1".to_string()
            }
        );
        assert_eq!(
            classify_event(
                "invoice.paid",
                &json!({"customer": "cus_2", "amount_paid": 0})
            ),
            EventAction::Sync {
                customer: "cus_2".to_string()
            }
        );
        assert_eq!(
            classify_event("charge.dispute.created", &json!({"charge": "ch_1"})),
            EventAction::Suspend {
                charge: "ch_1".to_string()
            }
        );
        assert_eq!(
            classify_event(
                "charge.refunded",
                &json!({"id": "ch_2", "customer": "cus_3"})
            ),
            EventAction::Refund {
                customer: Some("cus_3".to_string()),
                charge: "ch_2".to_string()
            }
        );
        assert_eq!(
            classify_event("customer.created", &json!({"id": "cus_1"})),
            EventAction::Ignore
        );
        // An expanded (object) customer is not a usable id.
        assert_eq!(
            classify_event("invoice.paid", &json!({"customer": {"id": "cus_1"}})),
            EventAction::Ignore
        );
    }
}
