import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
import { githubOwner, accountProfile, gatewayPermission, publicKey } from "./contracts";

/**
 * Hosted work accounts, routing policy, and worker account lists, as the
 * Sandbox manager reports them (`docs/work-account-routing.md`). An account's
 * ID is its only reference, and its alias is a display name.
 */
export const hostedProviders = [["codex", "Codex"], ["claude", "Claude Code"], ["gemini", "Gemini"], ["grok", "Grok"]] as const;
export const hostedProvider = z.enum(["codex", "claude", "gemini", "grok"]);
export type HostedProvider = z.infer<typeof hostedProvider>;
export const providerLabel = (provider: string) => hostedProviders.find(([id]) => id === provider)?.[1] ?? provider;
export const dataTiers = ["public", "private", "confidential"] as const;
export const dataTier = z.enum(dataTiers);
export type DataTier = z.infer<typeof dataTier>;
export const dataTierLabels: Record<DataTier, string> = {
  public: "Public repos only",
  private: "Private repos",
  confidential: "Confidential / TEE",
};
export const defaultAccountDataTier = (provider: string): DataTier => provider === "grok" ? "public" : "private";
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

/** Complexity level identifier (for example `standard` or `deep`). */
export const levelName = z.string().regex(/^[a-z0-9][a-z0-9_-]{0,31}$/, "Use lowercase letters, digits, hyphens, or underscores.");
export const modelEfforts = ["low", "medium", "high", "xhigh"] as const;
export type ModelEffort = (typeof modelEfforts)[number];
const modelString = z.string().min(1).max(256).refine(m => m.trim() === m && !/\p{Cc}/u.test(m), "Enter a model without surrounding spaces.");
const effortString = z.string().regex(/^[A-Za-z0-9_-]{1,64}$/, "Use letters, digits, hyphens, or underscores for effort.");

export const providerTarget = z.object({
  model: modelString.optional(),
  effort: effortString.optional(),
}).strict();
export type ProviderTarget = z.infer<typeof providerTarget>;

export const levelSpec = z.object({
  claude: providerTarget.optional(),
  codex: providerTarget.optional(),
  gemini: providerTarget.optional(),
  grok: providerTarget.optional(),
}).strict();
export type LevelSpec = z.infer<typeof levelSpec>;

export const modelPolicy = z.object({
  version: z.literal(1),
  default_level: levelName,
  levels: z.record(levelName, levelSpec).refine(
    levels => Object.keys(levels).length >= 1 && Object.keys(levels).length <= 8,
    "Define 1 to 8 policy levels.",
  ),
}).strict().refine(policy => policy.default_level in policy.levels, "Default level must be defined.");
export type ModelPolicy = z.infer<typeof modelPolicy>;

/**
 * One model a provider offers, from the daemon's `paseo provider models`.
 * `efforts` are the model's reasoning effort IDs when the provider reports them.
 */
export const providerModel = z.object({
  id: modelString,
  description: z.string().max(200).optional(),
  efforts: z.array(effortString).max(16).optional(),
  default_effort: effortString.optional(),
}).strict();
export type ProviderModel = z.infer<typeof providerModel>;
/** Each provider's models, or null when they cannot be listed (enter the model as text). */
export const providerModels = z.object({
  codex: z.array(providerModel).max(64).nullable(),
  claude: z.array(providerModel).max(64).nullable(),
  gemini: z.array(providerModel).max(64).nullable(),
  grok: z.array(providerModel).max(64).nullable(),
}).strict();
export type ProviderModels = z.infer<typeof providerModels>;

export const defaultModelPolicy: ModelPolicy = {
  version: 1,
  default_level: "standard",
  levels: {
    standard: {
      claude: { model: "claude-sonnet-4-6", effort: "medium" },
      codex: { model: "gpt-5.4", effort: "medium" },
      gemini: { model: "gemini-2.5-pro", effort: "medium" },
      grok: { model: "grok-4.6", effort: "medium" },
    },
    deep: {
      claude: { model: "claude-opus-4-6", effort: "high" },
      codex: { model: "gpt-5.4", effort: "high" },
      gemini: { model: "gemini-2.5-pro", effort: "high" },
      grok: { model: "grok-4.6", effort: "high" },
    },
  },
};

/** `token` is true when the account holds a subscription token for Paseo; older managers omit it. */
export const hostedAccount = z.object({
  id: accountId, provider: z.string().min(1), alias: accountAlias,
  org: z.string().nullable(), status: accountStatus, cleanup_pending: z.boolean().optional(),
  token: z.boolean().optional(),
  token_expires_at: z.number().int().nonnegative().optional(),
  max_data_tier: dataTier.optional(),
  exhausted_until: z.number().int().nonnegative().optional(),
  needs_signin: z.boolean().optional(),
}).strict();
export type HostedAccount = z.infer<typeof hostedAccount>;

/** The owner's pool in priority tiers (at most 4 non-empty tiers, no duplicate accounts). */
export const accountPool = z.object({
  tiers: z.array(z.array(accountId).min(1)).max(4).refine(tiers => {
    const ids = tiers.flat();
    return new Set(ids).size === ids.length && ids.length <= 32;
  }, "List each account at most once in the pool."),
}).strict();
export type AccountPool = z.infer<typeof accountPool>;

export const hostedAccounts = z.object({
  enabled: z.boolean(), revision, accounts: z.array(hostedAccount).max(32),
  pool: accountPool.optional(),
  model_policy: modelPolicy.optional(),
}).strict();
export type HostedAccounts = z.infer<typeof hostedAccounts>;

export const accountRoute = z.object({
  provider: hostedProvider, account: accountId,
  model: modelString.optional(),
}).strict();
export type AccountRoute = z.infer<typeof accountRoute>;

/** 0 to 8 account entries, each account at most once. An empty list clears routing. */
export const accountRoutes = z.array(accountRoute).max(maxRoutes)
  .refine(routes => new Set(routes.map(r => r.account)).size === routes.length, "Add each account at most once.");

/** A list entry that selects from the owner's pool (optionally pinned to one provider). */
export const selectorEntry = z.object({
  select: z.object({
    provider: hostedProvider.optional(),
    model: modelString.optional(),
  }).strict().refine(s => !s.model || !!s.provider, "Choose a provider before setting a model."),
}).strict();
export type SelectorEntry = z.infer<typeof selectorEntry>;

export const listEntry = z.union([accountRoute, selectorEntry]);
export type ListEntry = z.infer<typeof listEntry>;
export const isAccountRoute = (entry: ListEntry): entry is AccountRoute => "account" in entry;

export const listEntries = z.array(listEntry).max(maxRoutes).refine(entries => {
  const seenAccounts = new Set<string>();
  const seenSelectors = new Set<string>();
  for (const entry of entries) {
    if (isAccountRoute(entry)) {
      if (seenAccounts.has(entry.account)) return false;
      seenAccounts.add(entry.account);
    } else {
      const key = JSON.stringify(entry.select);
      if (seenSelectors.has(key)) return false;
      seenSelectors.add(key);
    }
  }
  return true;
}, "Add each account or selector at most once.");

/** Fallback after an exhausted list, and provider independence for delegated reviews. */
export const listPolicy = z.object({
  fallback: z.enum(["none", "pool"]),
  review_independence: z.enum(["off", "soft", "strict"]),
}).strict();

export const threadPin = z.object({
  channel_id: z.uuid(), thread_root: z.string().regex(/^[0-9a-f]{64}$/),
  provider: hostedProvider, account: accountId,
}).strict();

export const workerAccounts = z.object({
  agent: publicKey, revision: revision.min(1), routes: z.array(listEntry).max(maxRoutes),
  policy: listPolicy.optional(), compatible_providers: z.array(hostedProvider).max(hostedProviders.length).optional(),
  pins: z.array(threadPin).max(20), pins_truncated: z.boolean(),
  level: levelName.optional(),
  data_tier: dataTier.optional(),
}).strict();
export type WorkerAccounts = z.infer<typeof workerAccounts>;

/** One of the owner's workers and its account IDs in list order. No other agent setting. */
export const workerSummary = z.object({
  agent: publicKey, name: z.string().min(1).max(200),
  accounts: z.array(accountId).max(maxRoutes),
}).strict();
export type WorkerSummary = z.infer<typeof workerSummary>;

export const rosterAccount = hostedAccount.extend({
  exhausted_until: z.number().int().nonnegative().optional(),
  needs_signin: z.boolean().optional(),
}).strict();
export type RosterAccount = z.infer<typeof rosterAccount>;

/**
 * The agent roster's account view: each account with its provider, label,
 * readiness and any usage-limit reset or needs-signin mark, and each worker's
 * assigned accounts. Readable from the hosted daemon; it holds no secret and
 * no agent instructions.
 */
export const rosterAccounts = z.object({
  enabled: z.boolean(), revision,
  accounts: z.array(rosterAccount).max(32),
  pool: accountPool.optional(),
  model_policy: modelPolicy.optional(),
  workers: z.array(workerSummary).max(64), workers_truncated: z.boolean(),
  marks_unavailable: z.boolean(),
}).strict();
export type RosterAccounts = z.infer<typeof rosterAccounts>;

const target = z.object({ targetRevision: z.string() });
export const hostedList = defineRpc({ name: "setup.work-accounts.list", input: target, output: hostedAccounts });
export const hostedRoster = defineRpc({ name: "setup.work-accounts.roster", input: target, output: rosterAccounts });
export const hostedConnect = defineRpc({ name: "setup.work-accounts.connect",
  input: target.extend({ revision, provider: hostedProvider, alias: accountAlias.optional(), max_data_tier: dataTier.optional() }), output: hostedAccounts });
export const hostedRename = defineRpc({ name: "setup.work-accounts.rename",
  input: target.extend({ revision: revision.min(1), account: accountId, alias: accountAlias }), output: hostedAccounts });
export const hostedSetAccountTier = defineRpc({ name: "setup.work-accounts.set-account-tier",
  input: target.extend({ revision: revision.min(1), account: accountId, max_data_tier: dataTier.nullable() }), output: hostedAccounts });
export const hostedDiscard = defineRpc({ name: "setup.work-accounts.discard",
  input: target.extend({ revision: revision.min(1), account: accountId }), output: hostedAccounts });
export const hostedPool = defineRpc({ name: "setup.work-accounts.pool",
  input: target.extend({ revision: revision.min(1), tiers: accountPool.shape.tiers }), output: hostedAccounts });
export const hostedSetModelPolicy = defineRpc({ name: "setup.work-accounts.set-model-policy",
  input: target.extend({ revision, policy: modelPolicy.nullable() }), output: hostedAccounts });
/** The models the hosted daemon's providers offer, for the model defaults editor. */
export const hostedProviderModels = defineRpc({ name: "setup.work-accounts.provider-models", input: target, output: providerModels });
export const hostedSetLevel = defineRpc({ name: "setup.work-accounts.set-level",
  input: target.extend({ agent: publicKey, revision: revision.min(1), level: levelName.nullable() }), output: workerAccounts });
export const hostedSetDataTier = defineRpc({ name: "setup.work-accounts.set-data-tier",
  input: target.extend({ agent: publicKey, revision: revision.min(1), data_tier: dataTier.nullable() }), output: workerAccounts });
/** Authorize the saved workspace token for worker launches with the owner key (legacy compat). */
export const enableCodex = defineRpc({ name: "setup.work-accounts.enable-codex",
  input: target.extend({ revision: revision.min(1), account: accountId }).strict(), output: hostedAccounts });
export const hostedRevoke = defineRpc({ name: "setup.work-accounts.revoke",
  input: target.extend({ revision: revision.min(1), account: accountId }), output: hostedAccounts });

/**
 * Legacy manual subscription-token helpers, kept for backwards-compatible RPC
 * handlers while the Setup UI uses inline 1-click sign-in.
 */
export const tokenPrefixes = { claude: "sk-ant-oat01-", codex: "at-" } as const;
export type TokenProvider = keyof typeof tokenPrefixes;
export const takesToken = (provider: string): provider is TokenProvider => provider in tokenPrefixes;
export const maxTokenLength = 8192;
const tokenShapes: Record<TokenProvider, RegExp> = { claude: /^sk-ant-oat01-[A-Za-z0-9_-]+$/, codex: /^at-[A-Za-z0-9._-]+$/ };
const tokenText = z.string().trim().max(maxTokenLength, "This token is too long. Paste only the token.")
  .refine(token => !/\s/.test(token), "Paste the token without spaces or line breaks.");
export const subscriptionToken = tokenText.refine(token => Object.values(tokenShapes).some(shape => shape.test(token)),
  "Paste a Claude or ChatGPT subscription token.");
export const tokenFor = (provider: TokenProvider) => tokenText.refine(token => tokenShapes[provider].test(token),
  provider === "claude" ? "Paste the token that claude setup-token prints. It starts with sk-ant-oat01-."
    : "Paste a ChatGPT workspace access token. It starts with at-.");
export const tokenRefusals = {
  delivery: "Saved, but your hosted Paseo daemon was not updated.",
  unsupported: "This Sandbox manager cannot use accounts in Paseo yet, or it did not accept this token.",
} as const;
export const hostedSetToken = defineRpc({ name: "setup.work-accounts.set-token",
  input: target.extend({ revision: revision.min(1), account: accountId, token: subscriptionToken.nullable() }), output: hostedAccounts });
export const workerShow = defineRpc({ name: "setup.work-accounts.show", input: target.extend({ agent: publicKey }), output: workerAccounts });
export const workerAssign = defineRpc({ name: "setup.work-accounts.assign",
  input: target.extend({ agent: publicKey, revision: revision.min(1), routes: listEntries }), output: workerAccounts });

/** Legacy terminal Claude sign-in RPCs (kept for backwards compatibility). */
export const claudeSignin = z.object({ account: accountId,
  state: z.enum(["starting", "waiting", "ready", "needs_signin", "cancelled"]),
  token: z.string().regex(/^[0-9a-f]{64}$/).optional(), address: z.union([z.ipv4(), z.ipv6()]).optional(),
  port: z.number().int().min(1).max(65535).optional(),
  subscription_type: z.string().regex(/^[A-Za-z0-9_-]{1,32}$/).optional() }).strict();
export type ClaudeSignin = z.infer<typeof claudeSignin>;
export const hostedSignin = defineRpc({ name: "setup.work-accounts.signin", input: target.extend({ account: accountId }), output: claudeSignin });
export const hostedSigninStatus = defineRpc({ name: "setup.work-accounts.signin-status", input: target.extend({ account: accountId }), output: claudeSignin });
export const hostedSigninCancel = defineRpc({ name: "setup.work-accounts.signin-cancel", input: target.extend({ account: accountId }), output: claudeSignin });

/** Automatic routing (`docs/work-account-routing.md` §Automatic routing). */
export const routingSetting = z.enum(["default", "auto", "off", "custom"]);
export type RoutingSetting = z.infer<typeof routingSetting>;
export const ownerDefault = z.enum(["auto", "off"]);
export type OwnerDefault = z.infer<typeof ownerDefault>;
export const routingRow = z.object({
  agent: publicKey, name: z.string().min(1).max(200), revision: revision.min(1),
  setting: routingSetting, uses: z.enum(["auto", "developer", "custom", "unknown"]), provider: hostedProvider.optional(),
  accounts: z.array(accountId).max(32), reason: z.string().regex(/^[a-z_]{1,40}$/).optional(), review: z.boolean(),
  level: levelName.optional(),
  data_tier: dataTier.optional(),
}).strict();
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

/** Hosted daemon-only credentials status and write-only updates (never touches worker profile). */
export const daemonCredentialPresence = z.object({
  credential_presence: z.object({
    github_read_token: z.boolean(),
    github_owners: z.array(githubOwner).optional(),
    via_profile: z.boolean(),
    op_token: z.boolean(),
  }).strict(),
}).strict();
export type DaemonCredentialPresence = z.infer<typeof daemonCredentialPresence>;

export const delegationSummary = z.object({
  active: z.boolean(),
  permissions: z.array(gatewayPermission),
  expires_at: z.number().int().nonnegative().nullable(),
}).strict();
export type DelegationSummary = z.infer<typeof delegationSummary>;

export const hostedCredentialsState = z.object({
  profile: accountProfile.nullable(),
  delegation: delegationSummary.nullable(),
}).strict();
export type HostedCredentialsState = z.infer<typeof hostedCredentialsState>;

const gitReadToken = z.string().trim().regex(/^github_pat_[A-Za-z0-9_]{1,4085}$/, "Enter a fine-grained GitHub token starting with github_pat_.");
export const hostedCredentialsStatus = defineRpc({
  name: "setup.credentials.status",
  input: target,
  output: hostedCredentialsState,
});
export const hostedSetCredentials = defineRpc({
  name: "setup.credentials.set",
  input: target.extend({
    github_owner: githubOwner.optional(),
    github_read_token: gitReadToken.nullable().optional(),
    via_profile: z.string().max(65_536).nullable().optional(),
    op_token: z.string().trim().max(8192).nullable().optional(),
  }).strict().refine(
    data => data.github_read_token !== undefined || data.via_profile !== undefined || data.op_token !== undefined,
    "Provide a credential to update or clear.",
  ).refine(
    data => (data.via_profile === undefined) === (data.op_token === undefined)
      && (data.via_profile === null) === (data.op_token === null),
    "Provide both Paseo via configuration and vault token together, or clear both together.",
  ),
  output: daemonCredentialPresence,
});
