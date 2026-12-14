import { billingSummary } from "../billing";
import type { BillingState } from "../hooks/useBilling";

interface Props {
  state: BillingState;
  isOwner: boolean;
}

/**
 * The organization's subscription state and the way to change it. Renders
 * nothing where billing is off or the organization is exempt.
 */
export function BillingBanner({ state, isOwner }: Props) {
  const { billing, confirming, busy, error, redirect } = state;
  if (!billing || !billing.enabled || billing.exempt) return null;

  const { tone, message, action } = billingSummary(billing, confirming);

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
