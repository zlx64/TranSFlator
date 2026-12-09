import {
  useCallback,
  useEffect,
  useState,
  type FormEvent,
  type ReactNode,
} from "react";
import { Clapperboard } from "lucide-react";
import { api, type AuthStatus } from "@/lib/api";
import { AuthContext } from "./authContext";

// Optional login (AUTH_ENABLED). On load the gate asks the backend whether
// login is on, whether the first account still has to be created, and whether
// this browser already has a session. It then shows the first-run setup form,
// the login form, or the app. Any 401 from the API re-checks (session expired).

export default function AuthGate({ children }: { children: ReactNode }) {
  const [status, setStatus] = useState<AuthStatus | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);

  const refresh = useCallback(async () => {
    try {
      setStatus(await api.authStatus());
      setLoadError(null);
    } catch (e) {
      setLoadError(e instanceof Error ? e.message : "cannot reach the server");
    }
  }, []);

  useEffect(() => {
    // First load; `refresh` sets state only after the request resolves.
    let cancelled = false;
    api
      .authStatus()
      .then((st) => {
        if (!cancelled) setStatus(st);
      })
      .catch((e: unknown) => {
        if (!cancelled)
          setLoadError(e instanceof Error ? e.message : "cannot reach the server");
      });
    const onUnauthorized = () => void refresh();
    window.addEventListener("transflator:unauthorized", onUnauthorized);
    return () => {
      cancelled = true;
      window.removeEventListener("transflator:unauthorized", onUnauthorized);
    };
  }, [refresh]);

  const logout = useCallback(async () => {
    try {
      await api.logout();
    } finally {
      await refresh();
    }
  }, [refresh]);

  if (loadError && !status) {
    return (
      <Centered>
        <p className="text-sm text-danger">Cannot reach the server: {loadError}</p>
        <button
          type="button"
          onClick={() => void refresh()}
          className="mt-4 rounded-lg border border-border px-3 py-2 text-sm"
        >
          Retry
        </button>
      </Centered>
    );
  }
  if (!status) {
    return (
      <Centered>
        <p className="text-sm text-muted">Loading…</p>
      </Centered>
    );
  }
  if (status.auth_enabled && status.setup_required) {
    return <CredentialsForm mode="setup" onDone={refresh} />;
  }
  if (status.auth_enabled && !status.authenticated) {
    return <CredentialsForm mode="login" onDone={refresh} />;
  }
  return (
    <AuthContext.Provider value={{ status, logout }}>
      {children}
    </AuthContext.Provider>
  );
}

function Centered({ children }: { children: ReactNode }) {
  return (
    <div className="flex h-full items-center justify-center bg-background p-4">
      <div className="w-full max-w-sm rounded-xl border border-border bg-surface p-6">
        {children}
      </div>
    </div>
  );
}

const inputCls =
  "w-full rounded-lg border border-border bg-surface-2 px-3 py-2 text-sm outline-none focus:border-accent";

function CredentialsForm({
  mode,
  onDone,
}: {
  mode: "setup" | "login";
  onDone: () => Promise<void>;
}) {
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [confirm, setConfirm] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const setup = mode === "setup";

  async function submit(e: FormEvent) {
    e.preventDefault();
    setError(null);
    if (setup && password !== confirm) {
      setError("Passwords do not match.");
      return;
    }
    setBusy(true);
    try {
      if (setup) await api.setup(username.trim(), password);
      else await api.login(username.trim(), password);
      await onDone();
    } catch (err) {
      setError(err instanceof Error ? err.message : "Something went wrong.");
    } finally {
      setBusy(false);
    }
  }

  return (
    <Centered>
      <form onSubmit={submit} aria-label={setup ? "Create account" : "Log in"}>
        <div className="mb-4 flex items-center gap-2">
          <div className="flex h-8 w-8 items-center justify-center rounded-lg bg-accent/20 text-accent">
            <Clapperboard size={18} />
          </div>
          <h1 className="text-lg font-semibold">
            {setup ? "Welcome to TranSFlator" : "Log in to TranSFlator"}
          </h1>
        </div>
        {setup && (
          <p className="mb-4 text-sm text-muted">
            Create the admin account. You will use it to log in from now on.
          </p>
        )}
        <label className="mb-3 flex flex-col gap-1 text-sm">
          <span className="text-muted">Username</span>
          <input
            autoFocus
            required
            autoComplete="username"
            value={username}
            onChange={(e) => setUsername(e.target.value)}
            className={inputCls}
          />
        </label>
        <label className="mb-3 flex flex-col gap-1 text-sm">
          <span className="text-muted">Password</span>
          <input
            type="password"
            required
            minLength={setup ? 8 : undefined}
            autoComplete={setup ? "new-password" : "current-password"}
            value={password}
            onChange={(e) => setPassword(e.target.value)}
            className={inputCls}
          />
        </label>
        {setup && (
          <label className="mb-3 flex flex-col gap-1 text-sm">
            <span className="text-muted">Confirm password</span>
            <input
              type="password"
              required
              minLength={8}
              autoComplete="new-password"
              value={confirm}
              onChange={(e) => setConfirm(e.target.value)}
              className={inputCls}
            />
            <span className="text-xs text-muted">At least 8 characters.</span>
          </label>
        )}
        {error && (
          <p role="alert" className="mb-3 text-sm text-danger">
            {error}
          </p>
        )}
        <button
          type="submit"
          disabled={busy}
          className="w-full rounded-lg bg-accent px-3 py-2 text-sm font-medium text-accent-foreground hover:bg-accent-2 disabled:opacity-60"
        >
          {busy ? "Please wait…" : setup ? "Create account" : "Log in"}
        </button>
      </form>
    </Centered>
  );
}
