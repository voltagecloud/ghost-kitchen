import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
import { accountId, hostedProvider, providerLabel, type HostedProvider } from "./hosted-accounts";

/**
 * Provider-generic browser connection for one hosted work account. The
 * Sandbox manager starts the provider's own sign-in on the account's hosted
 * runner and reports its authorize link and state. The link is safe to show:
 * the provider's PKCE verifier stays in the runner. A pasted code goes to the
 * runner once and is not kept by Setup, the plugin server or the manager.
 *
 * Claude Code implements it today. Codex (device code) can implement the
 * same reply later; it has no live path while Codex is paused.
 */
export const connectState = z.enum([
  "starting", "waiting_for_browser", "waiting_for_code", "verifying",
  "ready", "expired", "failed", "needs_signin", "cancelled",
  // A terminal sign-in (`buzz-claude-signin connect`) that is still open.
  "waiting",
]);
export type ConnectState = z.infer<typeof connectState>;
/** States in which the runner is still working; Setup polls them. */
export const liveStates: readonly ConnectState[] = ["starting", "waiting_for_browser", "waiting_for_code", "verifying"];
export const pollMs = 3000;

const authorizeHosts = ["claude.com", "claude.ai", "platform.claude.com", "console.anthropic.com"];
/** Same rule as the CLI: HTTPS, a provider sign-in host, no port or credentials. */
export const authorizeUrl = z.string().max(4096).refine(value => {
  try {
    const url = new URL(value);
    return url.protocol === "https:" && authorizeHosts.includes(url.hostname) && !url.port
      && !url.username && !url.password && url.pathname.endsWith("/oauth/authorize");
  } catch { return false; }
}, "Not a provider sign-in link.");
/** The code a provider's callback page shows, such as Claude's `code#state`. */
export const signinCode = z.string().trim().regex(/^[A-Za-z0-9._~#-]{8,1024}$/, "Paste the whole code from the sign-in page.");

/** A sign-in attempt: the runner's Pod UID. Not secret; a code or cancel names it. */
export const attemptId = z.string().regex(/^[A-Za-z0-9-]{1,64}$/);
export const connectReply = z.object({
  account: accountId, state: connectState, attempt: attemptId.optional(),
  url: authorizeUrl.optional(), needs_code: z.boolean().optional(),
  subscription_type: z.string().regex(/^[A-Za-z0-9_-]{1,32}$/).optional(),
}).strip();
export type ConnectReply = z.infer<typeof connectReply>;

const target = z.object({ targetRevision: z.string(), account: accountId, provider: hostedProvider });
export const providerConnect = defineRpc({ name: "setup.provider.connect", input: target, output: connectReply });
export const providerConnectStatus = defineRpc({ name: "setup.provider.connect-status", input: target, output: connectReply });
export const providerConnectCode = defineRpc({ name: "setup.provider.connect-code",
  input: target.extend({ attempt: attemptId, code: signinCode }), output: connectReply });
export const providerConnectCancel = defineRpc({ name: "setup.provider.connect-cancel",
  input: target.extend({ attempt: attemptId.optional() }), output: connectReply });

/** Providers with a live browser connection. Codex is paused. */
export const browserProviders: readonly HostedProvider[] = ["claude"];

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
    case "waiting_for_browser": return { state: "connecting", label: `Approve in the ${name} sign-in page.`, action: "open", cancel: true };
    case "waiting_for_code": return reply.needs_code && reply.url && reply.attempt
      ? { state: "needs_code", label: `Approve in the ${name} sign-in page, then paste the code it shows.`, action: "paste", cancel: true }
      : { state: "connecting", label: `Approve in the ${name} sign-in page.`, action: reply.url ? "open" : null, cancel: true };
    case "waiting": return { state: "terminal", label: "A terminal sign-in is open. Cancel it to sign in in the browser.", action: null, cancel: true };
    case "expired": return { state: "expired", label: "The sign-in expired before it finished.", action: "retry", cancel: false };
    case "failed": return { state: "failed", label: `${name} did not confirm a subscription.`, action: "retry", cancel: false };
    case "ready": return { state: "ready", label: "Ready", action: null, cancel: false };
  }
  return ready ? { state: "ready", label: "Ready", action: null, cancel: false }
    : { state: "idle", label: "Needs sign-in", action: "connect", cancel: false };
}
