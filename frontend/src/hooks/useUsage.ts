import { useEffect, useState } from "react";
import { orgUrl } from "../api";
import type { UsagePeriod } from "../billing";

/** Call time per metering period, newest first; the first is the current one. */
export function useUsage(token: string) {
  const [periods, setPeriods] = useState<UsagePeriod[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;

    async function fetchUsage() {
      try {
        const res = await fetch(orgUrl("/billing/usage"), {
          headers: { Authorization: `Bearer ${token}` },
        });
        if (!res.ok) throw new Error(`HTTP ${res.status}`);
        const data = (await res.json()) as { periods: UsagePeriod[] };
        if (!cancelled) {
          setPeriods(data.periods);
          setError(null);
        }
      } catch (e) {
        if (!cancelled) setError(e instanceof Error ? e.message : "Unknown error");
      } finally {
        if (!cancelled) setLoading(false);
      }
    }

    fetchUsage();
    const interval = setInterval(fetchUsage, 30_000);
    return () => {
      cancelled = true;
      clearInterval(interval);
    };
  }, [token]);

  return { periods, loading, error };
}
