/** Billing state of the current organization, as `GET /billing` returns it. */
export interface Billing {
  enabled: boolean;
  exempt: boolean;
  status: string | null;
  trial_end: string | null;
  current_period_end: string | null;
  cancel_at_period_end: boolean;
  outbound_suspended: boolean;
  has_subscribed: boolean;
  trial_days: number;
  entitlement: { inbound: boolean; outbound: boolean; write: boolean; minute_cap: number | null };
  minutes_used: number;
}

/** Call time in one metering period, as `GET /billing/usage` returns it. */
export interface UsagePeriod {
  period: string;
  /** Known for calendar months only. */
  starts_at: string | null;
  ends_at: string;
  seconds: number;
  minutes: number;
  calls: number;
  current: boolean;
}

export type BillingPath = "/billing/checkout" | "/billing/portal";
export type Tone = "blue" | "amber" | "red" | "gray";

export interface BillingSummary {
  tone: Tone;
  message: string;
  action: { label: string; path: BillingPath } | null;
}

/** Statuses in which the organization has a subscription that takes calls. */
export const LIVE = ["trialing", "active", "past_due"];

export function formatDate(iso: string | null): string {
  if (!iso) return "";
  return new Date(iso).toLocaleDateString(undefined, { month: "long", day: "numeric" });
}

/**
 * The subscription state in one sentence, how urgent it is, and what the
 * owner can do about it. Only meaningful where billing applies (enabled and
 * not exempt).
 */
export function billingSummary(billing: Billing, confirming: boolean): BillingSummary {
  const status = billing.status;
  let tone: Tone = "gray";
  let message: string;
  let action: BillingSummary["action"] = null;

  if (confirming) {
    tone = "blue";
    message = "Confirming your subscription…";
  } else if (status === "trialing") {
    tone = "blue";
    message = billing.cancel_at_period_end
      ? `Free trial. It ends on ${formatDate(billing.trial_end)} and will not renew.`
      : `Free trial until ${formatDate(billing.trial_end)}, then $100 a month.`;
    action = { label: "Manage billing", path: "/billing/portal" };
  } else if (status === "active") {
    message = billing.cancel_at_period_end
      ? `Your subscription ends on ${formatDate(billing.current_period_end)}.`
      : `Subscribed. Next payment on ${formatDate(billing.current_period_end)}.`;
    if (billing.cancel_at_period_end) tone = "amber";
    action = { label: "Manage billing", path: "/billing/portal" };
  } else if (status === "past_due") {
    tone = "red";
    message =
      "The last payment failed. Calls are still answered, but outbound calls are paused until the card is updated.";
    action = { label: "Update card", path: "/billing/portal" };
  } else if (billing.has_subscribed) {
    tone = "red";
    message =
      "Your subscription has ended. Calls are not answered and the dashboard is read-only.";
    action = { label: "Resubscribe for $100 a month", path: "/billing/checkout" };
  } else {
    tone = "amber";
    message = `Start your ${billing.trial_days}-day free trial to get a phone number and take calls. A card is required; nothing is charged until the trial ends, then it is $100 a month.`;
    action = { label: "Start free trial", path: "/billing/checkout" };
  }

  // Included call minutes: shown while subscribed, a warning from 80%, and
  // at 100% the reason calls have stopped.
  const cap = billing.entitlement.minute_cap;
  const used = billing.minutes_used;
  if (!confirming && cap !== null && status && LIVE.includes(status)) {
    const trial = status === "trialing";
    if (used >= cap) {
      tone = "red";
      message = trial
        ? `All ${cap} call minutes of the trial are used. Calls are not answered or placed until the trial ends on ${formatDate(billing.trial_end)}.`
        : `All ${cap} call minutes of this billing period are used. Calls are not answered or placed until the next period starts on ${formatDate(billing.current_period_end)}.`;
    } else {
      message += ` ${used} of ${cap} ${trial ? "trial " : ""}call minutes used${trial ? "" : " this period"}.`;
      if (used >= cap * 0.8 && tone !== "red") tone = "amber";
    }
  }

  return { tone, message, action };
}
