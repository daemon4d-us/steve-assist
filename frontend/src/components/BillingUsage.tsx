import { LIVE, billingSummary, formatDate } from "../billing";
import type { Billing, Tone, UsagePeriod } from "../billing";
import type { BillingState } from "../hooks/useBilling";

interface Props {
  state: BillingState;
  isOwner: boolean;
  periods: UsagePeriod[];
  usageLoading: boolean;
  usageError: string | null;
}

const BADGES: Record<Tone, string> = {
  blue: "bg-blue-100 text-blue-800",
  amber: "bg-amber-100 text-amber-800",
  red: "bg-red-100 text-red-800",
  gray: "bg-green-100 text-green-800",
};

function statusLabel(billing: Billing): string {
  switch (billing.status) {
    case "trialing":
      return "Free trial";
    case "active":
      return billing.cancel_at_period_end ? "Ending" : "Active";
    case "past_due":
      return "Payment failed";
    default:
      return billing.has_subscribed ? "Ended" : "Not subscribed";
  }
}

/** "December 2026" for a calendar month, otherwise the day the period ends. */
function periodLabel(p: UsagePeriod): string {
  if (p.starts_at) {
    return new Date(p.starts_at).toLocaleDateString(undefined, {
      month: "long",
      year: "numeric",
      timeZone: "UTC",
    });
  }
  const end = new Date(p.ends_at).toLocaleDateString(undefined, {
    month: "short",
    day: "numeric",
    year: "numeric",
  });
  return `Period ending ${end}`;
}

function plural(n: number, word: string): string {
  return `${n.toLocaleString()} ${word}${n === 1 ? "" : "s"}`;
}

function Row({ label, value }: { label: string; value: string }) {
  return (
    <div className="flex justify-between gap-4 py-2 text-sm">
      <dt className="text-gray-500">{label}</dt>
      <dd className="text-right font-medium text-gray-800">{value}</dd>
    </div>
  );
}

function PlanCard({ state, isOwner }: Pick<Props, "state" | "isOwner">) {
  const { billing, confirming, busy, error, redirect } = state;

  let body;
  if (!billing) {
    body = error ? (
      <p className="text-sm text-red-700">Failed to load billing: {error}</p>
    ) : (
      <p className="text-sm text-gray-400">Loading...</p>
    );
  } else if (!billing.enabled || billing.exempt) {
    body = (
      <p className="text-sm text-gray-600">
        {billing.exempt
          ? "This organization is not billed. Nothing is charged and calls are not limited."
          : "Billing is not set up on this server. Nothing is charged and calls are not limited."}
      </p>
    );
  } else {
    const { tone, message, action } = billingSummary(billing, confirming);
    const subscribed = billing.status !== null && LIVE.includes(billing.status);
    const cap = billing.entitlement.minute_cap;
    body = (
      <>
        <div className="flex items-center gap-3">
          <span className="text-2xl font-semibold text-gray-800">$100</span>
          <span className="text-sm text-gray-500">per month</span>
          <span className={`rounded-full px-2.5 py-0.5 text-xs font-medium ${BADGES[tone]}`}>
            {confirming ? "Confirming" : statusLabel(billing)}
          </span>
        </div>
        <p className="mt-3 text-sm text-gray-600">
          {message}
          {billing.outbound_suspended && " Outbound calling is suspended pending a payment review."}
        </p>
        {subscribed && (
          <dl className="mt-4 divide-y divide-gray-100 border-t border-gray-100">
            {billing.status === "trialing" && (
              <Row label="Trial ends" value={formatDate(billing.trial_end)} />
            )}
            {billing.status !== "trialing" && (
              <Row
                label={billing.cancel_at_period_end ? "Subscription ends" : "Next payment"}
                value={formatDate(billing.current_period_end)}
              />
            )}
            {cap !== null && (
              <Row
                label="Included call minutes"
                value={`${cap.toLocaleString()} ${billing.status === "trialing" ? "in the trial" : "per period"}`}
              />
            )}
            <Row
              label="Inbound calls"
              value={billing.entitlement.inbound ? "Answered" : "Not answered"}
            />
            <Row
              label="Outbound calls"
              value={billing.entitlement.outbound ? "Placed" : "Paused"}
            />
          </dl>
        )}
        {error && <p className="mt-3 text-sm font-medium text-red-700">{error}</p>}
        {action && isOwner && (
          <button
            onClick={() => redirect(action.path)}
            disabled={busy}
            className="mt-4 rounded-md bg-blue-600 px-4 py-2 text-sm font-medium text-white hover:bg-blue-700 disabled:opacity-50 cursor-pointer"
          >
            {busy ? "Redirecting..." : action.label}
          </button>
        )}
        {action && !isOwner && (
          <p className="mt-4 text-sm text-gray-500">
            Only an owner of this organization can manage billing.
          </p>
        )}
      </>
    );
  }

  return (
    <section className="rounded-lg bg-white p-6 shadow">
      <h2 className="mb-4 text-sm font-medium uppercase tracking-wider text-gray-500">Plan</h2>
      {body}
    </section>
  );
}

function UsageCard({
  billing,
  current,
  loading,
}: {
  billing: Billing | null;
  current: UsagePeriod | undefined;
  loading: boolean;
}) {
  const cap = billing?.entitlement.minute_cap ?? null;
  const used = current?.minutes ?? 0;
  const ratio = cap ? Math.min(used / cap, 1) : 0;
  const bar = ratio >= 1 ? "bg-red-500" : ratio >= 0.8 ? "bg-amber-500" : "bg-blue-600";

  return (
    <section className="rounded-lg bg-white p-6 shadow">
      <h2 className="mb-4 text-sm font-medium uppercase tracking-wider text-gray-500">
        Usage this period
      </h2>
      {!current ? (
        <p className="text-sm text-gray-400">{loading ? "Loading..." : "No usage recorded."}</p>
      ) : (
        <>
          <div className="flex items-baseline gap-2">
            <span className="text-2xl font-semibold text-gray-800">{used.toLocaleString()}</span>
            <span className="text-sm text-gray-500">
              {cap !== null ? `of ${cap.toLocaleString()} call minutes` : "call minutes, no limit"}
            </span>
          </div>
          {cap !== null && (
            <div
              className="mt-3 h-2 overflow-hidden rounded-full bg-gray-100"
              role="progressbar"
              aria-valuemin={0}
              aria-valuemax={cap}
              aria-valuenow={Math.min(used, cap)}
              aria-label="Call minutes used"
            >
              <div className={`h-full rounded-full ${bar}`} style={{ width: `${ratio * 100}%` }} />
            </div>
          )}
          {cap !== null && used >= cap && (
            <p className="mt-3 text-sm text-red-700">
              The included minutes are used up. Calls are not answered or placed until the next
              period.
            </p>
          )}
          <dl className="mt-4 divide-y divide-gray-100 border-t border-gray-100">
            {cap !== null && (
              <Row label="Minutes left" value={Math.max(cap - used, 0).toLocaleString()} />
            )}
            <Row label="Calls" value={current.calls.toLocaleString()} />
            <Row label="Period" value={periodLabel(current)} />
            <Row
              label={cap !== null ? "Minutes reset on" : "Next period starts"}
              value={formatDate(current.ends_at)}
            />
          </dl>
          <p className="mt-3 text-xs text-gray-400">
            Every call counts, inbound and outbound. A call in progress is never cut off, so a
            period can end slightly over its limit.
          </p>
        </>
      )}
    </section>
  );
}

/** The Billing & Usage tab: the plan, this period's call minutes, and past periods. */
export function BillingUsage({ state, isOwner, periods, usageLoading, usageError }: Props) {
  const current = periods.find((p) => p.current);

  return (
    <div className="space-y-6">
      <div className="grid gap-6 md:grid-cols-2">
        <PlanCard state={state} isOwner={isOwner} />
        <UsageCard billing={state.billing} current={current} loading={usageLoading} />
      </div>

      {usageError && (
        <div className="rounded-md bg-red-50 p-4 text-red-700">
          Failed to load usage: {usageError}
        </div>
      )}

      <div className="overflow-x-auto rounded-lg bg-white shadow">
        <table className="min-w-full divide-y divide-gray-200">
          <thead className="bg-gray-50">
            <tr>
              <th className="px-6 py-3 text-left text-xs font-medium uppercase tracking-wider text-gray-500">
                Period
              </th>
              <th className="px-6 py-3 text-right text-xs font-medium uppercase tracking-wider text-gray-500">
                Calls
              </th>
              <th className="px-6 py-3 text-right text-xs font-medium uppercase tracking-wider text-gray-500">
                Call minutes
              </th>
              <th className="px-6 py-3 text-right text-xs font-medium uppercase tracking-wider text-gray-500">
                Average call
              </th>
            </tr>
          </thead>
          <tbody className="divide-y divide-gray-200">
            {periods.length === 0 ? (
              <tr>
                <td colSpan={4} className="px-6 py-8 text-center text-gray-400">
                  {usageLoading ? "Loading..." : "No usage recorded yet."}
                </td>
              </tr>
            ) : (
              periods.map((p) => (
                <tr key={p.period}>
                  <td className="whitespace-nowrap px-6 py-4 text-sm text-gray-800">
                    {periodLabel(p)}
                    {p.current && (
                      <span className="ml-2 rounded-full bg-blue-100 px-2 py-0.5 text-xs font-medium text-blue-800">
                        Current
                      </span>
                    )}
                  </td>
                  <td className="whitespace-nowrap px-6 py-4 text-right text-sm text-gray-600">
                    {p.calls.toLocaleString()}
                  </td>
                  <td className="whitespace-nowrap px-6 py-4 text-right text-sm text-gray-600">
                    {p.minutes.toLocaleString()}
                  </td>
                  <td className="whitespace-nowrap px-6 py-4 text-right text-sm text-gray-600">
                    {p.calls > 0 ? plural(Math.round(p.seconds / p.calls), "second") : "–"}
                  </td>
                </tr>
              ))
            )}
          </tbody>
        </table>
      </div>
    </div>
  );
}
