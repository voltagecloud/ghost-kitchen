import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
import { accountId, hostedProvider, providerLabel, type HostedProvider } from "./hosted-accounts";

/**
 * Provider-generic browser/device connection for one hosted work account.
 * The Sandbox manager starts the provider's own sign-in on the account's
 * hosted runner and reports its authorize/device link and state. The link is
 * safe to show: PKCE verifiers stay in the runner. A pasted code (Claude or
 * Gemini) goes to the runner once and is never kept. Codex uses device auth
 * with a short copyable `user_code` (`needs_code: false`).
 */
export const connectState = z.enum([
  "starting", "waiting_for_browser", "waiting_for_code", "verifying",
  "ready", "expired", "failed", "needs_signin", "cancelled",
  // A legacy terminal sign-in that is still open.
  "waiting",
]);
export type ConnectState = z.infer<typeof connectState>;
/** States in which the runner is still working; Setup polls them. */
export const liveStates: readonly ConnectState[] = ["starting", "waiting_for_browser", "waiting_for_code", "verifying"];
export const pollMs = 3000;

const claudeAuthorizeHosts = ["claude.com", "claude.ai", "platform.claude.com", "console.anthropic.com"];
const grokAuthorizeHosts = ["accounts.x.ai", "auth.x.ai"];

/** Validate a provider authorize/device link against the manager's allowlist. */
export function isAuthorizeUrlFor(provider: string, value: string): boolean {
  if (value.length > 4096 || /[\p{Cc}]/u.test(value)) return false;
  let url: URL;
  try { url = new URL(value); } catch { return false; }
  if (url.protocol !== "https:" || url.port || url.username || url.password) return false;
  if (provider === "claude") {
    return claudeAuthorizeHosts.includes(url.hostname) && url.pathname.endsWith("/oauth/authorize");
  }
  if (provider === "gemini") {
    return url.hostname === "accounts.google.com" && url.pathname.startsWith("/o/oauth2/") && url.search.length > 1;
  }
  if (provider === "codex") {
    return url.hostname === "auth.openai.com" && url.pathname === "/codex/device" && !url.search && !url.hash;
  }
  if (provider === "grok") {
    return grokAuthorizeHosts.includes(url.hostname)
      && (url.pathname === "/oauth2/device" || url.pathname.startsWith("/oauth2/device/"))
      && !url.hash;
  }
  return false;
}

/** Same rule as the CLI: HTTPS on an allowlisted sign-in host for Claude, Codex, Gemini, or Grok. */
export const authorizeUrl = z.string().max(4096).refine(
  value =>
    isAuthorizeUrlFor("claude", value) ||
    isAuthorizeUrlFor("codex", value) ||
    isAuthorizeUrlFor("gemini", value) ||
    isAuthorizeUrlFor("grok", value),
  "Not a provider sign-in link.",
);

/** Short device-auth user code (for example `ABCD-12345`), display-safe. */
export const userCode = z.string().regex(/^[A-Z0-9]{4,5}-[A-Z0-9]{4,6}$/, "Invalid device sign-in code.");

/** The code a provider's callback page shows (Claude `code#state` or Gemini `4/0A...`). */
export const signinCode = z.string().trim().regex(/^[A-Za-z0-9._~#/%+=-]{8,1024}$/, "Paste the whole code from the sign-in page.");

/** Provider-specific code validation before submitting. */
export const signinCodeFor = (provider: string) => provider === "gemini"
  ? signinCode
  : z.string().trim().regex(/^[A-Za-z0-9._~#-]{8,1024}$/, "Paste the whole code from the sign-in page.");

/** A sign-in attempt: the runner's Pod UID. Not secret; a code or cancel names it. */
export const attemptId = z.string().regex(/^[A-Za-z0-9-]{1,64}$/);
export const connectReply = z.object({
  account: accountId, state: connectState, attempt: attemptId.optional(),
  url: authorizeUrl.optional(), needs_code: z.boolean().optional(),
  user_code: userCode.optional(),
  subscription_type: z.string().regex(/^[A-Za-z0-9_-]{1,32}$/).optional(),
}).strip();
export type ConnectReply = z.infer<typeof connectReply>;

const target = z.object({ targetRevision: z.string(), account: accountId, provider: hostedProvider });
export const providerConnect = defineRpc({ name: "setup.provider.connect", input: target, output: connectReply });
export const providerRenew = defineRpc({ name: "setup.provider.renew", input: target, output: connectReply });
export const providerConnectStatus = defineRpc({ name: "setup.provider.connect-status", input: target, output: connectReply });
export const providerConnectCode = defineRpc({ name: "setup.provider.connect-code",
  input: target.extend({ attempt: attemptId, code: signinCode }), output: connectReply });
export const providerConnectCancel = defineRpc({ name: "setup.provider.connect-cancel",
  input: target.extend({ attempt: attemptId.optional() }), output: connectReply });

/** Providers with inline browser/device connection: all 4 providers. */
export const browserProviders: readonly HostedProvider[] = ["claude", "codex", "gemini", "grok"];

export type RowState = "ready" | "connecting" | "needs_code" | "expired" | "failed" | "idle" | "terminal";
export type RowAction = "open" | "paste" | "retry" | "connect" | null;
export type ConnectRow = { state: RowState; label: string; action: RowAction; cancel: boolean };

/**
 * One state and one next action for an account's row. `ready` is the
 * account's stored status: only the hosted runner's own check sets it.
 */
export function connectRow(provider: string, ready: boolean, reply: ConnectReply | null): ConnectRow {
  const name = providerLabel(provider);
  switch (reply?.state) {
    case "starting": return { state: "connecting", label: `Starting ${name} sign-in…`, action: null, cancel: true };
    case "verifying": return { state: "connecting", label: "Checking the subscription…", action: null, cancel: true };
    case "waiting_for_browser": return {
      state: "connecting",
      label: reply.user_code
        ? `Open the ${name} device sign-in page and enter code ${reply.user_code}.`
        : `Approve in the ${name} sign-in page.`,
      action: reply.url ? "open" : null,
      cancel: true,
    };
    case "waiting_for_code": return reply.needs_code && reply.url && reply.attempt
      ? { state: "needs_code", label: `Approve in the ${name} sign-in page, then paste the code it shows.`, action: "paste", cancel: true }
      : { state: "connecting", label: `Approve in the ${name} sign-in page.`, action: reply.url ? "open" : null, cancel: true };
    case "waiting": return { state: "terminal", label: "A terminal sign-in is open. Cancel it to sign in in the browser.", action: null, cancel: true };
    case "expired": return { state: "expired", label: "The sign-in expired before it finished.", action: "retry", cancel: false };
    case "failed": return { state: "failed", label: `${name} did not confirm a subscription.`, action: "retry", cancel: false };
    case "needs_signin": return { state: "idle", label: "Needs sign-in", action: "connect", cancel: false };
    case "ready": return { state: "ready", label: "Ready", action: null, cancel: false };
  }
  return ready ? { state: "ready", label: "Ready", action: null, cancel: false }
    : { state: "idle", label: "Needs sign-in", action: "connect", cancel: false };
}
