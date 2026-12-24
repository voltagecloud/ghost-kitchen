import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
import { identityCliCodes, identityCodes, identityErrnos, identityStages } from "./identity";

/**
 * Owner actions a gateway grant can delegate to the hosted daemon, with the
 * labels Ghost Kitchen Setup shows. The relay checks each one at commit.
 */
export const gatewayPermissions = [
  ["channel-create", "Create channels and workspaces"],
  ["channel-members", "Manage channel members"],
  ["channel-admins", "Manage channel admins"],
] as const;
export type GatewayPermission = (typeof gatewayPermissions)[number][0];
export const gatewayPermission = z.enum(["channel-create", "channel-members", "channel-admins"]);
/** The label of each permission, in the order above. */
export const gatewayPermissionLabel = (permission: GatewayPermission) =>
  gatewayPermissions.find(([value]) => value === permission)?.[1] ?? permission;

export const profileFields = [
  ["github_token", "Agent GitHub token", true],
  ["git_name", "Git name", false],
  ["git_email", "Git email", false],
  ["via_profile", "Sandbox via TOML configuration", false],
  ["op_token", "Agent 1Password service account token", true],
  ["claude_oauth_token", "Claude subscription token", true],
  ["anthropic_api_key", "Anthropic API key", true],
  ["codex_access_token", "Codex workspace access token", true],
  ["openai_api_key", "OpenAI Platform API key", true],
  ["openrouter_api_key", "OpenRouter API key", true],
  ["paseo_github_read_token", "Paseo GitHub read token", true],
  ["paseo_via_profile", "Paseo read-only via TOML configuration", false],
  ["paseo_op_token", "Paseo read-only vault token", true],
] as const;

/** One per-owner agent token change; `CLEAR` as the token removes it. */
export const ownerTokenFields = ["github_owner", "github_owner_token"] as const;

export const githubOwner = z.string().regex(/^[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,37}[a-zA-Z0-9])?$/);

const credentials = z.partialRecord(
  z.enum([...profileFields.map(([key]) => key), ...ownerTokenFields]),
  z.string().trim().max(16_384),
).refine(values => Object.entries(values).every(([key, value]) => key === "via_profile" || key === "paseo_via_profile" || value.length <= 2048), "Credential fields must be 2048 characters or smaller.");

export const publicKey = z.string().regex(/^[0-9a-f]{64}$/);
export const channelId = z.uuid();
// Existing projects use the NIP-MP identifier contract. Paseo may map
// identifiers outside its directory grammar to a hashed directory name.
const workspaceSlug = z
  .string()
  .min(1)
  .max(1024)
  .refine((slug) => !slug.includes("\0"));
export const handle = z
  .string()
  .trim()
  .toLowerCase()
  .regex(/^[a-z0-9](?:[a-z0-9-]{0,37}[a-z0-9])?$/);

export const channel = z.object({
  channel_id: channelId,
  name: z.string(),
  private: z.boolean().nullable().default(null),
  /** Private, with only you, your agents and your gateways in it; null when unknown. */
  solo: z.boolean().nullable().default(null),
  /** Other people in it, as People in channels lists them; null when unknown. */
  people: z.number().int().nonnegative().nullable().default(null),
});
export const workspace = z.object({
  slug: workspaceSlug,
  channel: channelId,
  directory: z.string().min(1).max(64),
});
const agent = z.object({ pubkey: publicKey, name: z.string() });
const readyWorkspace = workspace.extend({
  agent: agent.optional(),
  shared: z.boolean(),
});

/** Channel membership and sharing failures from single and team registration. */
export const channelJoinReport = z.object({
  pending_channel_count: z.number().int().nonnegative().default(0),
  pending_channels: z.array(z.object({ channel_id: channelId, name: z.string() })).max(8).default([]),
});
export function pendingJoins(report: z.infer<typeof channelJoinReport>): string {
  if (!report.pending_channel_count) return "";
  const channels = report.pending_channels.map(channel => channel.name ? `#${channel.name.slice(0, 64)}` : channel.channel_id);
  return ` Membership or sharing is pending in ${report.pending_channel_count} channel(s)${channels.length ? ` (${channels.join(", ")})` : ""}. Check the workers' posting access in Agents in channels, then retry here.`;
}

const request = z.discriminatedUnion("operation", [
  z.object({ operation: z.literal("login") }),
  z.object({
    operation: z.literal("setup"),
    credentials,
    update: z.boolean(),
    replaceSigningKey: z.boolean(),
    removeModels: z.array(z.enum(["claude_oauth_token", "anthropic_api_key", "codex_access_token", "openai_api_key", "openrouter_api_key"])).default([]),
    removeDaemonVia: z.boolean().default(false),
    removeDaemonGithub: z.boolean().default(false),
    disconnectChatgpt: z.boolean().default(false),
    useChatgptLogin: z.boolean().default(false),
    confirmLoginDestination: z.boolean().default(false),
    loginId: z.uuid().optional(),
    /**
     * Hosted channel permissions for the new grant; null keeps the current
     * grant's, so a plain renewal never drops the owner's earlier choice.
     */
    gatewayPermissions: z.array(gatewayPermission).max(3).nullable().default(null),
  }),
  z.object({
    operation: z.literal("starter"),
    firstChannelOnly: z.boolean().optional(),
    handle,
    runtime: z.enum(["codex", "claude"]),
    /** Share the team in its channel while only you and your agents are in it. */
    share: z.boolean().default(false),
  }),
  z.object({
    operation: z.literal("import"),
    firstChannelOnly: z.boolean().optional(),
    namePrefix: handle.optional(),
    snapshot: z
      .string()
      .min(1)
      .max(4 * 1024 * 1024),
    share: z.boolean().default(false),
  }),
  z.object({
    operation: z.literal("workspace"),
    channel: channelId,
    // Reuse `slug`, or create a workspace from `name` with optional sources.
    slug: workspaceSlug.optional(),
    name: z.string().min(1).max(1024).refine((name) => !name.includes("\0")).optional(),
    sources: z.array(z.string().max(256)).max(16).default([]),
    agent: publicKey.optional(),
    shareAgent: z.boolean().default(false),
  }),
  z.object({
    operation: z.literal("share"),
    channel: channelId,
    slug: workspaceSlug,
    agent: publicKey,
  }),
]);

export const start = defineRpc({
  name: "setup.start",
  input: request.and(z.object({ targetRevision: z.string() })),
  output: z.object({ accepted: z.literal(true), setupId: z.uuid().optional() }),
});

/** An identity failure: allowlisted codes only (see shared/identity.ts). */
export const identityFailure = z.object({
  code: z.enum(identityCodes),
  stage: z.enum(identityStages).optional(),
  errno: z.enum(identityErrnos).optional(),
  cli: z.enum(identityCliCodes).optional(),
});

/**
 * Creates or imports the owner identity. An identity failure is a result with
 * allowlisted codes, so the client can tell it apart from a failed request.
 */
export const createBuzzIdentity = defineRpc({
  name: "setup.identity",
  input: z.object({ privateKey: z.string().trim().min(1).max(128).optional() }),
  output: z.discriminatedUnion("saved", [
    z.object({ saved: z.literal(true), pubkey: publicKey }),
    z.object({ saved: z.literal(false), failure: identityFailure }),
  ]),
});

export const checkAccess = defineRpc({
  name: "setup.access",
  input: z.object({}),
  output: z.object({ admission: z.enum(["admitted", "pending", "checking", "unavailable"]) }),
});

export const accountProfile = z.object({
  codex_login_pending: z.boolean().optional(),
  stored: z.boolean(),
  /** The gateway the manager enrolled for this owner; null when none or an older CLI. */
  gateway_pubkey: publicKey.nullable().default(null),
  paseo_github_read_token: z.boolean().nullable().default(null),
  paseo_via_profile: z.boolean().nullable().default(null),
  paseo_op_token: z.boolean().nullable().default(null),
  github_login: z.string().nullable(),
  /** Owners with their own agent token; null when unknown or an older manager. */
  github_token_owners: z.array(githubOwner).nullable().default(null),
  git_name: z.string().nullable(),
  git_email: z.string().nullable(),
  github_token: z.boolean().nullable(),
  git_signing_key: z.boolean().nullable(),
  via_profile: z.boolean().nullable(),
  op_token: z.boolean().nullable(),
  codex_login: z.boolean().nullable(),
  models: z.array(z.string()).nullable(),
});

/**
 * Stored status of a profile credential that has its own label on the form.
 * `null` means the manager read failed. The manager always reports the signing
 * key for a stored profile, so a missing value means an older manager. It
 * reports `codex_login` only when a login is connected, so a missing value on a
 * stored profile means no login.
 */
export function storedCredentialStatus(
  profile: z.infer<typeof accountProfile> | null,
  key: "git_signing_key" | "codex_login",
): "configured" | "absent" | "unavailable" {
  if (profile === null) return "unavailable";
  if (!profile.stored) return "absent";
  if (profile[key] === true) return "configured";
  return profile[key] === false || key === "codex_login" ? "absent" : "unavailable";
}

/**
 * The one setup job that every section watches. `serial` changes with every
 * job state the server reports, so two jobs that end with the same words
 * still differ.
 */
export const setupJob = z.object({
  phase: z.enum(["running", "done", "error"]),
  message: z.string(),
  serial: z.number().int().positive(),
});
export type SetupJob = z.infer<typeof setupJob>;

/**
 * What a section compares between status polls to see a job end. Running
 * states share one key, so progress is not an end. Each end has its own
 * serial, so a fast job that starts and ends between two polls with the same
 * words as the job before it is still seen, whatever its message says.
 */
export const jobKeyOf = (job: SetupJob | null): string | null =>
  job ? (job.phase === "running" ? "running" : `${job.phase} ${job.serial}`) : null;

export const copyProfiles = defineRpc({
  name: "setup.profiles.copy",
  input: z.object({}),
  output: z.union([
    z.object({ snapshot: z.string().max(4 * 1024 * 1024), count: z.number().int().positive().max(32) }),
    z.object({ message: z.string().max(256) }),
  ]),
});

export const status = defineRpc({
  name: "setup.status",
  input: z.object({}),
  output: z.object({
    configured: z.boolean(),
    hosted: z.boolean().optional(),
    loginAvailable: z.boolean(),
    loginReady: z.boolean(),
    loginId: z.uuid().nullable(),
    loginRunning: z.boolean(),
    connection: z.object({ relay: z.string(), manager: z.string() }).nullable(),
    targetRevision: z.string(),
    identity: z
      .discriminatedUnion("source", [
        z.object({ source: z.literal("environment"), pubkey: publicKey }),
        z.object({ source: z.literal("saved"), pubkey: publicKey }),
        z.object({ source: z.literal("unavailable"), failure: identityFailure.optional() }),
      ])
      .nullable(),
    admission: z.enum(["unchecked", "admitted", "pending", "unavailable"]),
    channels: z.array(channel),
    workspaces: z.array(workspace),
    agents: z.array(agent),
    gateway: z
      .object({
        pubkey: publicKey,
        admitted: z.boolean(),
        /** What the live grant delegates; null when unknown or no grant is live. */
        permissions: z.array(gatewayPermission).nullable().default(null),
      })
      .nullable(),
    /**
     * The hosted daemon's enrollment as last read: "absent" when the manager
     * reports none, "pending" when its gateway lacks relay admission or an
     * active delegation, "unavailable" when the manager read failed.
     */
    pendingPermissions: z.array(gatewayPermission).nullable().optional(),
    gatewayState: z.enum(["unchecked", "absent", "pending", "ready", "unavailable"]),
    readyWorkspace: readyWorkspace.nullable(),
    signingKey: z.string().optional(),
    catalogError: z.string().optional(),
    profile: accountProfile.nullable(),
    /**
     * The latest setup request. `done` once the manager applied its
     * credentials, even if `job` then reports an admission error; `error`
     * when setup failed before applying them.
     */
    credentialSetup: z.object({
      id: z.uuid(),
      phase: setupJob.shape.phase,
    }).nullable().default(null),
    cleanupWarning: z.boolean().default(false),
    job: setupJob.nullable(),
  }),
});

/** A QR code as rows of "1" (dark) and "0" (light) modules, without a quiet zone. */
export const qrRows = z.array(z.string().regex(/^[01]{21,177}$/)).min(21).max(177)
  .refine((rows) => (rows.length - 21) % 4 === 0 && rows.every((row) => row.length === rows.length), "A QR code is a square of a valid version's size.");

export const pairing = defineRpc({
  name: "setup.pairing",
  input: z.object({ targetRevision: z.string() }),
  output: z.object({ link: z.string(), qr: qrRows }),
});

export const cancelLogin = defineRpc({
  name: "setup.cancel",
  input: z.object({ targetRevision: z.string(), loginId: z.uuid().optional() }),
  output: z.object({ cancelled: z.literal(true) }),
});
