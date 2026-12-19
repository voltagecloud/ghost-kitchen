import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
import { publicKey } from "./contracts";

/**
 * Hosted work accounts and worker account lists, as the Sandbox manager
 * reports them (`docs/work-account-routing.md`). An account's ID is its only
 * reference, and its alias is a display name. The one credential here is a
 * subscription token for the hosted Paseo assistant, which only
 * `hostedSetToken`'s input carries.
 */
export const hostedProviders = [["codex", "Codex"], ["claude", "Claude Code"], ["gemini", "Gemini"]] as const;
export const hostedProvider = z.enum(["codex", "claude", "gemini"]);
export type HostedProvider = z.infer<typeof hostedProvider>;
export const providerLabel = (provider: string) => hostedProviders.find(([id]) => id === provider)?.[1] ?? provider;
export const maxRoutes = 8;
export const accountId = z.string().regex(/^wa_[a-z2-7]{26}$/);
/** 1 to 48 characters, trimmed, without control or invisible format characters. */
export const accountAlias = z.string().refine(alias => {
  const count = [...alias].length;
  return count >= 1 && count <= 48 && alias.trim() === alias &&
    !/[\p{Cc}­؜᠎​-‏‪-‮⁠-⁯﻿￹-￻]/u.test(alias);
}, "Use 1 to 48 visible characters for the account name.");
const revision = z.string().max(256);
export const accountStatus = z.enum(["pending", "ready", "revoked", "on_hold"]);
/** `token` is true when the account holds a subscription token for Paseo; `worker_token` is true when a Claude account uses a concurrent worker token. Older managers omit both. */
export const hostedAccount = z.object({ id: accountId, provider: z.string().min(1), alias: accountAlias,
  org: z.string().nullable(), status: accountStatus, cleanup_pending: z.boolean().optional(),
  token: z.boolean().optional(), worker_token: z.boolean().optional() }).strict();
export type HostedAccount = z.infer<typeof hostedAccount>;
/** The owner's pool in priority tiers. Phase 3 selects from it; this editor only shows it. */
export const accountPool = z.object({ tiers: z.array(z.array(accountId).min(1)).max(4) }).strict();
export const hostedAccounts = z.object({ enabled: z.boolean(), revision, accounts: z.array(hostedAccount).max(32),
  pool: accountPool.optional() }).strict();
export type HostedAccounts = z.infer<typeof hostedAccounts>;
export const accountRoute = z.object({ provider: hostedProvider, account: accountId,
  model: z.string().min(1).max(256).refine(m => m.trim() === m && !/\p{Cc}/u.test(m), "Enter a model without surrounding spaces.").optional() }).strict();
export type AccountRoute = z.infer<typeof accountRoute>;
/** 0 to 8 entries, each account at most once. An empty list clears routing. */
export const accountRoutes = z.array(accountRoute).max(maxRoutes)
  .refine(routes => new Set(routes.map(r => r.account)).size === routes.length, "Add each account at most once.");
/** A list entry that selects from the owner's pool. This editor shows it but cannot edit it. */
export const selectorEntry = z.object({ select: z.object({ provider: z.string().min(1).optional(),
  model: z.string().min(1).max(256).optional() }).strict() }).strict();
export const listEntry = z.union([accountRoute, selectorEntry]);
export type ListEntry = z.infer<typeof listEntry>;
export const isAccountRoute = (entry: ListEntry): entry is AccountRoute => "account" in entry;
/** Fallback after an exhausted list, and provider independence for delegated reviews. */
export const listPolicy = z.object({ fallback: z.enum(["none", "pool"]),
  review_independence: z.enum(["off", "soft", "strict"]) }).strict();
export const threadPin = z.object({ channel_id: z.uuid(), thread_root: z.string().regex(/^[0-9a-f]{64}$/),
  provider: hostedProvider, account: accountId }).strict();
export const workerAccounts = z.object({ agent: publicKey, revision: revision.min(1), routes: z.array(listEntry).max(maxRoutes),
  policy: listPolicy.optional(), compatible_providers: z.array(hostedProvider).max(hostedProviders.length).optional(),
  pins: z.array(threadPin).max(20), pins_truncated: z.boolean() }).strict();
export type WorkerAccounts = z.infer<typeof workerAccounts>;

/** One of the owner's workers and its account IDs in list order. No other agent setting. */
export const workerSummary = z.object({ agent: publicKey, name: z.string().min(1).max(200),
  accounts: z.array(accountId).max(maxRoutes) }).strict();
export type WorkerSummary = z.infer<typeof workerSummary>;
/**
 * The agent roster's account view: each account with its provider, label,
 * readiness and any usage-limit reset (Unix seconds), and each worker's
 * assigned accounts. Readable from the hosted daemon; it holds no secret and
 * no agent instructions.
 */
export const rosterAccounts = z.object({ enabled: z.boolean(), revision,
  accounts: z.array(hostedAccount.extend({ exhausted_until: z.number().int().nonnegative().optional() }).strict()).max(32),
  pool: accountPool.optional(), workers: z.array(workerSummary).max(64), workers_truncated: z.boolean(),
  marks_unavailable: z.boolean() }).strict();
export type RosterAccounts = z.infer<typeof rosterAccounts>;

const target = z.object({ targetRevision: z.string() });
export const hostedList = defineRpc({ name: "setup.work-accounts.list", input: target, output: hostedAccounts });
export const hostedRoster = defineRpc({ name: "setup.work-accounts.roster", input: target, output: rosterAccounts });
export const hostedConnect = defineRpc({ name: "setup.work-accounts.connect",
  input: target.extend({ revision, provider: hostedProvider, alias: accountAlias.optional() }), output: hostedAccounts });
export const hostedRename = defineRpc({ name: "setup.work-accounts.rename",
  input: target.extend({ revision: revision.min(1), account: accountId, alias: accountAlias }), output: hostedAccounts });
/** Authorize the saved workspace token for worker launches with the owner key. */
export const enableCodex = defineRpc({ name: "setup.work-accounts.enable-codex",
  input: target.extend({ revision: revision.min(1), account: accountId }).strict(), output: hostedAccounts });
/** Authorize the saved Claude subscription token for concurrent worker launches with the owner key. */
export const enableClaude = defineRpc({ name: "setup.work-accounts.enable-claude",
  input: target.extend({ revision: revision.min(1), account: accountId }).strict(), output: hostedAccounts });
export const hostedRevoke = defineRpc({ name: "setup.work-accounts.revoke",
  input: target.extend({ revision: revision.min(1), account: accountId }), output: hostedAccounts });
/**
 * A subscription token lets the owner's hosted Paseo assistant use a Claude
 * or Codex account (`docs/work-account-routing.md` §Hosted Paseo assistant).
 * The token goes to the CLI on stdin once; no reply carries it.
 */
export const tokenPrefixes = { claude: "sk-ant-oat01-", codex: "at-" } as const;
export type TokenProvider = keyof typeof tokenPrefixes;
export const takesToken = (provider: string): provider is TokenProvider => provider in tokenPrefixes;
export const maxTokenLength = 8192;
/** The manager's rule (`is_subscription_token`): the provider's prefix, then URL-safe characters. */
const tokenShapes: Record<TokenProvider, RegExp> = { claude: /^sk-ant-oat01-[A-Za-z0-9_-]+$/, codex: /^at-[A-Za-z0-9._-]+$/ };
const tokenText = z.string().trim().max(maxTokenLength, "This token is too long. Paste only the token.")
  .refine(token => !/\s/.test(token), "Paste the token without spaces or line breaks.");
/** Any provider's token, for the RPC input. The manager checks the account's own provider. */
export const subscriptionToken = tokenText.refine(token => Object.values(tokenShapes).some(shape => shape.test(token)),
  "Paste a Claude or ChatGPT subscription token.");
/** The token for one provider, checked before any request. */
export const tokenFor = (provider: TokenProvider) => tokenText.refine(token => tokenShapes[provider].test(token),
  provider === "claude" ? "Paste the token that claude setup-token prints. It starts with sk-ant-oat01-."
    : "Paste a ChatGPT workspace access token. It starts with at-.");
/** Fixed words for refusals the client acts on. */
export const tokenRefusals = {
  delivery: "Saved, but your hosted Paseo daemon was not updated.",
  unsupported: "This Sandbox manager cannot use accounts in Paseo yet, or it did not accept this token.",
} as const;
export const hostedSetToken = defineRpc({ name: "setup.work-accounts.set-token",
  input: target.extend({ revision: revision.min(1), account: accountId, token: subscriptionToken.nullable() }), output: hostedAccounts });
export const workerShow = defineRpc({ name: "setup.work-accounts.show", input: target.extend({ agent: publicKey }), output: workerAccounts });
export const workerAssign = defineRpc({ name: "setup.work-accounts.assign",
  input: target.extend({ agent: publicKey, revision: revision.min(1), routes: accountRoutes }), output: workerAccounts });

/**
 * A hosted Claude account's sign-in runner. The token only opens the owner's
 * terminal to the runner; the Claude sign-in itself never passes through
 * Ghost Kitchen Setup or the manager.
 */
export const claudeSignin = z.object({ account: accountId,
  state: z.enum(["starting", "waiting", "ready", "needs_signin", "cancelled"]),
  token: z.string().regex(/^[0-9a-f]{64}$/).optional(), address: z.union([z.ipv4(), z.ipv6()]).optional(),
  port: z.number().int().min(1).max(65535).optional(),
  subscription_type: z.string().regex(/^[A-Za-z0-9_-]{1,32}$/).optional() }).strict();
export type ClaudeSignin = z.infer<typeof claudeSignin>;
export const hostedSignin = defineRpc({ name: "setup.work-accounts.signin", input: target.extend({ account: accountId }), output: claudeSignin });
export const hostedSigninStatus = defineRpc({ name: "setup.work-accounts.signin-status", input: target.extend({ account: accountId }), output: claudeSignin });
export const hostedSigninCancel = defineRpc({ name: "setup.work-accounts.signin-cancel", input: target.extend({ account: accountId }), output: claudeSignin });

/**
 * Automatic routing (`docs/work-account-routing.md` §Automatic routing). A
 * worker without a custom list uses every ready account of its own provider
 * once its owner has connected one. `setting` is what the owner chose for
 * the worker; `uses` is what its next owner launch uses; `reason` explains
 * a worker that keeps its developer profile; `review` flags a list an
 * older manager cleared.
 */
export const routingSetting = z.enum(["default", "auto", "off", "custom"]);
export type RoutingSetting = z.infer<typeof routingSetting>;
export const ownerDefault = z.enum(["auto", "off"]);
export type OwnerDefault = z.infer<typeof ownerDefault>;
export const routingRow = z.object({ agent: publicKey, name: z.string().min(1).max(200), revision: revision.min(1),
  setting: routingSetting, uses: z.enum(["auto", "developer", "custom", "unknown"]), provider: hostedProvider.optional(),
  accounts: z.array(accountId).max(32), reason: z.string().regex(/^[a-z_]{1,40}$/).optional(), review: z.boolean() }).strict();
export type RoutingRow = z.infer<typeof routingRow>;
const defaultReply = { default: ownerDefault, default_revision: revision };
export const routingPreview = z.object({ ...defaultReply, workers: z.array(routingRow).max(64), workers_truncated: z.boolean() }).strict();
export type RoutingPreview = z.infer<typeof routingPreview>;
export const hostedRouting = defineRpc({ name: "setup.work-accounts.routing", input: target, output: routingPreview });
export const hostedSetDefault = defineRpc({ name: "setup.work-accounts.set-default",
  input: target.extend({ revision, default: ownerDefault }), output: z.object(defaultReply).strict() });
export const hostedSetMode = defineRpc({ name: "setup.work-accounts.set-mode",
  input: target.extend({ agent: publicKey, revision: revision.min(1), mode: z.enum(["default", "auto", "off"]) }),
  output: z.object({ worker: routingRow }).strict() });
