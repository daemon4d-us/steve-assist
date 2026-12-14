import { useCallback, useEffect, useState } from "react";
import { orgUrl } from "../api";
import { LIVE } from "../billing";
import type { Billing, BillingPath } from "../billing";

/** `?billing=success|cancelled`, set by the redirect back from Stripe Checkout. */
function checkoutResult(): string | null {
  return new URLSearchParams(window.location.search).get("billing");
}

function clearCheckoutResult() {
  const url = new URL(window.location.href);
  url.searchParams.delete("billing");
  window.history.replaceState(null, "", url.toString());
}

async function fetchBilling(token: string, refresh: boolean): Promise<Billing> {
  const res = await fetch(orgUrl(`/billing${refresh ? "?refresh=true" : ""}`), {
    headers: { Authorization: `Bearer ${token}` },
  });
  if (!res.ok) throw new Error(`HTTP ${res.status}`);
  return (await res.json()) as Billing;
}

/**
 * The organization's subscription state, and the hand-offs to Stripe
 * Checkout and the Customer Portal.
 */
export function useBilling(token: string) {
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
    async (path: BillingPath) => {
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

  return { billing, confirming, busy, error, redirect };
}

export type BillingState = ReturnType<typeof useBilling>;
