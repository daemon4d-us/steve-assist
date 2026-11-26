import { useCallback, useEffect, useState } from "react";
import { LoginButton } from "./components/LoginButton";
import { Dashboard } from "./Dashboard";
import { Onboarding } from "./components/Onboarding";
import { apiRequest, HttpError, setCurrentOrg } from "./api";
import type { Me } from "./api";

const ORG_KEY = "current_org";

/** The invite token from an invite link (`/?invite=<token>`), if any. */
function inviteFromUrl(): string | null {
  return new URLSearchParams(window.location.search).get("invite");
}

function clearInviteFromUrl() {
  const url = new URL(window.location.href);
  url.searchParams.delete("invite");
  window.history.replaceState(null, "", url.toString());
}

export default function App() {
  const [token, setToken] = useState<string | null>(
    localStorage.getItem("google_token")
  );
  const [me, setMe] = useState<Me | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [orgId, setOrgId] = useState<string | null>(
    localStorage.getItem(ORG_KEY)
  );
  const [invite, setInvite] = useState<string | null>(inviteFromUrl);

  const handleLogin = useCallback((accessToken: string) => {
    localStorage.setItem("google_token", accessToken);
    setToken(accessToken);
  }, []);

  const handleLogout = useCallback(() => {
    localStorage.removeItem("google_token");
    setToken(null);
    setMe(null);
  }, []);

  const selectOrg = useCallback((id: string) => {
    localStorage.setItem(ORG_KEY, id);
    setOrgId(id);
  }, []);

  // Load the account whenever the token changes or a reload is requested.
  const [reloadTick, setReloadTick] = useState(0);
  const reloadMe = useCallback(() => {
    setMe(null);
    setError(null);
    setReloadTick((n) => n + 1);
  }, []);

  useEffect(() => {
    if (!token) return;
    let cancelled = false;
    apiRequest<Me>(token, "/api/me")
      .then((result) => {
        if (cancelled) return;
        setMe(result);
        setError(null);
      })
      .catch((e) => {
        if (cancelled) return;
        if (e instanceof HttpError && e.status === 401) {
          handleLogout();
        } else {
          setError(e instanceof Error ? e.message : "Unknown error");
        }
      });
    return () => {
      cancelled = true;
    };
  }, [token, reloadTick, handleLogout]);

  if (!token) {
    return <LoginButton onLogin={handleLogin} />;
  }

  if (error) {
    return (
      <Centered>
        <p className="mb-4 text-red-600">Could not load your account: {error}</p>
        <button onClick={reloadMe} className="text-blue-600 hover:underline cursor-pointer">
          Try again
        </button>
      </Centered>
    );
  }

  if (!me) {
    return (
      <Centered>
        <p className="text-gray-500">Loading…</p>
      </Centered>
    );
  }

  // An invite link, or an account that belongs to no organization yet.
  if (invite || me.orgs.length === 0) {
    return (
      <Onboarding
        token={token}
        me={me}
        inviteToken={invite}
        onJoined={(id) => {
          clearInviteFromUrl();
          setInvite(null);
          selectOrg(id);
          reloadMe();
        }}
        onDismissInvite={() => {
          clearInviteFromUrl();
          setInvite(null);
        }}
        onLogout={handleLogout}
      />
    );
  }

  // The remembered organization, if the user is still in it; else the first.
  const activeOrg = me.orgs.find((o) => o.id === orgId) ?? me.orgs[0];
  setCurrentOrg(activeOrg.id);

  return (
    <Dashboard
      key={activeOrg.id}
      token={token}
      email={me.email}
      orgs={me.orgs}
      orgId={activeOrg.id}
      onSwitchOrg={selectOrg}
      onLogin={handleLogin}
      onLogout={handleLogout}
    />
  );
}

function Centered({ children }: { children: React.ReactNode }) {
  return (
    <div className="flex min-h-screen items-center justify-center bg-gray-50">
      <div className="rounded-lg bg-white p-8 text-center shadow-md">{children}</div>
    </div>
  );
}
