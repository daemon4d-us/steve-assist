import { useEffect, useState } from "react";
import { apiRequest, HttpError } from "../api";
import type { InvitePreview, Me, OrgSummary } from "../api";

interface Props {
  token: string;
  me: Me;
  inviteToken: string | null;
  onJoined: (orgId: string) => void | Promise<void>;
  onDismissInvite: () => void;
  onLogout: () => void;
}

/** How a signed-in user gets into an organization: accept an invite, or create one. */
export function Onboarding({ token, me, inviteToken, onJoined, onDismissInvite, onLogout }: Props) {
  return (
    <div className="flex min-h-screen items-center justify-center bg-gray-50 px-4">
      <div className="w-full max-w-md rounded-lg bg-white p-8 shadow-md">
        <h1 className="mb-1 text-2xl font-semibold text-gray-800">Steve Assist</h1>
        <p className="mb-6 text-sm text-gray-500">
          Signed in as {me.email} ·{" "}
          <button onClick={onLogout} className="text-blue-600 hover:underline cursor-pointer">
            Sign out
          </button>
        </p>
        {inviteToken ? (
          <AcceptInvite
            token={token}
            inviteToken={inviteToken}
            onJoined={onJoined}
            onDismiss={onDismissInvite}
          />
        ) : me.can_create_org ? (
          <CreateOrg token={token} onJoined={onJoined} />
        ) : (
          <p className="text-gray-700">
            Your account is not part of an organization yet. Ask an owner to send an invite to{" "}
            <strong>{me.email}</strong>, then open the invite link.
          </p>
        )}
      </div>
    </div>
  );
}

function CreateOrg({ token, onJoined }: { token: string; onJoined: Props["onJoined"] }) {
  const [name, setName] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function submit(e: React.FormEvent) {
    e.preventDefault();
    setBusy(true);
    setError(null);
    try {
      const org = await apiRequest<OrgSummary>(token, "/api/orgs", {
        method: "POST",
        body: {
          name,
          timezone: Intl.DateTimeFormat().resolvedOptions().timeZone,
        },
      });
      await onJoined(org.id);
    } catch (err) {
      setError(err instanceof Error ? err.message : "Unknown error");
      setBusy(false);
    }
  }

  return (
    <form onSubmit={submit}>
      <label htmlFor="org-name" className="mb-1 block text-sm font-medium text-gray-700">
        Organization name
      </label>
      <input
        id="org-name"
        value={name}
        onChange={(e) => setName(e.target.value)}
        maxLength={80}
        required
        autoFocus
        className="mb-4 w-full rounded-md border border-gray-300 px-3 py-2"
      />
      {error && <p className="mb-4 text-sm text-red-600">Could not create it: {error}</p>}
      <button
        type="submit"
        disabled={busy || !name.trim()}
        className="w-full rounded-md bg-blue-600 px-4 py-2 font-medium text-white hover:bg-blue-700 disabled:opacity-50 cursor-pointer"
      >
        {busy ? "Creating…" : "Create organization"}
      </button>
    </form>
  );
}

function inviteProblem(e: unknown): string {
  if (e instanceof HttpError) {
    if (e.status === 404) return "This invite link is not valid.";
    if (e.status === 410) return "This invite has expired or was already used.";
    if (e.status === 403) return "This invite was sent to a different email address.";
  }
  return e instanceof Error ? e.message : "Unknown error";
}

function AcceptInvite({
  token,
  inviteToken,
  onJoined,
  onDismiss,
}: {
  token: string;
  inviteToken: string;
  onJoined: Props["onJoined"];
  onDismiss: () => void;
}) {
  const [preview, setPreview] = useState<InvitePreview | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const path = `/api/invites/${encodeURIComponent(inviteToken)}`;

  useEffect(() => {
    let cancelled = false;
    apiRequest<InvitePreview>(token, path)
      .then((p) => !cancelled && setPreview(p))
      .catch((e) => !cancelled && setError(inviteProblem(e)));
    return () => {
      cancelled = true;
    };
  }, [token, path]);

  async function accept() {
    setBusy(true);
    setError(null);
    try {
      const org = await apiRequest<OrgSummary>(token, `${path}/accept`, { method: "POST" });
      await onJoined(org.id);
    } catch (e) {
      setError(inviteProblem(e));
      setBusy(false);
    }
  }

  if (error) {
    return (
      <>
        <p className="mb-4 text-red-600">{error}</p>
        <button onClick={onDismiss} className="text-blue-600 hover:underline cursor-pointer">
          Continue without it
        </button>
      </>
    );
  }
  if (!preview) return <p className="text-gray-500">Loading invite…</p>;
  if (!preview.for_you) {
    return (
      <>
        <p className="mb-4 text-gray-700">
          This invite to <strong>{preview.org_name}</strong> was sent to{" "}
          <strong>{preview.email}</strong>. Sign out and sign in with that Google account to accept
          it.
        </p>
        <button onClick={onDismiss} className="text-blue-600 hover:underline cursor-pointer">
          Continue without it
        </button>
      </>
    );
  }
  return (
    <>
      <p className="mb-6 text-gray-700">
        You have been invited to join <strong>{preview.org_name}</strong> as{" "}
        {preview.role === "owner" ? "an owner" : "a member"}.
      </p>
      <button
        onClick={accept}
        disabled={busy}
        className="w-full rounded-md bg-blue-600 px-4 py-2 font-medium text-white hover:bg-blue-700 disabled:opacity-50 cursor-pointer"
      >
        {busy ? "Joining…" : `Join ${preview.org_name}`}
      </button>
    </>
  );
}
