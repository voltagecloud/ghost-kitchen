import { z } from "zod";
import { tokenRefusals } from "../shared/hosted-accounts";

export const accountsUnconfirmed = "Work accounts were not confirmed. Refresh them before retrying. This requires the direct owner identity and a matching manager release.";

const common = new Map<string, string>([
  ["signer_mismatch", "This change needs your owner key. Make it from Ghost Kitchen Setup on your personal host."],
  ["gateway_unavailable", "The hosted daemon's enrollment or delegation could not be read. Retry in a minute."],
  ["gateway_unverified", "Register an agent from Ghost Kitchen Setup on your personal host first, so the manager can confirm this daemon's delegation."],
  ["work_accounts_conflict", "Work accounts changed. Refresh them before trying again."],
  // The account is saved. Only delivery to the daemon needs a user retry.
  ["work_account_delivery_failed", `${tokenRefusals.delivery} Retry to update it.`],
  ["work_account_limit", "You already have the most work accounts the manager keeps. Revoke one you no longer use."],
  ["work_accounts_disabled", "Work account routing is not enabled on this Sandbox manager."],
  ["work_account_claude_disabled", "Claude subscription routing is not enabled on this Sandbox manager."],
  ["work_account_data_tier_denied", "This work account is not cleared for this agent's data sensitivity tier. Raise the account's tier or lower the agent's tier in Ghost Kitchen Setup."],
  ["work_account_busy", "This Claude account's runner is in use. Sign in again when its thread ends."],
  ["work_account_signin_running", "A sign-in for this account is already open. Check it or cancel it first."],
  ["work_account_signin_browser", "A browser sign-in is open for this account. Select Use the browser instead, then Sign in to resume or cancel it."],
  ["work_account_signin_closed", "This sign-in has ended. Start it again."],
  ["work_account_signin_no_code", "This sign-in is not waiting for a code."],
  ["work_account_runner_failed", "The sign-in runner did not respond. Try again."],
  ["work_account_signin_quota", "Every session slot is in use. End a session, then sign in again."],
]);

const unsupportedCodex = "Could not enable this subscription. Refresh accounts and check that the manager supports Codex workers.";
const loginMismatch = "GitHub rejected this read token or it belongs to a different GitHub account than your enrolled login.";
const byAction = new Map<string, Map<string, string>>([
  ["enable-codex", new Map([
    ["invalid_work_accounts", unsupportedCodex],
    ["work_account_unsupported", unsupportedCodex],
  ])],
  ["set-token", new Map([["invalid_work_accounts", tokenRefusals.unsupported]])],
  ["set-credentials", new Map([
    ["github_login_mismatch", loginMismatch],
    ["invalid_git_read_token", "The daemon GitHub read token must be a fine-grained token starting with github_pat_."],
    ["invalid_daemon_via_pair", "Enter both valid Via TOML configuration and the dedicated vault token, or clear both together."],
    ["daemon_not_enrolled", "No hosted Paseo daemon is enrolled yet. Run setup on your personal host first."],
  ])],
]);

const envelope = z.object({
  error: z.literal("error"),
  message: z.string(),
  retryable: z.literal(false),
  work_account: z.unknown().optional(),
});
const refusal = z.object({ outcome: z.literal("refused"), code: z.string().min(1) });

// Older CLIs only named the refusal in the human-readable message.
function legacy(action: string, message: string): string {
  if (action === "set-credentials" && (message.includes("different login") || message.includes("GitHub refused")))
    return loginMismatch;
  for (const [code, guidance] of byAction.get(action) ?? []) if (message.includes(code)) return guidance;
  for (const [code, guidance] of common) if (message.includes(code)) return guidance;
  return accountsUnconfirmed;
}

// Sign-in progress can precede the final stderr record. Never infer a refusal
// from progress, an incomplete record, or the message of a structured error.
export function workAccountFailure(action: string, stderr: string): string {
  const text = stderr.trimEnd();
  const line = text.slice(text.lastIndexOf("\n") + 1).trimStart();
  if (!line.startsWith("{")) {
    // A partial or prefixed JSON record is not a legacy refusal.
    if (line.includes('"') || line.includes("{") || line.startsWith("[")) return accountsUnconfirmed;
    return legacy(action, line);
  }
  let record: unknown;
  try { record = JSON.parse(line); } catch { return accountsUnconfirmed; }
  const parsed = envelope.safeParse(record);
  if (!parsed.success) return accountsUnconfirmed;
  if (!("work_account" in parsed.data)) return legacy(action, parsed.data.message);
  const detail = refusal.safeParse(parsed.data.work_account);
  if (!detail.success) return accountsUnconfirmed;
  const { code } = detail.data;
  return byAction.get(action)?.get(code) ?? common.get(code) ?? accountsUnconfirmed;
}
