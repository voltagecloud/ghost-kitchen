import { registerInvitedTeams } from "./invited-team";
import { registerBundleUpdates } from "./updates";
import { registeredAgents, registeredList, registeredRead, registeredApply, registeredSummary } from "../shared/registered-settings";
import { browserProviders, connectReply, providerConnect, providerConnectCancel, providerConnectCode, providerConnectStatus, providerRenew } from "../shared/provider-connect";
import { claudeSignin, daemonCredentialPresence, delegationSummary, enableCodex, hostedAccounts, hostedConnect, hostedCredentialsStatus, hostedDiscard, hostedList, hostedPool, hostedRoster, rosterAccounts, hostedRename, hostedRevoke, hostedRouting, hostedSetCredentials, hostedSetDefault, hostedSetLevel, hostedSetMode, hostedSetModelPolicy, hostedProviderModels, hostedSetToken, isAccountRoute, tokenRefusals, hostedSignin, hostedSigninCancel, hostedSigninStatus, routingPreview, routingRow, ownerDefault, workerAccounts, workerAssign, workerShow } from "../shared/hosted-accounts";
import { agentSettingsRead, agentSettingsSave, agentSettingsApply, agentSettingsSummary } from "../shared/agent-settings";
import release from "../shared/release.json";
import chatgptTarget from "../shared/chatgpt-target.json";
import { createHash, randomUUID } from "node:crypto";
import type { PluginServerContext } from "@getpaseo/plugin/server";
import { z } from "zod";
import {
  accountProfile,
  cancelLogin,
  channel,
  channelId,
  checkAccess,
  copyProfiles,
  createBuzzIdentity,
  pairing,
  profileFields,
  publicKey,
  qrRows,
  start,
  status,
  channelJoinReport,
  pendingJoins,
  workspace,
  gatewayPermission,
  type GatewayPermission,
} from "../shared/contracts";
import { hostSettings, type HostTarget } from "../shared/settings";
import starter from "../shared/starter.team.json";
import { exportProfiles } from "./profile-export";
import { cleanupWarningPending, configured, derivePublicKey, hostedManager, hostedOwner, runBuzz, runHostedBuzz } from "./buzz";
import { registerChannelAgents } from "./channel-agents";
import { registerChannelMembers } from "./channel-members";
import { registerChannelSettings } from "./channel-settings";
import { createWorkspace, registerWorkspaces } from "./workspaces";
import { registerNewWorkspace } from "./new-workspace";
import { createSharedReconciler, paseoExec } from "./shared-workspaces";
import { createProviderModels } from "./provider-models";
import { registerAgents } from "./agents";
import { classifyIdentityError, createIdentity, parsePrivateKey, readSavedKey } from "./identity";
import { identityFailureCode, type IdentityFailure } from "../shared/identity";
import { startRenewal } from "./renewal";

const setupReport = z.object({
  gateway_pending: z.boolean().optional(),
  gateway_changed: z.boolean().optional(),
  codex_login_reauth: z.boolean().optional(),
  codex_login_pending: z.boolean().optional(),
  gateway_pubkey: publicKey,
  signing_key_to_add: z.string().max(1024).nullable().optional(),
  channels: z.object({ admitted: z.boolean() }),
});
const agent = z.object({ pubkey: publicKey, name: z.string() });
const importReport = channelJoinReport.extend({
  channel_id: channelId,
  agents: z.array(agent.extend({ deployed: z.boolean(), harness: z.string() })),
  failed: z.array(z.unknown()),
  warnings: z.array(z.unknown()),
});
const catalog = z.object({
  channels: z.array(channel),
  agents: z.array(agent),
  catalog_error: z.string().nullable().optional(),
  gateway_admitted: z.boolean().nullable().optional(),
  gateway_permissions: z.array(gatewayPermission).nullable().optional(),
});
const accepted = z.object({ accepted: z.literal(true) });

type Job = Readonly<{ phase: "running" | "done" | "error"; message: string }>;

function membershipRequired(stderr: string) {
  return stderr.includes("relay_membership_required");
}

/**
 * `buzz paseo setup` options for the chosen hosted channel permissions:
 * none for null (keep the current grant's), `none` for an empty choice.
 */
export function gatewayPermissionArgs(permissions: readonly GatewayPermission[] | null): string[] {
  if (permissions === null) return [];
  if (permissions.length === 0) return ["--gateway-permission=none"];
  return [...new Set(permissions)].map((permission) => `--gateway-permission=${permission}`);
}

function safeFailure(stderr: string): string {
  if (stderr.includes("agent_channel_limit")) return "A worker can receive mentions in up to 64 channels. Turn off Add to all my channels and retry the import.";
  if (stderr.includes("ChatGPT login owner or approved staging destination changed")) return "ChatGPT login owner or staging destination changed. Sign in again.";
  if (stderr.includes("Gateway changed. Review its permissions"))
    return "Gateway changed. Refresh access and review its permissions before retrying setup.";
  if (stderr.includes("profile write could not be confirmed"))
    return "Check the stored profile before retrying. If you generated a signing key, replace it on retry and add the new public key to GitHub.";
  if (membershipRequired(stderr))
    return "Ask the Ghost Kitchen operator to admit your owner public key, then check access again.";
  if (
    stderr.includes(
      "the request's owner is not a developer this manager serves",
    )
  )
    return "Ask the Ghost Kitchen operator to register your owner public key with the Sandbox manager.";
  if (stderr.includes("team journal belongs to another or unrecorded manager"))
    return "Existing team records need operator reconciliation before import. See the legacy journal recovery steps in the plugin README.";
  if (stderr.includes("the gateway has no active delegation"))
    return "Run setup again to renew your gateway access.";
  if (stderr.includes("gateway membership incomplete"))
    return "Ask a channel admin to add your gateway public key as a posting member, then retry.";
  if (stderr.includes("agent membership incomplete"))
    return "Ask a channel admin to add your selected agent public key as a posting member, then retry.";
  // The CLI names the two credential fields of one model provider.
  const [, ...exclusive] = /enter only one of (\w+) and (\w+)/.exec(stderr) ?? [];
  const labels = exclusive.map(key => profileFields.find(([field]) => field === key)?.[1]);
  if (labels.length === 2 && labels.every(Boolean)) return `Enter only one of ${labels[0]} and ${labels[1]}.`;
  for (const message of [
    "a GitHub token is required",
    "a Git name and email are required",
    "provide both Paseo via profile and vault token",
    "enter CLEAR in both Paseo via fields",
    "via configuration must be valid TOML with providers and services",
    "a 1Password service account token is required",
    "GitHub did not accept the token",
    "could not reach GitHub to check the token",
    "the Paseo GitHub read token must be a fine-grained token",
    "this Sandbox manager does not report your developer ID",
    "Paseo is not enabled on this Sandbox manager",
    "the Sandbox manager returned no Paseo pairing",
    "not a Ghost Kitchen team snapshot",
    "another import of this team is running; wait and retry",
    "the owner must be a posting member of the workspace channel",
    "only the verified human owner may prepare this agent",
  ]) {
    if (stderr.includes(message)) return message;
  }
  return "Ghost Kitchen did not complete the request. Check your access and manager connection, then retry.";
}

export default function contribute(server: PluginServerContext) {
  const lifetime = new AbortController();
  registerBundleUpdates(server, lifetime.signal);
  const settings = server.registerSettings(hostSettings);
  let target: HostTarget | undefined;
  let loginCancellation: AbortController | undefined;
  let runningLoginId: string | undefined;
  let loginExpiry: ReturnType<typeof setTimeout> | undefined;
  const clearLogin = () => { clearTimeout(loginExpiry); loginExpiry = undefined; pendingLogin = undefined; };
  let pendingLogin: { id: string; revision: string; owner: string; relay: string; cache: string; expires: number } | undefined;
  const normalizedRelay = (value: string | undefined) => value?.replace(/^wss:\/\//, "https://").replace(/\/+$/, "");
  const loginTargetAllowed = () => normalizedRelay(target?.relay ?? process.env.BUZZ_RELAY_URL) === normalizedRelay(chatgptTarget.relay) && (target?.manager ?? process.env.BUZZ_MANAGER_PUBKEY) === chatgptTarget.manager;
  let targetRevision = randomUUID();
  let job: Job | null = null;
  // Keep the last setup result even if another kind of job takes over the status feed.
  // `done` means the manager applied the entered credentials, whatever the job reports after.
  let credentialSetup: { id: string; phase: Job["phase"] } | null = null;
  // Every write of `job` stores a new object (`Job` is read-only), so a new
  // object is a new job state. Status numbers each state it reports (clients see `serial`), so a
  // job's end differs from the one before it even with the same words.
  let reportedJob: Job | null = null;
  let jobSerial = 0;
  const reportJob = () => {
    if (job !== reportedJob) { reportedJob = job; jobSerial += 1; }
    return job && { ...job, serial: jobSerial };
  };
  let busy = false;
  let admission: "unchecked" | "admitted" | "pending" | "unavailable" =
    "unchecked";
  let channels: z.infer<typeof channel>[] = [];
  let workspaces: z.infer<typeof workspace>[] = [];
  let agents: z.infer<typeof agent>[] = [];
  let gateway: { pubkey: string; admitted: boolean; permissions: GatewayPermission[] | null } | null = null;
  let pendingSetup: { pubkey: string; gateway: boolean; permissions: GatewayPermission[] | null } | null = null;
  let gatewayState: "unchecked" | "absent" | "pending" | "ready" | "unavailable" = "unchecked";
  let readyWorkspace:
    | (z.infer<typeof workspace> & {
        agent?: z.infer<typeof agent>;
        shared: boolean;
      })
    | null = null;
  let signingKey: string | undefined;
  let catalogError: string | undefined;
  let profile: z.infer<typeof accountProfile> | null = null;
  // The public key derivation for one owner key (see `derive` below).
  let derivation: { fingerprint: string; pubkey: Promise<string> } | undefined;

  let owner: string | null = null;
  const resetConnection = () => {
    clearLogin();
    targetRevision = randomUUID();
    admission = "unchecked";
    pendingSetup = null;
    channels = []; workspaces = []; agents = []; gateway = null; gatewayState = "unchecked";
    readyWorkspace = null; signingKey = undefined; catalogError = undefined; profile = null; job = null;
    credentialSetup = null;
  };

  const changingGateway = (pubkey: string | null) => {
    // A missing profile can be temporary. Only a confirmed replacement
    // invalidates the pending grant and its requested permission reduction.
    const replaced = !!(pubkey && pendingSetup && pendingSetup.pubkey !== pubkey);
    if (replaced) pendingSetup = null;
    if (!replaced && (!gateway || gateway.pubkey === pubkey)) return;
    // Reject queued requests carrying the previous gateway's revision.
    clearLogin();
    targetRevision = randomUUID();
    readyWorkspace = null;
  };

  const operationRunning = () => busy || job?.phase === "running";
  const renewal = startRenewal(settings, operationRunning);
  // Apply settings only between operations. A job retains one immutable target.
  const syncTarget = async () => {
    if (operationRunning()) return;
    const stored = await settings.read();
    if (operationRunning()) return;
    const next = stored.status === "ready" && stored.values.enabled
      ? stored.values : undefined;
    if (JSON.stringify(next) !== JSON.stringify(target)) {
      resetConnection();
      target = next;
      owner = null;
      // A corrected bundle folder retries a failed derivation at once.
      derivation = undefined;
    }
    if (!configured(target)) return;
    // The owner can replace the saved identity without editing host settings.
    // Do not accept a request for the previous owner's cached connection.
    const revision = targetRevision;
    const key = await ownerIdentity().catch(() => null);
    if (operationRunning() || revision !== targetRevision) return;
    const resolved = key?.pubkey ?? null;
    if (owner !== resolved) {
      resetConnection();
      owner = resolved;
    }
  };

  const run = (args: string[], input = "", timeout = 30_000, progress?: (message: string) => void, signal?: AbortSignal) =>
    runBuzz(args, input, timeout, signal ? AbortSignal.any([lifetime.signal, signal]) : lifetime.signal, target, progress);

  const readJson = async <Schema extends z.ZodType>(
    args: string[],
    schema: Schema,
    signal?: AbortSignal,
  ): Promise<z.output<Schema>> => {
    const { code, stdout, stderr } = await run(args, "", 30_000, undefined, signal);
    if (code !== 0) throw new Error(safeFailure(stderr));
    return schema.parse(JSON.parse(stdout));
  };

  // A transient failure doesn't change the connection or discard edits, but
  // the previous admission and workspace preparation no longer prove readiness.
  const invalidateGateway = () => {
    if (gateway) gateway = { ...gateway, admitted: false, permissions: null };
    gatewayState = "unavailable";
    readyWorkspace = null;
  };
  const refresh = async (includeWorkspaces: boolean, signal?: AbortSignal) => {
    signal?.throwIfAborted();
    profile = null;
    let next: z.infer<typeof catalog>;
    try {
      const { code, stdout, stderr } = await run(["paseo", "onboarding", ...(gateway ? ["--gateway=" + gateway.pubkey] : [])], "", 30_000, undefined, signal);
      if (code !== 0 && membershipRequired(stderr)) {
        invalidateGateway();
        admission = "pending";
        channels = [];
        workspaces = [];
        agents = [];
        // The owner is not admitted; the gateway was not checked.
        gatewayState = "unchecked";
        return admission;
      }
      if (code !== 0) throw new Error(safeFailure(stderr));
      next = catalog.parse(JSON.parse(stdout));
    } catch (error) {
      invalidateGateway();
      throw error;
    }
    // A failed manager read is unknown, never an absent credential.
    try {
      profile = await readJson(["paseo", "profile"], accountProfile, signal);
    } catch {
      invalidateGateway();
      signal?.throwIfAborted();
      // Relay access and enrollment recovery remain available.
    }
    catalogError = next.catalog_error ?? undefined;
    const enrolled = profile?.gateway_pubkey ?? null;
    let checkFailed = !profile;
    if (profile && !enrolled) {
      changingGateway(null);
      gateway = null;
    } else if (enrolled && enrolled !== gateway?.pubkey) {
      // Recover the manager's enrolled gateway: after a reload, or an
      // enrollment from the CLI, no setup run left it in memory. These
      // owner-authenticated reads write nothing.
      try {
        const check = await readJson(["paseo", "onboarding", "--gateway=" + enrolled], catalog, signal);
        changingGateway(enrolled);
        gateway = { pubkey: enrolled, admitted: check.gateway_admitted === true, permissions: check.gateway_permissions ?? null };
      } catch {
        signal?.throwIfAborted();
        checkFailed = true;
        changingGateway(enrolled);
        gateway = { pubkey: enrolled, admitted: false, permissions: null };
      }
    } else if (enrolled && gateway) {
      gateway.admitted = next.gateway_admitted === true;
      gateway.permissions = next.gateway_permissions ?? null;
    }
    if (enrolled && profile?.codex_login_pending === false && !pendingSetup?.gateway) pendingSetup = null;
    if (gateway && (pendingSetup || profile?.codex_login_pending)) {
      gateway.admitted = false;
      gateway.permissions = null;
    }
    gatewayState = checkFailed ? "unavailable"
      : gateway ? (gateway.admitted ? "ready" : "pending") : "absent";
    if (!gateway?.admitted) readyWorkspace = null;
    if (includeWorkspaces) {
      workspaces = await readJson(
        ["paseo", "workspace", "list"],
        z.array(workspace),
        signal,
      );
    }
    channels = next.channels;
    agents = next.agents;
    admission = "admitted";
    return admission;
  };

  // The bundled CLI derives public keys (server/identity.ts). One derivation
  // per key serves every status poll; a failure is retried after 15 s, or at
  // once for a different key.
  // The entry holds a one-way fingerprint, never the key itself. It is
  // dropped on a target change (syncTarget) and when the plugin stops.
  lifetime.signal.addEventListener("abort", () => { derivation = undefined; }, { once: true });
  const derive = (privateKey: string) => {
    const fingerprint = createHash("sha256").update(`buzz-setup-derivation\n${privateKey}`).digest("hex");
    if (derivation?.fingerprint !== fingerprint) {
      const pubkey = derivePublicKey(privateKey, target, lifetime.signal);
      const current = { fingerprint, pubkey };
      derivation = current;
      pubkey.catch(() => {
        setTimeout(() => { if (derivation === current) derivation = undefined; }, 15_000).unref?.();
      });
    }
    return derivation.pubkey;
  };
  /** This host's owner key and its public key; null when none is saved. */
  const ownerIdentity = async () => {
    const environment = process.env.BUZZ_PRIVATE_KEY;
    const privateKey = environment ? parsePrivateKey(environment) : await readSavedKey();
    return privateKey === null ? null : { privateKey, pubkey: await derive(privateKey) };
  };

  // Only allowlisted codes reach the host log: never a key, path, raw error or input.
  const identityFailed = (failure: IdentityFailure) => {
    console.warn(`buzz-setup identity failure: ${identityFailureCode(failure)}`);
    return { saved: false as const, failure };
  };

  let loggedUnreadable: string | undefined;
  server.handle(copyProfiles, async () => {
    try { return await exportProfiles(); }
    catch { throw new Error("Could not export profiles from the hosted daemon."); }
  });
  server.handle(status, async () => {
    let identity;
    if (pendingLogin && pendingLogin.expires <= Date.now()) clearLogin();
    try {
      await syncTarget();
    } catch {
      throw new Error("Ghost Kitchen Setup cannot read this host's saved connection settings. Reload Ghost Kitchen Setup in Settings, Plugins. (code: host_settings)");
    }
    const enabled = configured(target);
    if (enabled) {
      const environment = process.env.BUZZ_PRIVATE_KEY;
      try {
        const key = await ownerIdentity();
        identity = key
          ? {
              source: environment
                ? ("environment" as const)
                : ("saved" as const),
              pubkey: key.pubkey,
            }
          : null;
        loggedUnreadable = undefined;
      } catch (error) {
        // An unreadable environment key is reported as such; a CLI that cannot
        // derive the public key is reported for either source.
        const classified = classifyIdentityError(error);
        const failure: IdentityFailure = environment && classified.code === "invalid_key" ? { code: "environment_identity" } : classified;
        // Status polls every 1.5 s; log a failure once until it changes.
        if (identityFailureCode(failure) !== loggedUnreadable) console.warn(`buzz-setup identity unreadable: ${identityFailureCode(failure)}`);
        loggedUnreadable = identityFailureCode(failure);
        identity = { source: "unavailable" as const, failure };
      }
    }
    // A status poll may overlap a job that still owns the previous target.
    if (identity && identity.source !== "unavailable" && identity.pubkey !== owner)
      throw new Error("Ghost Kitchen identity changed. Refresh Setup.");
    return {
      configured: enabled,
      hosted: !!process.env.BUZZ_PASEO_OWNER,
      loginAvailable: !!release.codexSha256 && loginTargetAllowed(),
      loginReady: !!pendingLogin,
      loginId: pendingLogin?.id ?? runningLoginId ?? null,
      loginRunning: !!loginCancellation,
      connection: enabled ? { relay: target?.relay ?? process.env.BUZZ_RELAY_URL ?? "", manager: target?.manager ?? process.env.BUZZ_MANAGER_PUBKEY ?? "" } : null,
      targetRevision,
      identity: identity ?? null,
      admission,
      channels,
      workspaces,
      agents,
      gateway,
      gatewayState,
      pendingPermissions: pendingSetup?.permissions ?? null,
      readyWorkspace,
      signingKey,
      catalogError,
      profile,
      credentialSetup,
      cleanupWarning: cleanupWarningPending(),
      job: reportJob(),
    };
  });

  // One identity request at a time per host: each may stage and run the CLI.
  let identityRunning = false;
  server.handle(createBuzzIdentity, async ({ privateKey }) => {
    if (identityRunning) return identityFailed({ code: "busy" });
    identityRunning = true;
    try {
      try {
        await syncTarget();
      } catch {
        return identityFailed({ code: "host_settings" });
      }
      if (process.env.BUZZ_PRIVATE_KEY) return identityFailed({ code: "environment_identity" });
      if (!configured(target)) return identityFailed({ code: "not_configured" });
      try {
        const { pubkey } = await createIdentity(derive, privateKey);
        return { saved: true as const, pubkey };
      } catch (error) {
        return identityFailed(classifyIdentityError(error));
      }
    } finally {
      identityRunning = false;
    }
  });

  server.handle(checkAccess, async () => {
    await syncTarget();
    if (operationRunning())
      throw new Error("A Ghost Kitchen request is already running. Wait for its result before refreshing. (code: access_busy)");
    busy = true;
    job = { phase: "running", message: "Refreshing Ghost Kitchen access and channels… Keep this host running." };
    const completion = (async () => {
      try {
        const admission = await refresh(true);
        job = { phase: "done", message: admission === "admitted" ? "Ghost Kitchen access and channels refreshed." : "Ask your operator to admit your owner public key, then check access again." };
        return { admission };
      } catch (error) {
        admission = "unavailable";
        const message = error instanceof Error && /\(code: cli_[a-z_]+\)$/.test(error.message)
          ? `Could not check access. ${error.message}`
          : "Could not check access. Check the relay URL and manager public key, then retry. No response or an invalid response was received. (code: access)";
        job = { phase: "error", message };
        return { admission: "unavailable" as const };
      } finally { busy = false; }
    })();
    // Multiple bounded CLI reads can outlast Paseo's 60 s RPC deadline.
    // Keep the host lock and publish completion through the existing status feed.
    let timer: ReturnType<typeof setTimeout> | undefined;
    const result = await Promise.race([
      completion,
      new Promise<{ admission: "checking" }>(resolve => { timer = setTimeout(() => resolve({ admission: "checking" }), 10_000); }),
    ]);
    clearTimeout(timer);
    return result;
  });

  server.handle(start, async (request) => {
    await syncTarget();
    if (request.targetRevision !== targetRevision) throw new Error("Ghost Kitchen connection changed. Review this host and re-enter credentials before continuing.");
    if (!configured(target))
      throw new Error("Configure Ghost Kitchen on this personal Paseo host first.");
    if (busy || job?.phase === "running")
      throw new Error("A Ghost Kitchen request is already running.");
    if (admission !== "admitted")
      throw new Error("Check your Ghost Kitchen access before continuing.");
    if (
      request.operation === "import" &&
      Buffer.byteLength(request.snapshot) > 4 * 1024 * 1024
    )
      throw new Error("The team snapshot must be 4 MiB or smaller.");
    if (request.operation === "login" && !loginTargetAllowed()) throw new Error("ChatGPT sign-in is available only for the approved Voltage staging manager and relay.");
    if (request.operation === "setup" && request.useChatgptLogin && (!request.confirmLoginDestination || !loginTargetAllowed())) throw new Error("Confirm the dedicated login enrollment to the approved staging manager and relay.");
    const setupCredentials = request.operation === "setup" ? {
      ...request.credentials,
      ...Object.fromEntries(request.removeModels.map(key => [key, "CLEAR"])),
      ...(request.removeDaemonGithub ? { paseo_github_read_token: "CLEAR" } : {}),
      ...(request.removeDaemonVia ? { paseo_via_profile: "CLEAR", paseo_op_token: "CLEAR" } : {}),
      ...(request.disconnectChatgpt ? { disconnect_chatgpt: "yes" } : {}),
    } : undefined;
    if (request.operation === "setup" && request.useChatgptLogin) {
      if (!pendingLogin || request.loginId !== pendingLogin.id || pendingLogin.revision !== targetRevision || pendingLogin.expires <= Date.now() || request.disconnectChatgpt) throw new Error("The pending ChatGPT login changed. Review and confirm the current sign-in.");
      Object.assign(setupCredentials!, { codex_login: pendingLogin.cache, codex_login_owner: pendingLogin.owner, codex_login_relay: pendingLogin.relay, codex_login_manager: chatgptTarget.manager });
      delete setupCredentials!.openai_api_key; delete setupCredentials!.codex_access_token;
    }
    // Bound UTF-8 bytes before accepting the job or clearing any UI values.
    // Reserve half the 64 KiB CLI/enrollment budget for generated keys and grants.
    if (setupCredentials && Buffer.byteLength(JSON.stringify(setupCredentials)) > 32 * 1024) throw new Error("Setup input is too large. Keep the combined UTF-8 configuration and credential input under 32 KiB.");
    const loginController = request.operation === "login" ? new AbortController() : undefined;
    if (loginController) { loginCancellation = loginController; runningLoginId = randomUUID(); clearLogin(); }
    // Snapshot the confirmed target before clearing an earlier result.
    const selected = readyWorkspace;
    if (
      request.operation === "share" &&
      (!selected ||
        selected.shared ||
        selected.channel !== request.channel ||
        selected.slug !== request.slug ||
        selected.agent?.pubkey !== request.agent)
    )
      throw new Error(
        "Prepare this workspace with the selected agent before sharing.",
      );
    if (request.operation !== "share") readyWorkspace = null;
    const setupId = request.operation === "setup" ? randomUUID() : undefined;
    if (setupId) credentialSetup = { id: setupId, phase: "running" };
    job = {
      phase: "running",
      message: {
        setup: "Setting up Ghost Kitchen…",
        login: "Requesting a ChatGPT sign-in code…",
        starter: "Deploying starter agents…",
        import: "Importing remote agents…",
        workspace: "Preparing the workspace…",
        share: "Enabling teammate access…",
      }[request.operation],
    };

    void (async () => {
      try {
        if (
          (await refresh(
            request.operation === "workspace" || request.operation === "share",
            loginController?.signal,
          )) === "pending"
        )
          throw new Error(
            "Ask the Ghost Kitchen operator to admit your owner public key, then check access again.",
          );

        if (request.targetRevision !== targetRevision)
          throw new Error("Gateway changed. Refresh Setup and review your choices before continuing.");

        if (request.operation === "login") {
          loginController!.signal.throwIfAborted();
          const key = await ownerIdentity();
          if (!key || !loginTargetAllowed()) throw new Error("Choose the approved staging target and an owner identity before signing in.");
          try {
            const { code, stdout } = await run(["paseo", "login", "--credential-stdout"], "", 16 * 60_000, message => { job = { phase: "running", message }; }, loginController!.signal);
            if (code !== 0) throw new Error("ChatGPT sign-in did not complete. Retry and check that device sign-in is enabled for your workspace.");
            const cache = JSON.parse(stdout);
            if (stdout.length > 16_384 || cache.auth_mode !== "chatgpt" || cache.OPENAI_API_KEY != null || !["id_token", "access_token", "refresh_token", "account_id"].every(key => typeof cache.tokens?.[key] === "string" && cache.tokens[key].length > 0 && cache.tokens[key].length <= 8192)) throw new Error("The dedicated ChatGPT login is invalid.");
            loginController!.signal.throwIfAborted();
            pendingLogin = { id: runningLoginId!, revision: targetRevision, owner: key.pubkey, relay: chatgptTarget.relay, cache: stdout, expires: Date.now() + 15 * 60_000 };
            const expiryId = pendingLogin.id;
            loginExpiry = setTimeout(() => { if (pendingLogin?.id === expiryId) clearLogin(); }, 15 * 60_000);
            loginExpiry.unref?.();
            job = { phase: "done", message: "ChatGPT sign-in is ready. Confirm its staging enrollment destination, then Run setup within 15 minutes to apply it." };
          } catch (error) {
            if (loginController!.signal.aborted) {
              job = { phase: "error", message: "ChatGPT sign-in cancelled. No login was enrolled." };
              return;
            }
            throw error;
          } finally { if (loginCancellation === loginController) { loginCancellation = undefined; runningLoginId = undefined; } }
          return;
        }

        if (request.operation === "setup") {
          await renewal.pauseForSetup();
          const credentials = setupCredentials!;
          if (request.useChatgptLogin && (!pendingLogin || pendingLogin.id !== request.loginId || pendingLogin.expires <= Date.now())) throw new Error("The pending ChatGPT login changed. Review and confirm the current sign-in.");

          if (gateway) gateway = { ...gateway, admitted: false };
          const permissions = request.gatewayPermissions ?? pendingSetup?.permissions ?? null;
          const { code, stdout, stderr } = await run(
            [
              "paseo",
              "setup",
              "--input-stdin",
              "--inline-via",
              "--skip-channel-sharing",
              "--retain-gateway-renewal",
              ...(request.update || request.removeModels.length > 0 || request.removeDaemonVia || request.removeDaemonGithub || request.disconnectChatgpt || request.useChatgptLogin || Object.values(credentials).some(value => !!value.trim()) ? ["--update"] : []),
              ...(request.replaceSigningKey ? ["--replace-signing-key"] : []),
              ...(pendingSetup ? ["--expected-gateway=" + pendingSetup.pubkey] : []),
              ...gatewayPermissionArgs(permissions),
            ],
            JSON.stringify(credentials),
            5 * 60_000,
          );
          let report: z.infer<typeof setupReport>;
          try { report = setupReport.parse(JSON.parse(stdout)); }
          catch { throw new Error(safeFailure(stderr)); }
          if (code !== 0 && !report.gateway_pending && !report.codex_login_pending) throw new Error(safeFailure(stderr));
          // The manager applied these credentials. Admission problems below
          // fail the job, but a retry must not apply the same edits again.
          credentialSetup = { id: setupId!, phase: "done" };
          if (request.useChatgptLogin || request.disconnectChatgpt) clearLogin();
          changingGateway(report.gateway_pubkey);
          pendingSetup = report.gateway_pending || report.codex_login_pending
            ? { pubkey: report.gateway_pubkey, gateway: !!report.gateway_pending, permissions: report.gateway_pending && !report.gateway_changed ? permissions : null }
            : null;
          gateway = {
            pubkey: report.gateway_pubkey,
            admitted: report.channels.admitted,
            // The refresh below reads what the new grant delegates.
            permissions: null,
          };
          // Preserve an earlier signing key across a plain setup retry.
          signingKey = report.signing_key_to_add ?? signingKey;
          let completedJob: Job = report.channels.admitted
            ? { phase: "done", message: "Your hosted daemon is ready to pair." }
            : {
                phase: "error",
                message:
                  "Ask the relay operator to admit your gateway public key, then run setup again.",
              };
          try {
            if (await refresh(false) === "pending") completedJob = { phase: "error", message: "Setup was saved, but owner admission is now pending. Your signing public key is retained. Ask the operator and refresh access." };
            else if (!gateway?.admitted) completedJob = { phase: "error", message: "Setup was saved, but gateway access is no longer confirmed. Ask the operator and refresh access before pairing." };
          } catch {
            catalogError = "Setup completed, but account status could not be refreshed. Refresh Ghost Kitchen access to retry.";
            completedJob = { phase: "error", message: catalogError };
          }
          if (report.codex_login_reauth) completedJob = { phase: "error", message: "Profile saved. Sign in to ChatGPT again before retrying setup." };
          else if (report.gateway_changed) completedJob = { phase: "error", message: "Profile saved. Gateway changed. Review its permissions before retrying setup." };
          else if (report.gateway_pending) completedJob = { phase: "error", message: "Profile saved. Gateway setup failed. Enable Update stored credentials and run setup with blank fields. No new sign-in needed." };
          else if (report.codex_login_pending) completedJob = { phase: "error", message: "Profile saved. To finish ChatGPT setup, enable Update stored credentials and run setup with blank fields. No new sign-in needed." };
          job = completedJob;
          return;
        }

        if (!gateway?.admitted)
          throw new Error("Complete daemon setup and gateway admission first.");

        if (request.operation === "starter" || request.operation === "import") {
          const prefix =
            request.operation === "starter"
              ? request.handle
              : request.namePrefix;
          const snapshot =
            request.operation === "starter"
              ? JSON.stringify({
                  ...starter,
                  members: starter.members.map((member) => ({
                    ...member,
                    definition: {
                      ...member.definition,
                      runtime: request.runtime,
                      model: request.runtime === "codex" ? member.definition.model : "claude-opus-5-5",
                    },
                  })),
                })
              : request.snapshot;
          const { code, stdout, stderr } = await run(
            [
              "paseo",
              "import-team",
              "-",
              ...(prefix ? ["--name-prefix=" + prefix] : []),
              ...(request.firstChannelOnly ? ["--first-channel-only"] : []),
              ...(!request.share ? ["--keep-private"] : []),
            ],
            snapshot,
            6 * 60 * 60_000,
          );
          if (!stdout) throw new Error(safeFailure(stderr));
          const report = importReport.parse(JSON.parse(stdout));
          await refresh(false);
          const deployed = report.agents.filter(
            (member) => member.deployed,
          ).length;
          const reusedRuntime =
            request.operation === "starter" &&
            report.agents.some(({ harness }) => harness !== request.runtime);
          const count =
            `${deployed} of ${report.agents.length} agents deployed.` +
            (reusedRuntime
              ? " Some agents kept the runtime of an earlier deploy."
              : "");
          job =
            code !== 0 || report.failed.length || report.pending_channel_count
              ? {
                  phase: "error",
                  message: `${count}${pendingJoins(report)} Retry on this host with the same team and handle.`,
                }
              : {
                  phase: "done",
                  message: `${count}${
                    report.warnings.length ? " Run setup with credential updates enabled to refresh the hosted daemon's providers." : ""
                  }`,
                };
          return;
        }

        if (request.operation === "workspace") {
          const channel = channels.find(
            ({ channel_id }) => channel_id === request.channel,
          );
          if (!channel)
            throw new Error(
              "Choose a current team channel that you belong to.",
            );
          const member = agents.find(({ pubkey }) => pubkey === request.agent);
          if (request.agent && !member)
            throw new Error(
              "Choose an agent with a confirmed deployment on this host.",
            );
          const existing = workspaces.filter(
            ({ channel }) => channel === request.channel,
          );
          // A new workspace is named by the owner; its slug is never the channel UUID.
          const slug = request.name !== undefined
            ? await createWorkspace(
                (args, input, timeout) => run(args, input, timeout),
                { name: request.name, sources: request.sources, channel: request.channel, gateway: gateway.pubkey },
                safeFailure,
              )
            : (request.slug ?? existing[0]?.slug);
          if (!slug) throw new Error("Enter a name for this channel's first workspace.");
          if (request.name === undefined && !existing.some((item) => item.slug === slug))
            throw new Error(
              "The selected workspace changed. Refresh your choices and try again.",
            );
          const { shared, ...prepared } = await readJson(
            [
              "paseo",
              "workspace",
              "prepare",
              "--slug=" + slug,
              "--channel=" + request.channel,
              "--gateway=" + gateway.pubkey,
              ...(member ? ["--agent=" + member.pubkey] : []),
              ...(member && request.shareAgent ? ["--share-agent"] : []),
            ],
            workspace.extend({ shared: z.boolean().default(false) }),
          );
          // Offer a newly created workspace for reuse; the next refresh replaces this list.
          if (
            !workspaces.some(
              (item) =>
                item.slug === prepared.slug && item.channel === prepared.channel,
            )
          )
            workspaces = [...workspaces, prepared];
          readyWorkspace = { ...prepared, agent: member, shared };
          job = {
            phase: "done",
            message: request.name !== undefined
              ? `Workspace ${prepared.directory} is ready. Your hosted daemon adds it to its Paseo project list within about a minute.`
              : `Workspace ${prepared.directory} is ready to open on your hosted daemon.`,
          };
          return;
        }

        if (selected?.agent) {
          if (
            selected !== readyWorkspace || !gateway?.admitted ||
            !workspaces.some(
              ({ slug, channel }) =>
                slug === selected.slug && channel === selected.channel,
            )
          ) {
            readyWorkspace = null;
            throw new Error(
              "The workspace changed. Prepare it again before sharing.",
            );
          }
          await readJson(
            [
              "agents",
              "share",
              selected.agent.pubkey,
              "--channel=" + selected.channel,
            ],
            accepted,
          );
          readyWorkspace = { ...selected, shared: true };
          job = {
            phase: "done",
            message: `Teammates can now invoke ${selected.agent.name} in this channel.`,
          };
        }
      } catch (error) {
        job = {
          phase: "error",
          message: loginController?.signal.aborted
            ? "ChatGPT sign-in cancelled. No login was enrolled."
            : error instanceof Error &&
                !(error instanceof SyntaxError || error instanceof z.ZodError)
              ? error.message
              : "The Ghost Kitchen CLI returned an unexpected result. Check that it supports this plugin.",
        };
      } finally {
        if (setupId && job && credentialSetup?.id === setupId && credentialSetup.phase === "running")
          credentialSetup = { id: setupId, phase: job.phase };
        if (loginController && loginCancellation === loginController) { loginCancellation = undefined; runningLoginId = undefined; }
      }
    })();
    return { accepted: true as const, ...(setupId ? { setupId } : {}) };
  });

  // Sections read when they open and when a job ends, so reads can arrive
  // together. A read waits up to 20 s for another short request to finish,
  // inside Paseo's 60 s RPC limit; writes and running jobs refuse at once.
  const syncTurn = async (read = false) => {
    const end = Date.now() + (read ? 20_000 : 0);
    for (;;) {
      await syncTarget();
      if (!busy || job?.phase === "running" || lifetime.signal.aborted || Date.now() >= end) return;
      await new Promise(resolve => setTimeout(resolve, 100));
    }
  };
  const agentSettingsContext = async (revision: string, read = false) => {
    await syncTurn(read);
    if (revision !== targetRevision) throw new Error("Ghost Kitchen connection changed. Refresh before editing agent settings.");
    if (!configured(target) || admission !== "admitted") throw new Error("Check your owner identity and Ghost Kitchen access before editing agent settings.");
    if (busy || job?.phase === "running") throw new Error("A Ghost Kitchen request is already running.");
    busy = true;
  };
  const settingsFailure = (stderr: string) => {
    if (stderr.includes("original enrolled host")) return "Use the original enrolled host or its private journal and signer backup to edit this agent. Existing hosted providers remain usable.";
    if (stderr.includes("settings changed")) return "Agent settings changed. Refresh and review them before continuing.";
    if (stderr.includes("unknown legacy")) return "Confirm replacement of unknown legacy settings before saving.";
    if (stderr.includes("journal") || stderr.includes("another import")) return "The local agent journal is unavailable or busy. Keep it and retry from the original enrolled host.";
    return "Agent settings did not complete. Re-read the saved state; retry any pending apply before editing. The remote result may be uncertain.";
  };
  const registeredFailure = (stderr: string, apply = false) => {
    if (stderr.includes("agent_settings_conflict")) return "Registered settings changed. Read them again before applying your changes.";
    if (stderr.includes("unsupported_agent_settings")) return "This agent's launch uses a custom command, arguments, prompt file, or stored values that this editor cannot change.";
    return apply
      ? "Registered settings were not confirmed. Retry the same apply, or read the current settings. This requires the direct owner identity and a matching manager release."
      : "Registered agents could not be read. This requires the direct owner identity and a matching manager release. Existing agents keep working.";
  };
  // A malformed CLI result is an unconfirmed outcome, reported in the same fixed words.
  const registeredResult = <Schema extends z.ZodType>(schema: Schema, stdout: string, apply = false): z.output<Schema> => {
    try { return schema.parse(JSON.parse(stdout)); } catch { throw new Error(registeredFailure("", apply)); }
  };
  server.handle(registeredList, async request => {
    await agentSettingsContext(request.targetRevision, true);
    try {
      const result = await run(["paseo", "registered-settings", "list"]);
      if (result.code !== 0) throw new Error(registeredFailure(result.stderr));
      return registeredResult(registeredAgents, result.stdout);
    } finally { busy = false; }
  });
  server.handle(registeredRead, async request => {
    await agentSettingsContext(request.targetRevision, true); busy = true;
    try {
      const result = await run(["paseo", "registered-settings", "--agent=" + request.agent, "show"]);
      if (result.code !== 0) throw new Error(registeredFailure(result.stderr));
      return registeredResult(registeredSummary, result.stdout);
    } finally { busy = false; }
  });
  server.handle(registeredApply, async request => {
    await agentSettingsContext(request.targetRevision); busy = true;
    try {
      const result = await run(["paseo", "registered-settings", "--agent=" + request.agent, "apply"], JSON.stringify({ revision: request.revision, settings: request.settings }));
      if (result.code !== 0) throw new Error(registeredFailure(result.stderr, true));
      return registeredResult(registeredSummary, result.stdout, true);
    } finally { busy = false; }
  });
  // Hosted work accounts: owner-signed manager requests, with no credential
  // in any input or output. A manager without routing reports enabled:false.
  const accountsFailure = (stderr: string) => {
    if (stderr.includes("signer_mismatch")) return "This change needs your owner key. Make it from Ghost Kitchen Setup on your personal host.";
    if (stderr.includes("gateway_unavailable")) return "The hosted daemon's enrollment or delegation could not be read. Retry in a minute.";
    if (stderr.includes("gateway_unverified")) return "Register an agent from Ghost Kitchen Setup on your personal host first, so the manager can confirm this daemon's delegation.";
    if (stderr.includes("work_accounts_conflict")) return "Work accounts changed. Refresh them before trying again.";
    // The store write succeeded; repeating the same request repeats the daemon write.
    if (stderr.includes("work_account_delivery_failed")) return `${tokenRefusals.delivery} Retry to update it.`;
    if (stderr.includes("work_account_limit")) return "You already have the most work accounts the manager keeps. Revoke one you no longer use.";
    if (stderr.includes("work_accounts_disabled")) return "Work account routing is not enabled on this Sandbox manager.";
    if (stderr.includes("work_account_claude_disabled")) return "Claude subscription routing is not enabled on this Sandbox manager.";
    if (stderr.includes("work_account_busy")) return "This Claude account's runner is in use. Sign in again when its thread ends.";
    if (stderr.includes("work_account_signin_running")) return "A sign-in for this account is already open. Check it or cancel it first.";
    if (stderr.includes("work_account_signin_browser")) return "A browser sign-in is open for this account. Select Use the browser instead, then Sign in to resume or cancel it.";
    if (stderr.includes("work_account_signin_closed")) return "This sign-in has ended. Start it again.";
    if (stderr.includes("work_account_signin_no_code")) return "This sign-in is not waiting for a code.";
    if (stderr.includes("work_account_runner_failed")) return "The sign-in runner did not respond. Try again.";
    if (stderr.includes("work_account_signin_quota")) return "Every session slot is in use. End a session, then sign in again.";
    return "Work accounts were not confirmed. Refresh them before retrying. This requires the direct owner identity and a matching manager release.";
  };
  // On the hosted daemon, accounts act for the owner with the daemon's
  // gateway key. The manager decides which operations that key may run;
  // revoke and the pool stay owner-key only.
  const hosted = hostedOwner();
  // One deadline inside Paseo's 60 s RPC limit, including time spent waiting
  // for other requests, manager discovery and the final readiness check.
  let hostedTurn: Promise<void> = Promise.resolve();
  const accountsCall = async <Schema extends z.ZodType>(schema: Schema, args: string[], input: unknown, requested: string, read: boolean,
    { failure = accountsFailure, routes }: {
      failure?: (stderr: string) => string;
      routes?: readonly { provider: string; account: string }[];
    } = {}): Promise<z.output<Schema>> => {
    const budget = 45_000;
    const deadline = performance.now() + budget;
    const expired = new AbortController();
    const signal = AbortSignal.any([lifetime.signal, expired.signal]);
    const timeout = new Error("Account request timed out. Refresh to check what was saved before retrying.");
    const changed = new Error("Ghost Kitchen connection changed. Refresh before editing accounts.");
    const remaining = () => {
      const ms = Math.floor(deadline - performance.now());
      if (ms <= 0 || expired.signal.aborted) throw timeout;
      signal.throwIfAborted();
      if (requested !== targetRevision || hosted !== hostedOwner()) throw changed;
      return Math.min(ms, 30_000);
    };
    const execute = async () => {
      remaining();
      if (!hosted) await agentSettingsContext(requested, read);
      try {
        const manager = hosted ? await hostedManager(signal) : undefined;
        const invoke = async <S extends z.ZodType>(output: S, command: string[], body?: unknown): Promise<z.output<S>> => {
          const cli = ["paseo", "work-accounts", ...command];
          const stdin = body === undefined ? "" : JSON.stringify(body);
          const result = hosted
            ? await runHostedBuzz(cli, stdin, remaining(), signal, manager)
            : await run(cli, stdin, remaining(), undefined, signal);
          remaining();
          if (result.code !== 0) throw new Error(failure(result.stderr));
          try { return output.parse(JSON.parse(result.stdout)); } catch { throw new Error(failure("")); }
        };
        // No other account request can run between this read and the write.
        if (routes) {
          const latest = await invoke(hostedAccounts, ["list"]);
          if (!latest.enabled || routes.some(route => !latest.accounts.some(account =>
            account.id === route.account && account.provider === route.provider && account.status === "ready" && !account.cleanup_pending)))
            throw new Error("Routing or an account is unavailable. Refresh accounts and review the order before saving.");
          if (!hosted) {
            // syncTarget is suspended while this request holds the personal host lock.
            const stored = await settings.read();
            const current = stored.status === "ready" && stored.values.enabled ? stored.values : undefined;
            if (JSON.stringify(current) !== JSON.stringify(target) || (await ownerIdentity())?.pubkey !== owner) throw changed;
          }
        }
        return await invoke(schema, args, input);
      } finally { if (!hosted) busy = false; }
    };
    const turn = hosted ? hostedTurn.then(execute) : execute();
    // Keep the queue locked until the CLI exits even when the caller timed out.
    if (hosted) hostedTurn = turn.then(() => {}, () => {});
    let timer: ReturnType<typeof setTimeout> | undefined;
    const expiry = new Promise<never>((_, reject) => {
      timer = setTimeout(() => { expired.abort(timeout); reject(timeout); }, budget);
    });
    try { return await Promise.race([turn, expiry]); }
    finally { clearTimeout(timer); }
  };
  server.handle(hostedList, request => accountsCall(hostedAccounts, ["list"], undefined, request.targetRevision, true));
  server.handle(hostedRoster, request => accountsCall(rosterAccounts, ["roster"], undefined, request.targetRevision, true));
  server.handle(hostedConnect, ({ targetRevision, revision, provider, alias }) =>
    accountsCall(hostedAccounts, ["connect"], { revision, provider, alias }, targetRevision, false));
  server.handle(hostedRename, ({ targetRevision, revision, account, alias }) =>
    accountsCall(hostedAccounts, ["rename"], { revision, account, alias }, targetRevision, false));
  server.handle(hostedDiscard, ({ targetRevision, revision, account }) =>
    accountsCall(hostedAccounts, ["discard"], { revision, account }, targetRevision, false));
  server.handle(hostedPool, ({ targetRevision, revision, tiers }) =>
    accountsCall(hostedAccounts, ["pool"], { revision, tiers }, targetRevision, false));
  server.handle(hostedSetModelPolicy, ({ targetRevision, revision, policy }) =>
    accountsCall(hostedAccounts, ["set-model-policy"], { revision, policy }, targetRevision, false));
  // Only the hosted daemon runs the same providers as hosted agents, so only it
  // lists models. Elsewhere, and on any listing failure, Setup takes free text.
  const providerModelList = createProviderModels(paseoExec);
  server.handle(hostedProviderModels, async () => {
    if (!hosted) return { codex: null, claude: null, gemini: null };
    const [codex, claude, gemini] = await Promise.all((["codex", "claude", "gemini"] as const).map(providerModelList));
    return { codex, claude, gemini };
  });
  server.handle(hostedSetLevel, ({ targetRevision, agent, revision, level }) =>
    accountsCall(workerAccounts, ["--agent=" + agent, "set-level"], { revision, level }, targetRevision, false));
  server.handle(enableCodex, ({ targetRevision, revision, account }) => {
    if (hosted) throw new Error("Enable Codex for workers on your personal host.");
    return accountsCall(hostedAccounts, ["enable-codex"], { revision, account }, targetRevision, false,
      { failure: stderr => stderr.includes("invalid_work_accounts") || stderr.includes("work_account_unsupported")
        ? "Could not enable this subscription. Refresh accounts and check that the manager supports Codex workers."
        : accountsFailure(stderr) });
  });
  server.handle(hostedRevoke, ({ targetRevision, revision, account }) =>
    accountsCall(hostedAccounts, ["revoke"], { revision, account }, targetRevision, false));
  // A subscription token for the hosted Paseo assistant goes to the CLI on
  // stdin only. It is not logged, kept, or part of any reply. A manager
  // that predates tokens refuses the action as an invalid request.
  server.handle(hostedSetToken, ({ targetRevision, revision, account, token }) =>
    accountsCall(hostedAccounts, ["set-token"], { revision, account, token }, targetRevision, false,
      { failure: stderr => stderr.includes("invalid_work_accounts") ? tokenRefusals.unsupported : accountsFailure(stderr) }));
  server.handle(hostedSignin, ({ targetRevision, account }) =>
    accountsCall(claudeSignin, ["signin"], { account }, targetRevision, false));
  server.handle(hostedSigninStatus, ({ targetRevision, account }) =>
    accountsCall(claudeSignin, ["signin-status"], { account }, targetRevision, false));
  server.handle(hostedSigninCancel, ({ targetRevision, account }) =>
    accountsCall(claudeSignin, ["signin-cancel"], { account }, targetRevision, false));
  // Browser/device connection (shared/provider-connect.ts) across all 3 providers.
  // Any pasted code goes to the CLI on stdin only, is not logged and is not kept.
  const connectCall = (args: string[], provider: string, input: Record<string, string>, targetRevision: string) => {
    if (!browserProviders.includes(provider as never)) throw new Error("Sign-in for this provider is not available from Ghost Kitchen yet.");
    return accountsCall(connectReply, args, input, targetRevision, false);
  };
  server.handle(providerConnect, ({ targetRevision, provider, account }) =>
    connectCall(["signin"], provider, { account, flow: "browser" }, targetRevision));
  server.handle(providerRenew, ({ targetRevision, provider, account }) =>
    connectCall(["renew"], provider, { account }, targetRevision));
  server.handle(providerConnectStatus, ({ targetRevision, provider, account }) =>
    connectCall(["signin-status"], provider, { account }, targetRevision));
  server.handle(providerConnectCode, ({ targetRevision, provider, account, attempt, code }) =>
    connectCall(["signin-code"], provider, { account, attempt, code }, targetRevision));
  server.handle(providerConnectCancel, ({ targetRevision, provider, account, attempt }) =>
    connectCall(["signin-cancel"], provider, attempt ? { account, attempt } : { account }, targetRevision));
  server.handle(workerShow, ({ targetRevision, agent }) =>
    accountsCall(workerAccounts, ["--agent=" + agent, "show"], undefined, targetRevision, true));
  server.handle(workerAssign, ({ targetRevision, agent, revision, routes }) =>
    accountsCall(workerAccounts, ["--agent=" + agent, "assign"], { revision, routes }, targetRevision, false, {
      routes: routes.filter(isAccountRoute),
    }));

  server.handle(hostedCredentialsStatus, async ({ targetRevision: requested }) => {
    const budget = 30_000;
    const deadline = performance.now() + budget;
    const expired = new AbortController();
    const signal = AbortSignal.any([lifetime.signal, expired.signal]);
    const timeout = new Error("Credential status request timed out. Try again.");
    const remaining = () => {
      const ms = Math.floor(deadline - performance.now());
      if (ms <= 0 || expired.signal.aborted) throw timeout;
      signal.throwIfAborted();
      if (requested !== targetRevision || hosted !== hostedOwner()) throw new Error("Ghost Kitchen connection changed. Refresh before checking credentials.");
      return Math.min(ms, 20_000);
    };
    const execute = async () => {
      remaining();
      if (!hosted) await agentSettingsContext(requested, true);
      try {
        const manager = hosted ? await hostedManager(signal).catch(() => undefined) : undefined;
        let currentProfile: z.infer<typeof accountProfile> | null = null;
        if (!hosted || manager) {
          const prof = hosted
            ? await runHostedBuzz(["paseo", "profile"], "", remaining(), signal, manager).catch(() => null)
            : await run(["paseo", "profile"], "", remaining(), undefined, signal).catch(() => null);
          if (prof && prof.code === 0) {
            try {
              const parsed = accountProfile.safeParse(JSON.parse(prof.stdout));
              if (parsed.success) currentProfile = parsed.data;
            } catch {
              // Malformed or empty CLI stdout leaves profile unavailable (null).
            }
          }
        }
        let delegation: z.infer<typeof delegationSummary> | null = null;
        if (hosted) {
          const del = await runHostedBuzz(["paseo", "delegation", "--owner=" + hosted], "", remaining(), signal).catch(() => null);
          if (del && del.code === 0) {
            try {
              const parsed = delegationSummary.safeParse(JSON.parse(del.stdout));
              if (parsed.success) delegation = parsed.data;
            } catch {
              // Malformed or empty CLI stdout leaves delegation unavailable (null).
            }
          }
        }
        return { profile: currentProfile, delegation };
      } finally { if (!hosted) busy = false; }
    };
    const turn = hosted ? hostedTurn.then(execute) : execute();
    if (hosted) hostedTurn = turn.then(() => {}, () => {});
    let timer: ReturnType<typeof setTimeout> | undefined;
    const expiry = new Promise<never>((_, reject) => {
      timer = setTimeout(() => { expired.abort(timeout); reject(timeout); }, budget);
    });
    try { return await Promise.race([turn, expiry]); }
    finally { clearTimeout(timer); }
  });

  server.handle(hostedSetCredentials, ({ targetRevision, github_owner, github_read_token, via_profile, op_token }) => {
    const body: Record<string, string | null> = {};
    if (github_owner !== undefined) body.github_owner = github_owner;
    if (github_read_token !== undefined) body.github_read_token = github_read_token;
    if (via_profile !== undefined) body.via_profile = via_profile;
    if (op_token !== undefined) body.op_token = op_token;
    return accountsCall(daemonCredentialPresence, ["set-credentials"], body, targetRevision, false, {
      failure: stderr => {
        if (stderr.includes("github_login_mismatch") || stderr.includes("different login") || stderr.includes("GitHub refused")) {
          return "GitHub rejected this read token or it belongs to a different GitHub account than your enrolled login.";
        }
        if (stderr.includes("invalid_git_read_token")) {
          return "The daemon GitHub read token must be a fine-grained token starting with github_pat_.";
        }
        if (stderr.includes("invalid_daemon_via_pair")) {
          return "Enter both valid Via TOML configuration and the dedicated vault token, or clear both together.";
        }
        if (stderr.includes("daemon_not_enrolled")) {
          return "No hosted Paseo daemon is enrolled yet. Run setup on your personal host first.";
        }
        return accountsFailure(stderr);
      },
    });
  });

  server.handle(hostedRouting, request => accountsCall(routingPreview, ["routing"], undefined, request.targetRevision, true));
  server.handle(hostedSetDefault, ({ targetRevision, revision, default: value }) =>
    accountsCall(z.object({ default: ownerDefault, default_revision: z.string().max(256) }).strict(), ["set-default"], { revision, default: value }, targetRevision, false));
  server.handle(hostedSetMode, ({ targetRevision, agent, revision, mode }) =>
    accountsCall(z.object({ worker: routingRow }).strict(), ["--agent=" + agent, "set-mode"], { revision, mode }, targetRevision, false));
  server.handle(agentSettingsRead, async request => {
    await agentSettingsContext(request.targetRevision, true); busy = true;
    try {
      const result = await run(["paseo", "agent-settings", "--agent=" + request.agent, "show"]);
      if (result.code !== 0) throw new Error(settingsFailure(result.stderr));
      return agentSettingsSummary.parse(JSON.parse(result.stdout));
    } finally { busy = false; }
  });
  server.handle(agentSettingsSave, async request => {
    await agentSettingsContext(request.targetRevision); busy = true;
    try {
      const result = await run(["paseo", "agent-settings", "--agent=" + request.agent, "save"], JSON.stringify({ revision: request.revision, replace_unknown: request.replaceUnknown, settings: request.settings }));
      if (result.code !== 0) throw new Error(settingsFailure(result.stderr));
      return agentSettingsSummary.parse(JSON.parse(result.stdout));
    } finally { busy = false; }
  });
  server.handle(agentSettingsApply, async request => {
    await agentSettingsContext(request.targetRevision);
    job = { phase: "running", message: "Preparing the saved agent settings…" };
    try {
      const preparedResult = await run(["paseo", "agent-settings", "--agent=" + request.agent, "--revision=" + request.revision, "prepare"]);
      if (preparedResult.code !== 0) throw new Error(settingsFailure(preparedResult.stderr));
      const prepared = z.object({ prepared: z.literal(true), already_applied: z.boolean(), settings: agentSettingsSummary }).parse(JSON.parse(preparedResult.stdout));
      if (prepared.already_applied) {
        job = { phase: "done", message: "This saved revision is already applied." }; busy = false;
        return { accepted: true as const };
      }
      job = { phase: "running", message: "Applying saved settings in a private verification thread…" };
      busy = false;
      void (async () => {
        try {
          const result = await run(["paseo", "agent-settings", "--agent=" + request.agent, "--revision=" + request.revision, "apply"], "", 12 * 60_000);
          if (result.code !== 0) throw new Error(settingsFailure(result.stderr));
          const report = z.object({ applied: z.literal(true), settings: agentSettingsSummary, paseo_sync: z.unknown().optional() }).parse(JSON.parse(result.stdout));
          job = { phase: "done", message: report.paseo_sync ? "Agent settings applied. Refresh or renew daemon setup if the provider list is stale." : "Agent settings applied; its private verification thread is ready." };
        } catch (error) { job = { phase: "error", message: error instanceof Error && !(error instanceof SyntaxError || error instanceof z.ZodError) ? error.message : "The agent settings result is uncertain. Re-read and retry the saved apply." }; }
      })();
      return { accepted: true as const };
    } catch {
      busy = false;
      job = { phase: "error", message: "Agent settings were not acknowledged. Refresh the saved state; retry any pending apply." };
      throw new Error(job.message);
    }
  });

  const channelHost: Parameters<typeof registerChannelAgents>[1] = {
    sync: syncTurn,
    revision: () => targetRevision,
    ready: () => configured(target) && admission === "admitted",
    running: operationRunning,
    setBusy: value => { busy = value; },
    setJob: value => { job = value; },
    run: (args, input, timeout) => run(args, input, timeout),
  };
  registerChannelAgents(server, channelHost);
  if (!hosted) registerInvitedTeams(server, channelHost, () => target?.relay ?? process.env.BUZZ_RELAY_URL ?? "");
  // On the hosted daemon, People in channels acts for the owner with the
  // daemon's gateway key; the relay checks the owner's grant at commit.
  registerChannelMembers(server, hosted
    ? {
        ...channelHost,
        sync: async () => {},
        ready: () => true,
        run: (args, input = "", timeout = 30_000) => runHostedBuzz(args, input, timeout, lifetime.signal),
        owner: hosted,
      }
    : channelHost);
  registerChannelSettings(server, { ...channelHost, channelsChanged: async () => { await refresh(false); } });

  const listed = (revision: string, list: { slug: string; channel: string; directory: string }[]) => {
    if (revision !== targetRevision) return;
    workspaces = list.map(({ slug, channel, directory }) => ({ slug, channel, directory }));
    if (readyWorkspace && !workspaces.some(({ slug, channel }) => slug === readyWorkspace?.slug && channel === readyWorkspace.channel)) readyWorkspace = null;
  };
  registerNewWorkspace(server, {
    sync: syncTurn,
    revision: () => targetRevision,
    ready: () => configured(target) && admission === "admitted",
    gateway: () => (gateway?.admitted ? gateway.pubkey : null),
    running: operationRunning,
    setBusy: value => { busy = value; },
    setJob: value => { job = value; },
    run: (args, input, timeout) => run(args, input, timeout),
    identity: async () => {
      const key = await ownerIdentity();
      if (!key) throw new Error("Create a Ghost Kitchen identity before creating a workspace.");
      return { owner: key.pubkey, relay: target?.relay ?? process.env.BUZZ_RELAY_URL ?? "" };
    },
    failure: safeFailure,
    listed,
    channelsChanged: async () => { await refresh(false); },
  });

  registerAgents(server, {
    sync: syncTurn,
    revision: () => targetRevision,
    ready: () => configured(target) && admission === "admitted",
    gateway: () => (gateway?.admitted ? gateway.pubkey : null),
    running: operationRunning,
    setBusy: value => { busy = value; },
    setJob: value => { job = value; },
    run: (args, input, timeout) => run(args, input, timeout),
    identity: async () => {
      const key = await ownerIdentity();
      if (!key) throw new Error("Create a Ghost Kitchen identity before changing your agents.");
      return { owner: key.pubkey, relay: target?.relay ?? process.env.BUZZ_RELAY_URL ?? "" };
    },
    channels: () => channels,
    failure: safeFailure,
    agentsChanged: async () => { await refresh(false); },
  });

  registerWorkspaces(server, {
    sync: syncTurn,
    revision: () => targetRevision,
    ready: () => configured(target) && admission === "admitted",
    running: operationRunning,
    setBusy: value => { busy = value; },
    run: (args, input, timeout) => run(args, input, timeout),
    listed,
    removed: (revision, slug) => {
      if (revision !== targetRevision) return;
      workspaces = workspaces.filter((item) => item.slug !== slug);
      if (readyWorkspace?.slug === slug) readyWorkspace = null;
    },
  });

  server.handle(cancelLogin, async ({ targetRevision: revision, loginId }) => {
    if (revision !== targetRevision) throw new Error("Ghost Kitchen target changed. Refresh before cancelling sign-in.");
    if (job?.phase === "running" && !loginCancellation) throw new Error("A setup operation is already running. Its enrollment cannot be discarded after submission.");
    if ((pendingLogin || runningLoginId) && loginId !== (pendingLogin?.id ?? runningLoginId)) throw new Error("The pending ChatGPT login changed. Refresh before discarding it.");
    clearLogin();
    loginCancellation?.abort();
    return { cancelled: true as const };
  });

  server.handle(pairing, async (request) => {
    await syncTarget();
    if (request.targetRevision !== targetRevision) throw new Error("Ghost Kitchen connection changed. Review this host before pairing.");
    if (busy || job?.phase === "running" || !gateway?.admitted)
      throw new Error("Complete daemon setup before requesting pairing.");
    const expected = gateway.pubkey;
    const expectedOwner = owner;
    busy = true;
    try {
      if ((await refresh(false)) !== "admitted")
        throw new Error("Check your Ghost Kitchen access before pairing.");
      if (!gateway?.admitted) throw new Error("Gateway access was revoked or is not admitted. Run setup after operator approval.");
      if (gateway.pubkey !== expected) throw new Error("Gateway changed. Review the new gateway before pairing.");
      // The link and its QR code carry the daemon password: returned to this
      // client only, never stored or logged.
      const { code, stdout } = await run(["paseo", "pairing", "--link-json", "--expected-gateway=" + gateway.pubkey]);
      let parsed: { link?: unknown; qr?: unknown } | undefined;
      try { parsed = code === 0 && stdout.length <= 64 * 1024 ? JSON.parse(stdout) : undefined; } catch { parsed = undefined; }
      const qr = qrRows.safeParse(parsed?.qr);
      if (
        typeof parsed?.link !== "string" ||
        parsed.link.length > 8192 ||
        !/^https:\/\/[^\s]+\/#connect=[^\s]+$/.test(parsed.link) ||
        !qr.success
      )
        throw new Error(
          "Could not read the pairing link. Set up your Ghost Kitchen daemon first.",
        );
      const currentOwner = await ownerIdentity();
      if (!currentOwner || currentOwner.pubkey !== expectedOwner || request.targetRevision !== targetRevision || gateway.pubkey !== expected)
        throw new Error("Ghost Kitchen connection changed. Review this host before pairing.");
      return { link: parsed.link, qr: qr.data };
    } finally {
      busy = false;
    }
  });
  // A personal host reconciles shared channel folders every 60 s once it has an enrolled identity.
  // A hosted daemon runs its own reconcile.
  const reconcileShared = createSharedReconciler({
    run: (args, input, timeout) => run(args, input, timeout),
    identity: async () => {
      if (process.env.BUZZ_PASEO_OWNER) return null;
      await syncTarget();
      if (!configured(target)) return null;
      const key = await ownerIdentity();
      return key ? { owner: key.pubkey, relay: target?.relay ?? process.env.BUZZ_RELAY_URL ?? "" } : null;
    },
    log: (message) => console.warn(`buzz-setup shared workspaces: ${message}`),
  });
  const sharedTimer = setInterval(() => { void reconcileShared(); }, 60_000);
  sharedTimer.unref?.();
  void reconcileShared();
  return () => { clearInterval(sharedTimer); renewal.stop(); clearLogin(); loginCancellation?.abort(); lifetime.abort(); };
}
