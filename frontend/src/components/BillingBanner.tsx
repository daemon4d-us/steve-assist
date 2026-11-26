import { useCallback, useEffect, useState } from "react";
import { orgUrl } from "../api";

interface Billing {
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

interface Props {
  token: string;
  isOwner: boolean;
}

const LIVE = ["trialing", "active", "past_due"];

/** `?billing=success|cancelled`, set by the redirect back from Stripe Checkout. */
function checkoutResult(): string | null {
  return new URLSearchParams(window.location.search).get("billing");
}

function clearCheckoutResult() {
  const url = new URL(window.location.href);
  url.searchParams.delete("billing");
  window.history.replaceState(null, "", url.toString());
}

function formatDate(iso: string | null): string {
  if (!iso) return "";
  return new Date(iso).toLocaleDateString(undefined, { month: "long", day: "numeric" });
}

async function fetchBilling(token: string, refresh: boolean): Promise<Billing> {
  const res = await fetch(orgUrl(`/billing${refresh ? "?refresh=true" : ""}`), {
    headers: { Authorization: `Bearer ${token}` },
  });
  if (!res.ok) throw new Error(`HTTP ${res.status}`);
  return (await res.json()) as Billing;
}

/**
 * The organization's subscription state and the way to change it. Renders
 * nothing where billing is off or the organization is exempt.
 */
export function BillingBanner({ token, isOwner }: Props) {
  const [billing, setBilling] = useState<Billing | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [confirming, setConfirming] = useState(checkoutResult() === "success");

  useEffect(() => {
    let cancelled = false;
    const returned = checkoutResult();
    if (returned) clearCheckoutResult();

    async function load() {
      try {
        // Back from Checkout the webhook may not have landed yet, so ask the
        // server to read Stripe, a few times if need be.
        const attempts = returned === "success" ? 5 : 1;
        for (let i = 0; i < attempts && !cancelled; i++) {
          const b = await fetchBilling(token, returned === "success");
          if (cancelled) return;
          setBilling(b);
          if (b.status && LIVE.includes(b.status)) break;
          if (i < attempts - 1) await new Promise((r) => setTimeout(r, 2000));
        }
      } catch (e) {
        if (!cancelled) setError(e instanceof Error ? e.message : "Unknown error");
      } finally {
        if (!cancelled) setConfirming(false);
      }
    }

    load();
    return () => {
      cancelled = true;
    };
  }, [token]);

  const redirect = useCallback(
    async (path: "/billing/checkout" | "/billing/portal") => {
      setBusy(true);
      setError(null);
      try {
        const res = await fetch(orgUrl(path), {
          method: "POST",
          headers: { Authorization: `Bearer ${token}` },
        });
        if (!res.ok) throw new Error(`HTTP ${res.status}`);
        const { url } = (await res.json()) as { url: string };
        window.location.assign(url);
      } catch (e) {
        setError(
          `Could not open the billing page (${e instanceof Error ? e.message : "unknown error"}). Try again.`
        );
        setBusy(false);
      }
    },
    [token]
  );

  if (!billing || !billing.enabled || billing.exempt) return null;

  const status = billing.status;
  let tone: "blue" | "amber" | "red" | "gray" = "gray";
  let message: string;
  let action: { label: string; path: "/billing/checkout" | "/billing/portal" } | null = null;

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

  const tones = {
    blue: "border-blue-200 bg-blue-50 text-blue-800",
    amber: "border-amber-200 bg-amber-50 text-amber-800",
    red: "border-red-200 bg-red-50 text-red-800",
    gray: "border-gray-200 bg-white text-gray-600",
  };
  const buttons = {
    blue: "bg-blue-600 hover:bg-blue-700",
    amber: "bg-amber-600 hover:bg-amber-700",
    red: "bg-red-600 hover:bg-red-700",
    gray: "bg-gray-600 hover:bg-gray-700",
  };

  return (
    <div className="mx-auto max-w-7xl px-6 pt-4">
      <div
        className={`rounded-md border px-4 py-3 text-sm flex items-center justify-between gap-4 ${tones[tone]}`}
      >
        <span>
          {message}
          {billing.outbound_suspended && " Outbound calling is suspended pending a payment review."}
          {action && !isOwner && " Ask an owner of this organization to manage billing."}
          {error && <span className="ml-2 font-medium">{error}</span>}
        </span>
        {action && isOwner && (
          <button
            onClick={() => redirect(action.path)}
            disabled={busy}
            className={`shrink-0 rounded-md px-3 py-1.5 text-sm font-medium text-white disabled:opacity-50 cursor-pointer ${buttons[tone]}`}
          >
            {busy ? "Redirecting..." : action.label}
          </button>
        )}
      </div>
    </div>
  );
}
