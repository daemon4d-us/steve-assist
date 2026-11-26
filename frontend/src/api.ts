export const API_BASE = import.meta.env.VITE_API_BASE_URL || "";

// The organization the dashboard is showing. Set by App before the
// dashboard mounts; the dashboard remounts when it changes.
let currentOrgId: string | null = null;

export function setCurrentOrg(orgId: string | null) {
  currentOrgId = orgId;
}

/** URL of an endpoint inside the current organization, e.g. orgUrl("/sessions"). */
export function orgUrl(path: string): string {
  if (!currentOrgId) throw new Error("No organization selected");
  return `${API_BASE}/api/orgs/${encodeURIComponent(currentOrgId)}${path}`;
}

export interface OrgSummary {
  id: string;
  name: string;
  role: string;
}

export interface Me {
  id: string;
  email: string;
  name: string | null;
  orgs: OrgSummary[];
  can_create_org: boolean;
}

export interface InvitePreview {
  org_name: string;
  email: string;
  role: string;
  expires_at: string;
  for_you: boolean;
}

export class HttpError extends Error {
  status: number;
  constructor(status: number) {
    super(`HTTP ${status}`);
    this.status = status;
  }
}

/** Authenticated JSON request against a platform (non-organization) endpoint. */
export async function apiRequest<T>(
  token: string,
  path: string,
  init: { method?: string; body?: unknown } = {}
): Promise<T> {
  const res = await fetch(`${API_BASE}${path}`, {
    method: init.method ?? "GET",
    headers: {
      Authorization: `Bearer ${token}`,
      ...(init.body !== undefined ? { "Content-Type": "application/json" } : {}),
    },
    body: init.body !== undefined ? JSON.stringify(init.body) : undefined,
  });
  if (!res.ok) throw new HttpError(res.status);
  return (await res.json()) as T;
}
