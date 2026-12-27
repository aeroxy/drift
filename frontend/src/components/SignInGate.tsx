import { useEffect, useState, type ReactNode } from "react";
import { Loader2, Lock } from "lucide-react";

/** Shows a password form until the API accepts this browser, then renders the app. */
export default function SignInGate({ children }: { children: ReactNode }) {
  const [status, setStatus] = useState<"checking" | "signed-out" | "ready">("checking");
  const [password, setPassword] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    // Only the first answer counts, so a late one cannot undo a sign-in
    const settle = (next: "signed-out" | "ready") => setStatus((s) => (s === "checking" ? next : s));
    fetch("/api/info")
      .then((res) => settle(res.status === 401 ? "signed-out" : "ready"))
      .catch(() => settle("ready"));
  }, []);

  if (status === "checking") return null;
  if (status === "ready") return children;

  const signIn = async () => {
    setSubmitting(true);
    setError(null);
    try {
      const res = await fetch("/api/login", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ password }),
      });
      if (res.ok) {
        setPassword("");
        setStatus("ready");
      } else setError(res.status === 401 ? "Wrong password" : await res.text());
    } catch {
      setError("Network error");
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <div className="h-screen flex items-center justify-center bg-[#0a0a0f]">
      <form
        onSubmit={(e) => {
          e.preventDefault();
          signIn();
        }}
        className="bg-zinc-900 border border-zinc-700 rounded-xl p-6 w-full max-w-sm shadow-2xl"
      >
        <div className="flex items-center gap-3 mb-4">
          <div className="p-2 rounded-lg bg-emerald-500/10">
            <Lock className="w-5 h-5 text-emerald-400" />
          </div>
          <div>
            <h2 className="text-lg font-semibold text-zinc-100">Sign in to drift</h2>
            <p className="text-xs text-zinc-500">Enter the password drift was started with</p>
          </div>
        </div>

        <input
          type="password"
          value={password}
          onChange={(e) => setPassword(e.target.value)}
          placeholder="Password"
          aria-label="Password"
          autoComplete="current-password"
          autoFocus
          disabled={submitting}
          className="w-full px-3 py-2 bg-zinc-800 border border-zinc-700 rounded-lg text-sm text-zinc-200 placeholder:text-zinc-600 focus:outline-none focus:border-emerald-500 focus:ring-1 focus:ring-emerald-500/20 mb-4 disabled:opacity-50"
        />

        {error && <p className="text-xs text-red-400 mb-3 font-mono">{error}</p>}

        <div className="flex justify-end">
          <button
            type="submit"
            disabled={submitting}
            className="flex items-center gap-1.5 px-4 py-1.5 text-sm font-medium bg-emerald-500 hover:bg-emerald-400 text-zinc-900 rounded-lg transition-colors disabled:opacity-50 disabled:cursor-not-allowed"
          >
            {submitting && <Loader2 className="w-3.5 h-3.5 animate-spin" />}
            Sign in
          </button>
        </div>
      </form>
    </div>
  );
}
