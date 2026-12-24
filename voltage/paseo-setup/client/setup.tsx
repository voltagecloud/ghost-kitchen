import { InvitedTeams } from "./invited-team";
import type { z } from "zod";
import type { HostedAccounts } from "../shared/hosted-accounts";
import { BundleLocation, ConnectionForm, SetupProgress } from "./first-run";
import { BundleUpdates } from "./bundle-updates";
import { WorkspaceRequestInbox } from "./workspace-requests";
import { RegisteredSettingsEditor } from "./registered-settings";
import { firstChatStep } from "./first-chat";
import { HostedAgentAccounts, HostedWorkAccounts, type AccountLiveMark, type LevelUpdate } from "./hosted-accounts";
import { HostedCredentials } from "./hosted-credentials";
import { AutomaticRouting } from "./automatic-routing";
import { AgentSettingsEditor } from "./agent-settings";
import { Agents } from "./agents";
import { ChannelAgents } from "./channel-agents";
import { ChannelMembers } from "./channel-members";
import { Workspaces } from "./workspaces";
import { NewWorkspace } from "./new-workspace";
import { TeamChannel } from "./team-channel";
import { chooseWorkspace, defaultWorkspaceName, newWorkspace, NewWorkspaceFields, planNewWorkspace } from "./workspace-form";
import { loginConsent } from "../shared/login-consent";
import { credentialPairError, isModelField, previewCredentials, storedPresence, usesSandboxVault, type ModelField } from "./credential-edits";
import { useEffect, useRef, useState } from "react";
import { Text, View } from "react-native";
import { useSettings, useRpc, type PluginSurfaceProps } from "@getpaseo/plugin/client";
import {
  copyText,
  SettingsAction,
  SettingsCard,
  SettingsInput,
  SettingsRow,
  SettingsSection,
  SettingsSelect,
  SettingsSwitch,
  TextInput,
} from "@getpaseo/plugin/client/ui";
import {
  cancelLogin,
  checkAccess,
  createBuzzIdentity,
  gatewayPermissionLabel,
  gatewayPermissions,
  handle,
  pairing,
  profileFields,
  start,
  status,
  storedCredentialStatus,
  type GatewayPermission,
} from "../shared/contracts";

import { cliCleanupWarning, identityFailureMessage, identityRequestFailed } from "../shared/identity";
import chatgptTarget from "../shared/chatgpt-target.json";
import release from "../shared/release.json";
import { privateMeaning, sharedMeaning } from "../shared/channel-agents";
import { hostSettings } from "../shared/settings";

/**
 * A server message that ends in an allowlisted code is fixed copy and safe to
 * show. Paseo wraps it as "Request failed: <message> requestType=…".
 */
const codedMessage = (error: unknown, fallback: string) =>
  (error instanceof Error && /^(?:Request failed: )?(.*?\(code: [a-z_]+\))/s.exec(error.message)?.[1]) || fallback;

/** Runs of equal modules in one QR row, so a row draws as a few views. */
function qrRuns(row: string) {
  const runs: { dark: boolean; length: number }[] = [];
  for (const module of row) {
    const dark = module === "1";
    if (runs.at(-1)?.dark === dark) runs[runs.length - 1].length += 1;
    else runs.push({ dark, length: 1 });
  }
  return runs;
}

/**
 * The pairing QR code, drawn here from the CLI's modules: no image service
 * sees the link. Black on white with a four-module quiet zone, as scanners
 * expect in any theme.
 */
export function PairingQr({ rows }: { rows: readonly string[] }) {
  const unit = Math.max(2, Math.floor(264 / (rows.length + 8)));
  return (
    <View
      accessible
      accessibilityRole="image"
      accessibilityLabel="Pairing QR code for your hosted daemon. Scan it with Scan QR in the Paseo app on your phone. Anyone who scans it can use your daemon."
      style={{ backgroundColor: "#ffffff", padding: unit * 4, alignSelf: "flex-start" }}
    >
      {rows.map((row, y) => (
        <View key={y} style={{ flexDirection: "row", height: unit }}>
          {qrRuns(row).map(({ dark, length }, x) => (
            <View key={x} style={{ width: length * unit, height: unit, backgroundColor: dark ? "#000000" : "#ffffff" }} />
          ))}
        </View>
      ))}
    </View>
  );
}

const visibility = "A Ghost Kitchen agent session posts your prompts and replies to the workspace’s channel. Channel members can read them even if only you can invoke the agent.";

export function BuzzSetup({ theme }: PluginSurfaceProps) {
  const readStatus = useRpc(status);
  const [current, setCurrent] =
    useState<Awaited<ReturnType<typeof readStatus>>>();
  // A status read that failed: why, in words the person can act on.
  const [statusError, setStatusError] = useState<string | null>(null);
  const statusFailure = (error: unknown) =>
    error instanceof Error && error.message.includes("(code: host_settings)")
      ? "Ghost Kitchen Setup cannot read this host's saved connection settings. Reload Ghost Kitchen Setup in Settings, Plugins. (code: host_settings) Retrying…"
      : "Cannot reach Ghost Kitchen Setup on this host. Retrying…";
  const statusGeneration = useRef(0);

  const refreshStatus = async () => {
    const generation = ++statusGeneration.current;
    try {
      const next = await readStatus({});
      if (generation !== statusGeneration.current) return;
      setCurrent(next);
      setStatusError(null);
    } catch (error) {
      if (generation === statusGeneration.current) setStatusError(statusFailure(error));
    }
  };
  useEffect(() => {
    let active = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const poll = async () => {
      await refreshStatus();
      if (active) timer = setTimeout(poll, 1500);
    };
    void poll();
    return () => {
      active = false;
      statusGeneration.current++;
      clearTimeout(timer);
    };
  }, [readStatus]);

  const textStyle = { color: theme.colors.foreground };
  const alert = statusError && <Text accessibilityRole="alert" style={textStyle}>{statusError}</Text>;
  if (!current) return alert || <Text style={textStyle}>Checking Ghost Kitchen Setup…</Text>;
  // The manager can rotate the gateway without changing host settings.
  // A different identity owns a fresh tree, including requests still in flight.
  const identity = current.identity;
  const owner = identity && identity.source !== "unavailable" ? identity.pubkey : "";
  const connection = [current.targetRevision, current.hosted, owner, current.gateway?.pubkey].join(":");
  return <>
    {alert}
    <SetupSession key={connection} theme={theme} current={current} stale={!!statusError} refreshStatus={refreshStatus} />
  </>;
}

function SetupSession({ theme, current, stale, refreshStatus }: Pick<PluginSurfaceProps, "theme"> & {
  stale: boolean;
  current: z.output<typeof status.output>;
  refreshStatus: () => Promise<void>;
}) {
  const active = useRef(true);
  useEffect(() => { active.current = true; return () => { active.current = false; }; }, []);
  const [accountSnapshot, setAccountSnapshot] = useState<{ targetRevision: string; store: HostedAccounts }>();
  const [liveMarks, setLiveMarks] = useState<Record<string, AccountLiveMark>>({});
  useEffect(() => { setLiveMarks({}); }, [current.targetRevision]);
  const [levelUpdate, setLevelUpdate] = useState<LevelUpdate>();
  const [orderVersions, setOrderVersions] = useState<Record<string, number>>({});
  const refreshOrder = (agent: string) => setOrderVersions(previous => ({ ...previous, [agent]: (previous[agent] ?? 0) + 1 }));
  const [routingRevision, setRoutingRevision] = useState(0);
  const refreshAssignments = () => {
    if (active.current) setRoutingRevision(value => value + 1);
  };
  const [readAccess, setReadAccess] = useState(false);
  const [workspaceTools, setWorkspaceTools] = useState(false);
  const [peopleTools, setPeopleTools] = useState(false);
  const [maintenance, setMaintenance] = useState(false);
  const [credentialsOpen, setCredentialsOpen] = useState(false);
  const host = useSettings(hostSettings);
  const [importing, setImporting] = useState(false);
  const [repair, setRepair] = useState(false);
  const [modelOptions, setModelOptions] = useState(false);
  const [sandboxConfig, setSandboxConfig] = useState(false);
  const [permissionPanel, setPermissionPanel] = useState<"channels" | "credentials" | null>(null);
  const check = useRpc(checkAccess);
  const saveIdentity = useRpc(createBuzzIdentity);
  const startJob = useRpc(start);
  const readPairing = useRpc(pairing);
  const cancelSignIn = useRpc(cancelLogin);
  const [feedback, setFeedback] = useState<{
    message: string;
    error?: boolean;
  }>();
  const [performing, setWorking] = useState(false);
  const working = performing || stale;
  const pending = useRef(false);
  const [privateKey, setPrivateKey] = useState("");
  const [identityForm, setIdentityForm] = useState(0);
  const [credentials, setCredentials] = useState<Record<string, string>>({});
  const [credentialForm, setCredentialForm] = useState(0);
  const [removeModels, setRemoveModels] = useState<ModelField[]>([]);
  const [removeDaemonVia, setRemoveDaemonVia] = useState(false);
  const [removeDaemonGithub, setRemoveDaemonGithub] = useState(false);
  const [confirmedLoginId, setConfirmedLoginId] = useState<string | null>(null);
  const confirmLoginDestination = loginConsent(current?.loginReady ?? false, current?.loginId ?? null, confirmedLoginId);
  const [disconnectChatgpt, setDisconnectChatgpt] = useState(false);
  const [update, setUpdate] = useState(false);
  const [replaceSigningKey, setReplaceSigningKey] = useState(false);
  // Null until the owner changes a switch: Run setup then keeps the current grant's.
  const [hostedPermissions, setHostedPermissions] = useState<GatewayPermission[] | null>(current.pendingPermissions ?? null);
  const [submittedSetupId, setSubmittedSetupId] = useState<string>();
  const [namePrefix, setNamePrefix] = useState("");
  const [runtime, setRuntime] = useState<"codex" | "claude">("codex");
  const [customImport, setCustomImport] = useState(false);
  // Sharing requires an explicit owner choice.
  const [firstChannelOnly, setFirstChannelOnly] = useState(false);
  const [shareTeam, setShareTeam] = useState(false);
  // The team channel step asks New workspace to open with a channel chosen.
  const [teamRequest, setTeamRequest] = useState<{ channel: string; workspaceName: string; serial: number } | null>(null);
  const [snapshot, setSnapshot] = useState("");
  const [channelId, setChannel] = useState("");
  const [workspaceSlug, setWorkspace] = useState("");
  const [agentKey, setAgent] = useState("");
  const [shareWorkspaceAgent, setShareWorkspaceAgent] = useState(false);
  // Starts from the channel's default name when a channel or "New workspace…" is chosen.
  const [workspaceName, setWorkspaceName] = useState("");
  const [sourceText, setSourceText] = useState("");
  // The QR code carries the daemon password: shown on request, for two
  // minutes at most, and dropped on a target change.
  const [pairingQr, setPairingQr] = useState<string[] | null>(null);
  useEffect(() => {
    if (!pairingQr) return undefined;
    const timer = setTimeout(() => setPairingQr(null), 120_000);
    return () => clearTimeout(timer);
  }, [pairingQr]);
  const clearCredentialDraft = () => {
    setConfirmedLoginId(null);
    setRemoveModels([]); setRemoveDaemonVia(false); setRemoveDaemonGithub(false); setDisconnectChatgpt(false);
    setCredentials({}); setCredentialForm(value => value + 1);
    setUpdate(false); setReplaceSigningKey(false);
    setSubmittedSetupId(undefined);
  };
  // `done` means the manager applied this draft, even when the job then reports an admission error.
  useEffect(() => {
    const result = current?.credentialSetup;
    if (submittedSetupId && result?.id === submittedSetupId) {
      if (result.phase === "done") {
        const granted = current?.gateway?.permissions;
        if (granted && hostedPermissions && granted.length === hostedPermissions.length &&
            hostedPermissions.every(p => granted.includes(p))) setHostedPermissions(null);
        clearCredentialDraft();
      }
      else if (result.phase === "error") setSubmittedSetupId(undefined);
    }
  }, [current?.credentialSetup, submittedSetupId, current?.gateway?.permissions, hostedPermissions]);
  // A different or no longer admitted gateway takes its QR code with it.
  useEffect(() => { setPairingQr(null); }, [current?.gateway?.pubkey, current?.gateway?.admitted]);
  useEffect(() => { if (!current?.loginReady) setConfirmedLoginId(null); }, [current?.loginId]);
  const textStyle = { color: theme.colors.foreground };
  const disabled = stale || working || current?.job?.phase === "running";

  const perform = async (operation: () => Promise<void>, failure: string) => {
    if (stale || pending.current) return;
    pending.current = true;
    setWorking(true);
    setFeedback(undefined);
    try {
      await operation();
    } catch {
      setFeedback({ message: failure, error: true });
    } finally {
      if (active.current) await refreshStatus();
      pending.current = false;
      setWorking(false);
    }
  };

  const copy = (text: string, message: string) =>
    perform(async () => {
      await copyText(text);
      setFeedback({ message });
    }, "Cannot copy to the clipboard.");
  const announce = feedback && (
    <Text
      accessibilityRole={feedback.error ? "alert" : undefined}
      accessibilityLiveRegion="polite"
      style={textStyle}
    >
      {feedback.message}
    </Text>
  );

  if (current.hosted)
    return (
      <>
      {current.job && <Text accessibilityRole={current.job.phase === "error" ? "alert" : undefined}
        accessibilityLiveRegion="polite" style={textStyle}>{current.job.message}</Text>}
      {current.cleanupWarning && <Text accessibilityRole="alert" accessibilityLiveRegion="polite" style={textStyle}>{cliCleanupWarning}</Text>}
      <HostedCredentials key={`creds-${current.targetRevision}`} targetRevision={current.targetRevision} disabled={working} theme={theme} />
      <HostedWorkAccounts theme={theme} hosted liveMarks={liveMarks} onAccountsChanged={refreshAssignments} key={`accounts-${current.targetRevision}`} targetRevision={current.targetRevision} disabled={working}>
        {(store, update) => <>
          <AutomaticRouting refreshRevision={routingRevision} snapshot={store} onRead={update} onModeChanged={refreshOrder}
            onLevelSaved={(worker, previousRevision) => setLevelUpdate({ targetRevision: current.targetRevision, worker, previousRevision })} targetRevision={current.targetRevision} disabled={working} />
          <HostedAgentAccounts refreshRevision={routingRevision} snapshot={store} levelUpdate={levelUpdate} orderVersions={orderVersions} onAssigned={refreshAssignments} onMarks={setLiveMarks} targetRevision={current.targetRevision} disabled={working} />
        </>}
      </HostedWorkAccounts>
      <SettingsSection title="Workspaces">
        <SettingsCard>
          <SettingsRow label="Open a workspace and choose an agent to start a chat." hint={visibility} />
        </SettingsCard>
      </SettingsSection>
      <ChannelMembers hosted targetRevision={current.targetRevision} disabled={working} job={current.job} />
      </>
    );
  if (!current.configured)
    return (
      <>
        <SetupProgress step={1} theme={theme} />
        <Text style={textStyle}>Set up remote agents from your personal Mac or Linux host. Your signing key stays here. Only pair devices you control.</Text>
        {host.status === "ready" ? (
          <ConnectionForm key={host.revision} initial={host.values} disabled={!!disabled}
            save={draft => perform(async () => {
              if (!await host.save({ enabled: true, ...draft }, host.revision)) throw new Error("Cannot save host settings");
            }, "Could not save the connection. Check the settings on this host and try again.")} />
        ) : host.status === "loading" ? (
          <Text accessibilityLiveRegion="polite" style={textStyle}>Reading this host’s settings…</Text>
        ) : (
          <SettingsCard>
            <Text accessibilityRole="alert" style={textStyle}>Could not read this host’s settings. Reload them before connecting.</Text>
            <SettingsAction label="Try reading the settings again" actionLabel="Reload settings" disabled={disabled}
              onPress={() => perform(() => host.reload(), "Reload Ghost Kitchen Setup in Settings → Plugins.")} />
          </SettingsCard>
        )}
        {announce}
        {current.cleanupWarning && <Text accessibilityRole="alert" accessibilityLiveRegion="polite" style={textStyle}>{cliCleanupWarning}</Text>}
      </>
    );
  // Always offer repair, including when the CLI cannot read the identity.
  const bundleSection = release.binarySha256 && (
    <BundleLocation
      key={host.status === "ready" ? host.revision : host.status}
      initial={host.status === "ready" ? host.values.bundleDirectory : ""}
      disabled={disabled || host.status !== "ready"}
      save={bundleDirectory => perform(async () => {
        if (host.status !== "ready" || !await host.save({ ...host.values, bundleDirectory }, host.revision)) throw new Error("Cannot save bundle directory");
      }, "Cannot save the bundle directory.")}
    />
  );

  if (current.identity?.source === "unavailable")
    return (
      <>
        <Text accessibilityRole="alert" style={textStyle}>
          {current.identity.failure
            ? `Cannot read your Ghost Kitchen identity. ${identityFailureMessage(current.identity.failure)}`
            : "Cannot read your Ghost Kitchen identity. Check the key on this personal Paseo host."}
        </Text>
        <SettingsSection title="Recover Ghost Kitchen identity">
          <SettingsCard>
            <SettingsRow label="Check the identity key file permissions on this personal host, or repair the Setup bundle folder below." />
            <SettingsAction
              label="Check again after fixing permissions or the bundle folder"
              actionLabel="Try again"
              disabled={disabled}
              onPress={() => perform(() => refreshStatus(), "Cannot read Ghost Kitchen status.")}
            />
          </SettingsCard>
        </SettingsSection>
        {bundleSection}
        {announce}
      {current.cleanupWarning && <Text accessibilityRole="alert" accessibilityLiveRegion="polite" style={textStyle}>{cliCleanupWarning}</Text>}
      </>
    );

  if (!current.identity) {
    // Identity failures arrive as coded results; a thrown request is a
    // separate failure, so the two never share one message.
    const save = (key?: string) =>
      perform(async () => {
        let result;
        try {
          result = await saveIdentity(key ? { privateKey: key } : {});
        } finally {
          setPrivateKey("");
          setIdentityForm((previous) => previous + 1);
        }
        if (!result.saved) setFeedback({ message: identityFailureMessage(result.failure), error: true });
      }, identityRequestFailed);
    return (
      <>
      <SetupProgress step={2} theme={theme} />
      <SettingsSection title="Ghost Kitchen identity">
        <SettingsCard>
          {!importing ? <>
            <SettingsAction label="New to Ghost Kitchen" hint="Create a signing key on this personal host. Keep a private backup."
              actionLabel="Create identity" disabled={disabled} onPress={() => save()} />
            <SettingsAction label="Already use Ghost Kitchen?" hint="Keep your account and channel memberships."
              actionLabel="Use existing identity" disabled={disabled} onPress={() => setImporting(true)} />
          </> : <>
            <SettingsInput key={identityForm} label="Existing Ghost Kitchen private key"
              hint="Enter your hex or nsec key on this host only. Never send it to your operator."
              secureTextEntry disabled={disabled} onChangeText={setPrivateKey} />
            <SettingsAction label="Keep your existing account" actionLabel="Import identity"
              disabled={disabled || !privateKey.trim()} onPress={() => { if (privateKey.trim()) return save(privateKey.trim()); }} />
            <SettingsAction label="Clear the key and return to identity choices" actionLabel="Cancel import"
              disabled={disabled} onPress={() => { setPrivateKey(""); setFeedback(undefined); setImporting(false); }} />
          </>}
          {announce}
      {current.cleanupWarning && <Text accessibilityRole="alert" accessibilityLiveRegion="polite" style={textStyle}>{cliCleanupWarning}</Text>}
        </SettingsCard>
      </SettingsSection>
      {release.binarySha256 && <SettingsAction label="Trouble starting the CLI?"
        actionLabel={repair ? "Hide bundle location" : "Repair bundle location"}
        disabled={disabled} onPress={() => setRepair(value => !value)} />}
      {repair && bundleSection}
      </>
    );
  }

  const ownerPubkey = current.identity.pubkey;
  const approved = current.admission === "admitted";
  const gateway = current.gateway;
  const prepared = current.readyWorkspace;
  const ready = gateway?.admitted && current.gatewayState === "ready" && prepared &&
    current.channels.some(channel => channel.channel_id === prepared.channel) &&
    current.workspaces.some(item => item.channel === prepared.channel && item.slug === prepared.slug)
    ? prepared : null;
  const enrolled = !!gateway || current.gatewayState === "ready";
  const day2Ready = enrolled && current.gatewayState === "ready";
  const enrollmentUnknown = current.gatewayState === "unavailable";
  const showCredentials = (!enrolled && !enrollmentUnknown) || credentialsOpen || current.loginRunning || current.loginReady || (current.job?.phase === "running" && !!submittedSetupId);
  const signingKey = current.signingKey;
  const newProfile = current.profile?.stored === false;
  const missing = newProfile ? profileFields.filter(([key]) =>
    ["github_token", "git_name", "git_email", "op_token"].includes(key) && !credentials[key]?.trim()
  ).map(([, label]) => label) : [];
  const hasModelDraft = removeModels.length > 0 || disconnectChatgpt ||
    profileFields.some(([key]) => isModelField(key) && !!credentials[key]?.trim());
  const showModels = day2Ready
    ? modelOptions || current.loginReady || current.loginRunning || hasModelDraft
    : !newProfile || modelOptions || current.loginReady || current.loginRunning || hasModelDraft;
  const pairError = credentialPairError(credentials, current.profile?.stored === true);
  const useChatgptLogin = current.loginReady && confirmLoginDestination && !disconnectChatgpt;
  const preview = current.profile?.stored ? previewCredentials(current.profile, credentials, {
    removeModels, removeDaemonVia, removeDaemonGithub, disconnectChatgpt, useChatgptLogin, replaceSigningKey,
  }) : [];
  const changedCredentials = preview.filter(([, change]) => change !== "keep");
  const grantNow = gateway?.permissions ?? null;
  const permissionsChanged = hostedPermissions !== null && (grantNow === null ||
    hostedPermissions.length !== grantNow.length || !hostedPermissions.every(permission => grantNow.includes(permission)));
  // One draft, one save path: the label says what this press will really save.
  const saveLabel = !day2Ready ? "Run setup"
    : permissionsChanged ? (changedCredentials.length > 0 ? "Save credentials and permissions" : "Save permissions")
    : "Save credential changes";
  const daemonRestartNeeded = preview.some(([label, change]) =>
    change !== "keep" && ["Paseo GitHub read token", "Claude subscription token", "Codex workspace access token"].includes(label)
  );
  const renderCredential = ([key, label, secret]: typeof profileFields[number]) => {
    const config = key === "via_profile" || key === "paseo_via_profile";
    const removed = isModelField(key) && removeModels.includes(key);
    const daemonVia = key === "paseo_via_profile" || key === "paseo_op_token";
    const fieldDisabled = disabled || removed ||
      (key === "paseo_github_read_token" && removeDaemonGithub) ||
      (daemonVia && removeDaemonVia) ||
      (useChatgptLogin && (key === "openai_api_key" || key === "codex_access_token"));
    const presence = storedPresence(current.profile, key);
    const stored = `Stored status is ${presence === null ? "unavailable" : presence ? "configured" : "absent"}.`;
    const hint = [newProfile ? "" : stored, newProfile ? "" : "Blank keeps the stored value.",
      key === "codex_access_token" ? "A ChatGPT workspace admin issues this access token with Codex scope." :
      key === "openai_api_key" ? "Create this API key on the OpenAI Platform." : "",
    ].filter(Boolean).join(" ");
    const onChangeText = (value: string) => setCredentials(previous => ({ ...previous, [key]: value }));
    return <SettingsCard key={`${credentialForm}-${key}-${removed}-${daemonVia && removeDaemonVia}-${key === "paseo_github_read_token" && removeDaemonGithub}`}>
      {config ? <>
        <Text aria-hidden style={textStyle}>{label}</Text>
        <TextInput accessibilityLabel={label} value={credentials[key] ?? ""} multiline editable={!fieldDisabled} maxLength={16_384} autoCapitalize="none" autoCorrect={false} style={[textStyle, { minHeight: 96, width: "100%", textAlignVertical: "top" }]} onChangeText={onChangeText} />
        <SettingsRow label={`${hint} Paste TOML with providers, services and op:// references. ${key === "via_profile" ? "A new profile uses the built-in Sandbox configuration when this field is blank." : "Enter the dedicated vault token below with this TOML."}`} />
      </> : <SettingsInput label={label} hint={hint} initialValue={credentials[key] ?? ""} secureTextEntry={secret} disabled={fieldDisabled} onChangeText={onChangeText} />}
      {key === "github_token" && !newProfile && <SettingsRow label={`GitHub account: ${current.profile?.github_login ?? "unavailable"}`} />}
      {key === "paseo_github_read_token" && (presence || removeDaemonGithub) && <SettingsAction label={`${removeDaemonGithub ? "Remove" : "Keep"} the separate daemon GitHub read token`} actionLabel={removeDaemonGithub ? "Keep" : "Remove"} disabled={disabled} onPress={() => { setRemoveDaemonGithub(value => !value); onChangeText(""); }} />}
      {!newProfile && isModelField(key) && (presence || removed) && <SettingsAction label={`${removed ? "Remove" : "Keep"} stored ${label}`} actionLabel={removed ? "Keep" : "Remove"} disabled={disabled || !current.profile?.stored} onPress={() => { setRemoveModels(previous => removed ? previous.filter(item => item !== key) : [...previous, key]); onChangeText(""); }} />}
    </SettingsCard>;
  };
  const removedOwner = credentials.github_owner_token === "CLEAR" ? credentials.github_owner : undefined;
  const tokenOwners = current.profile?.github_token_owners ?? null;
  const ownerTokens = <SettingsCard key={`${credentialForm}-owner-tokens`}>
    <Text accessibilityRole="header" style={textStyle}>Tokens for other GitHub owners</Text>
    <SettingsRow label="Agents can use a separate fine-grained token for a user or organization. Each save adds, replaces or removes one owner’s token. Stored tokens are never shown." />
    {!newProfile && <SettingsRow label={`Owners with a stored token: ${tokenOwners === null ? "unavailable" : tokenOwners.join(", ") || "none"}`} />}
    {!newProfile && tokenOwners?.map(owner => <SettingsAction key={owner} label={`Stored token for ${owner}`} actionLabel="Remove" disabled={disabled || removedOwner === owner}
      onPress={() => setCredentials(previous => ({ ...previous, github_owner: owner, github_owner_token: "CLEAR" }))} />)}
    {removedOwner ?
      <SettingsAction label={`The token for ${removedOwner} will be removed`} actionLabel="Keep" disabled={disabled}
        onPress={() => setCredentials(({ github_owner, github_owner_token, ...rest }) => rest)} /> :
      <>
        <SettingsInput label="Token owner" hint="GitHub user or organization name." initialValue={credentials.github_owner ?? ""} disabled={disabled}
          onChangeText={value => setCredentials(previous => ({ ...previous, github_owner: value }))} />
        <SettingsInput label="Owner GitHub token" hint="Adds the token, or replaces the one stored for this owner." initialValue={credentials.github_owner_token ?? ""} secureTextEntry disabled={disabled}
          onChangeText={value => setCredentials(previous => ({ ...previous, github_owner_token: value }))} />
      </>}
  </SettingsCard>;
  const selectedChannel = current.channels.find(
    ({ channel_id }) => channel_id === channelId,
  );
  const matching = current.workspaces.filter(
    ({ channel }) => channel === channelId,
  );
  const plan = planNewWorkspace(workspaceName, sourceText, channelId, current.workspaces);
  const { creating, selected: selectedWorkspace } = chooseWorkspace(matching, workspaceSlug, plan);
  const startNewWorkspace = (channel: string) => {
    const name = current.channels.find(({ channel_id }) => channel_id === channel)?.name ?? "";
    setWorkspaceName(defaultWorkspaceName(name, current.workspaces));
    setSourceText("");
  };
  const hostedProvider = agentKey === "hosted";
  const selectedAgent = current.agents.find(
    ({ pubkey }) => pubkey === agentKey,
  );
  const readyAgent = ready?.agent;
  const prefix = handle.safeParse(namePrefix);

  const chatStep = firstChatStep({
    approved, enrolled, gatewayState: current.gatewayState, gatewayAdmitted: !!gateway?.admitted,
    catalogError: !!current.catalogError, channelCount: current.channels.length, agentCount: current.agents.length,
    hasWorkspaceOnVisibleChannel: current.workspaces.some(item => current.channels.some(channel => channel.channel_id === item.channel)),
    workspaceReady: !!ready,
  });
  const needsRefresh = approved && (current.gatewayState === "unavailable" || !!current.catalogError);
  const progress = !approved ? 3 : needsRefresh || current.gatewayState !== "ready" ? 4 : ready ? null : 5;
  const nextStep = !approved
    ? current.admission === "pending" ? "Check Ghost Kitchen access after your operator confirms admission."
      : current.admission === "unavailable" ? "Check your connection and try Ghost Kitchen access again."
      : "Send your public key and handle to your operator. Already approved? Check Ghost Kitchen access."
    : needsRefresh ? "Refresh Ghost Kitchen access and channels before changing setup."
    : current.gatewayState === "pending" ? "Edit enrollment and credentials below to check gateway admission or renew enrollment."
    : current.gatewayState !== "ready" && enrolled ? "Review your hosted daemon enrollment and credentials below."
    : current.gatewayState !== "ready" ? "Enter your agent credentials and choose Run setup."
    : chatStep?.label ?? "Choose Manage workspaces to prepare a channel for your first chat.";

  const accessControls = (
      <SettingsSection title="Ghost Kitchen access">
        <SettingsCard>
          <SettingsRow
            label={
              {
                unchecked:
                  "Your operator registers your owner public key and admits it to the relay.",
                pending:
                  "Waiting for your operator to admit this owner public key.",
                admitted: "Your owner key has relay access.",
                unavailable: "Could not check relay access.",
              }[current.admission]
            }
          />
          <SettingsAction
            label="Owner public key" hint="Share only this public key. Keep your signing key and pairing link private."
            actionLabel="Copy owner public key"
            disabled={disabled}
            onPress={() => copy(ownerPubkey, "Owner public key copied.")}
          />
          <SettingsAction
            label={approved ? "Reload enrollment and channels" : "Check after your operator confirms admission"}
            actionLabel={
              approved
                ? "Refresh Ghost Kitchen access and channels"
                : "Check Ghost Kitchen access"
            }
            disabled={disabled}
            onPress={() =>
              perform(async () => {
                try {
                  await check({});
                } catch (error) {
                  // The server's coded copy tells a CLI that cannot start
                  // apart from a relay that does not answer.
                  setFeedback({ message: codedMessage(error, "Cannot check Ghost Kitchen access. Check the CLI and relay connection, then retry."), error: true });
                }
              }, "Cannot check Ghost Kitchen access. Check the CLI and relay connection, then retry.")
            }
          />
        </SettingsCard>
      </SettingsSection>
  );
  const inlinePermissions = day2Ready && permissionPanel === "channels";
  const permissionsAndSave = (
    <>
      {((newProfile && !gateway) || day2Ready) && !permissionPanel && hostedPermissions === null ?
        <SettingsAction label="Hosted channel permissions"
          hint={day2Ready
            ? `Current grant: ${gateway?.permissions ? (gateway.permissions.map(gatewayPermissionLabel).join(", ") || "none") : "unknown"}. Optional: change what your hosted daemon can do while you’re offline.`
            : "Optional. Keep the current grant or choose what your hosted daemon can do while you’re offline."}
          actionLabel="Review permissions" disabled={disabled} onPress={() => setPermissionPanel("credentials")} /> :
        <HostedPermissions current={gateway?.permissions ?? null} chosen={hostedPermissions} onChange={setHostedPermissions} disabled={!!disabled} textStyle={textStyle}
          saveLabel={saveLabel} changed={permissionsChanged} pending={changedCredentials.map(([label, change]) => `${label} · ${change}`)} />}
      {!pairError && missing.length > 0 && <SettingsRow label="Still needed" hint={missing.join(", ")} />}
      {pairError && <Text accessibilityRole="alert" accessibilityLiveRegion="polite" style={textStyle}>{pairError}</Text>}
      <SettingsAction
        label={!day2Ready ? "Enroll the daemon or renew its Ghost Kitchen access"
          : permissionsChanged ? (changedCredentials.length > 0
            ? "Save the listed credential changes and the hosted channel permissions you chose"
            : "Save the hosted channel permissions you chose. Stored credentials stay as they are.")
          : "Save credential changes to your stored profile"}
        actionLabel={saveLabel}
        disabled={disabled || !!pairError || missing.length > 0}
        onPress={() => {
          if (disabled || pairError || missing.length > 0) return;
          return perform(async () => {
            const result = await startJob({
              targetRevision: current.targetRevision,
              operation: "setup",
              credentials,
              removeModels,
              removeDaemonVia,
              removeDaemonGithub,
              disconnectChatgpt,
              useChatgptLogin,
              confirmLoginDestination,
              loginId: current.loginId ?? undefined,
              update:
                update || removeModels.length > 0 || removeDaemonVia || removeDaemonGithub || disconnectChatgpt || confirmLoginDestination ||
                Object.values(credentials).some(value => !!value.trim()),
              replaceSigningKey,
              gatewayPermissions: hostedPermissions,
            });
            setSubmittedSetupId(result.setupId);
          }, "Cannot start setup. Check the entered fields and keep combined UTF-8 configuration and credentials under 32 KiB.");
        }}
      />
    </>
  );
  const hostedSetup = (
        <SettingsSection title={day2Ready ? "Credentials & API keys" : "Hosted daemon"}>
          {(enrolled || enrollmentUnknown) && <SettingsCard>
            <SettingsAction
              label={day2Ready ? "Rotate GitHub, 1Password, daemon read-only, or Developer profile API keys" : "Enrollment, renewal, and write-only credentials"}
              hint={day2Ready ? "Multi-account Claude, Codex, and Gemini subscriptions live in the Accounts section on this page." : undefined}
              actionLabel={credentialsOpen ? "Hide enrollment and credentials" : "Edit enrollment and credentials"}
              disabled={disabled || current.loginRunning || current.loginReady}
              onPress={() => setCredentialsOpen(value => !value)} />
          </SettingsCard>}
          {showCredentials && <SettingsCard>
            {!newProfile && <>
            <SettingsRow label={current.profile === null ? "Stored account credentials are unknown. Refresh Ghost Kitchen access to read them again." : current.profile.stored ? "A stored account profile exists. Blank fields keep their stored values." : "No account profile is stored yet."} />
            <SettingsSwitch
              label="Update stored credentials"
              hint="Blank fields keep their stored values."
              value={update}
              onValueChange={setUpdate}
              disabled={disabled}
            />
            <SettingsRow label={`Agent Git signing key: ${storedCredentialStatus(current.profile, "git_signing_key")}. Private key values are never shown.`} />
            <SettingsSwitch
              label="Replace the agents’ GitHub signing key"
              value={replaceSigningKey}
              onValueChange={setReplaceSigningKey}
              disabled={disabled}
            />
            </>}
            <Text accessibilityRole="header" style={textStyle}>Agent credentials</Text>
            <SettingsRow label={newProfile ? "Add four details for agents in your Sandbox. Model accounts can wait." : "Agents use these credentials inside your Sandbox."} />
            {[
              ["Create a fine-grained agent GitHub token for your organization. Select only the repositories your agents need. Give Contents and Pull requests read and write access. Add Workflows read and write access only if agents change workflow files.", "https://github.com/settings/personal-access-tokens/new"],
              ["Create an agent 1Password service account token with read access to Example Agents only. Ask an administrator if needed.", "https://developer.1password.com/docs/service-accounts/get-started/"],
              ["Register the copied public signing key on GitHub. Choose Signing Key.", "https://github.com/settings/ssh/new"],
            ].map(([label, url]) => <SettingsAction key={label} label={label} actionLabel="Copy provider page link" disabled={disabled} onPress={() => copy(url, "Provider page link copied. Open it in your browser.")} />)}
            {profileFields.filter(([key]) => !key.startsWith("paseo_") && !isModelField(key) && key !== "via_profile").map(renderCredential)}
            {ownerTokens}
            {newProfile && !sandboxConfig && !credentials.via_profile ?
              <SettingsAction label="Using the built-in Sandbox configuration" actionLabel="Customize Sandbox via"
                disabled={disabled} onPress={() => setSandboxConfig(true)} /> :
              profileFields.filter(([key]) => key === "via_profile").map(renderCredential)}
            {!readAccess ? <SettingsAction label="Optional GitHub and via access for the hosted daemon"
              actionLabel="Show read-only credentials" disabled={disabled} onPress={() => setReadAccess(true)} /> : <>
            <Text accessibilityRole="header" style={textStyle}>Optional daemon read access</Text>
            <SettingsRow label="The hosted Paseo daemon uses separate read-only credentials. Give its fine-grained GitHub token access only to the selected repositories, with read-only Contents and Pull requests permissions." />
            <SettingsAction label="Create a separate fine-grained Paseo GitHub read token" actionLabel="Copy provider page link" disabled={disabled} onPress={() => copy("https://github.com/settings/personal-access-tokens/new", "Provider page link copied. Open it in your browser.")} />
            {profileFields.filter(([key]) => key === "paseo_github_read_token").map(renderCredential)}
            <SettingsRow label="Daemon via access requires both the operator’s read-only TOML and a dedicated token for the daemon’s vault. Leave both blank to keep them, or clear them together." />
            <SettingsAction label="Read the daemon enrollment contract for the dedicated vault and approved read-only routes" actionLabel="Copy documentation link" disabled={disabled} onPress={() => copy("https://github.com/voltagecloud/ghost-kitchen/blob/main/voltage/images/paseo-daemon/README.md#daemon-enrollment-contract", "Documentation link copied. Open it in your browser.")} />
            {profileFields.filter(([key]) => key === "paseo_via_profile" || key === "paseo_op_token").map(renderCredential)}
            {(removeDaemonVia || current.profile?.paseo_via_profile || current.profile?.paseo_op_token) && <SettingsAction label={removeDaemonVia ? "Clear both stored Paseo via credentials" : "Keep both stored Paseo via credentials unless you enter a replacement pair"} actionLabel={removeDaemonVia ? "Keep" : "Clear"} disabled={disabled} onPress={() => { setRemoveDaemonVia(previous => !previous); setCredentials(previous => ({ ...previous, paseo_via_profile: "", paseo_op_token: "" })); }} />}
            </>}
            {usesSandboxVault(credentials) && <Text accessibilityRole="alert" accessibilityLiveRegion="polite" style={textStyle}>The Paseo via TOML references a Sandbox vault. Ask the operator for the daemon’s dedicated read-only vault and configuration.</Text>}
            {!showModels ? <SettingsAction
              label={day2Ready ? "Advanced · Developer profile API keys and fallback models" : "Optional model credentials"}
              hint={day2Ready
                ? "Use Routing & personas for model choices. Ready accounts need no new credentials. Only edit these keys for Developer profile routing."
                : "Connect a subscription or API key now or add one later."}
              actionLabel={day2Ready ? "Edit API keys & model credentials" : "Add model credentials"} disabled={disabled} onPress={() => setModelOptions(true)} /> : <>
            <Text accessibilityRole="header" style={textStyle}>Optional model credentials</Text>
            {enrolled && <SettingsRow label="Developer profile fallback: agents only use these API keys or tokens when Automatic routing is set to Developer profile. Use the Accounts section on this page for multi-account Claude, Codex, or Gemini subscriptions." />}
            <SettingsRow label="You can finish setup without model credentials and add them later. Choose a Claude subscription token or an Anthropic API key. For OpenAI, choose a Codex workspace access token, an OpenAI Platform API key, or ChatGPT device sign-in. Switching replaces the previous credential for that provider." />
            <SettingsRow label="Get a Claude subscription token through Claude Code’s setup-token action on a trusted host. For browser-only setup, use an Anthropic API key." />
            {[
              ["Get a Codex workspace access token from a ChatGPT workspace admin with Codex scope", "https://chatgpt.com/admin/access-tokens"],
              ["Create an Anthropic API key", "https://console.anthropic.com/settings/keys"],
              ["Create an OpenAI Platform API key", "https://platform.openai.com/api-keys"],
              ["Create an OpenRouter API key", "https://openrouter.ai/keys"],
            ].map(([label, url]) => <SettingsAction key={label} label={label} actionLabel="Copy provider page link" disabled={disabled} onPress={() => copy(url, "Provider page link copied. Open it in your browser.")} />)}
            {profileFields.filter(([key]) => isModelField(key)).map(renderCredential)}
            <SettingsAction label="ChatGPT device sign-in for your remote agents and hosted personal assistant" actionLabel="Sign in with ChatGPT" disabled={disabled || !current.loginAvailable} onPress={() => perform(async () => { setConfirmedLoginId(null); await startJob({ targetRevision: current.targetRevision, operation: "login" }); }, "Cannot start dedicated ChatGPT sign-in. Check the approved staging connection and matching private bundle.")} />
            {!current.loginAvailable && <SettingsRow label="Device sign-in requires the matching private bundle with its pinned Codex helper and the approved Voltage staging connection. You can use an API key or subscription token instead." />}
            {current.loginRunning && <SettingsAction label="Cancel this dedicated sign-in without enrolling anything" actionLabel="Cancel sign-in" disabled={stale} onPress={() => perform(async () => { await cancelSignIn({ targetRevision: current.targetRevision, loginId: current.loginId ?? undefined }); }, "Cannot cancel sign-in.")} />}
            {current.loginReady && <>
              <SettingsSwitch label={`Enroll this dedicated ChatGPT login with manager ${chatgptTarget.manager} over ${chatgptTarget.relay}`} hint="Its login cache, including refresh token, is encrypted only to this staging manager when you choose Run setup. It replaces the OpenAI Platform API key or Codex workspace access token." value={confirmLoginDestination} onValueChange={value => setConfirmedLoginId(value ? current.loginId : null)} disabled={disabled || disconnectChatgpt} />
              <SettingsAction label="Discard this pending local login without enrolling it" actionLabel="Discard sign-in" disabled={disabled} onPress={() => perform(async () => { await cancelSignIn({ targetRevision: current.targetRevision, loginId: current.loginId ?? undefined }); setConfirmedLoginId(null); }, "Cannot discard the pending login.")} />
            </>}
            {!newProfile && (disconnectChatgpt || current.profile?.codex_login) && <SettingsAction label={`Stored ChatGPT device sign-in is ${storedCredentialStatus(current.profile, "codex_login")}`} actionLabel={disconnectChatgpt ? "Keep sign-in" : "Disconnect"} disabled={disabled || current.profile?.codex_login !== true} onPress={() => setDisconnectChatgpt(previous => !previous)} />}
            </>}
            {preview.length > 0 && <SettingsCard>
              <Text accessibilityRole="header" style={textStyle}>Credential change preview</Text>
              <SettingsRow label={`${preview.length - changedCredentials.length} fields unchanged`} />
              {changedCredentials.map(([label, change]) => <SettingsRow key={label} label={`${label} · ${change}`} />)}
              <SettingsRow label="Owner identity, gateway pairing, and channel state are kept." />
              {changedCredentials.length > 0 && <SettingsRow label="Agent credential changes take effect in new Sandbox sessions. Ask the operator to restart the daemon after changes to its GitHub read token, Claude subscription token, or Codex workspace access token. Mounted daemon via credentials refresh automatically." />}
              {daemonRestartNeeded && <Text accessibilityRole="alert" style={textStyle}>Daemon restart required after saving: ask the operator to restart your hosted daemon for these changes to take effect.</Text>}
            </SettingsCard>}
            {inlinePermissions ?
              <SettingsAction label="Permissions and save controls are under Channels and agents"
                actionLabel="Review permissions here" onPress={() => setPermissionPanel("credentials")} />
              : permissionsAndSave}
          </SettingsCard>}
          <SettingsCard>
            {gateway && (
              <SettingsAction
                label={
                  gateway.admitted
                    ? "Gateway public key for channel admins"
                    : "Send the gateway public key to the relay operator"
                }
                actionLabel="Copy gateway public key"
                disabled={disabled}
                onPress={() =>
                  copy(gateway.pubkey, "Gateway public key copied.")
                }
              />
            )}
            {current.gatewayState !== "unchecked" && (
              <SettingsRow label={{
                absent: "No hosted daemon is enrolled for this owner key yet. Run setup above to enroll it.",
                pending: "Your hosted daemon is enrolled, but its gateway is not admitted to the relay or its access grant is not active. Ask your operator to admit it, or Run setup to renew access.",
                ready: "Your hosted daemon is enrolled and its gateway is active. Use Pair your hosted daemon to get the pairing link or QR code.",
                unavailable: "Could not read your hosted daemon's enrollment from the Sandbox manager or the relay. Refresh Ghost Kitchen access and channels to retry.",
              }[current.gatewayState]} />
            )}
          </SettingsCard>
        </SettingsSection>
  );
  return (
    <>
      {progress && <SetupProgress theme={theme} step={progress} />}
      <SettingsSection title="Ghost Kitchen status">
        <SettingsCard>
          {chatStep?.action && !needsRefresh && chatStep.action.open !== "access"
            ? <SettingsAction label={nextStep} hint={chatStep.hint} actionLabel={chatStep.action.label} disabled={disabled}
                onPress={() => chatStep.action?.open === "workspaces" ? setWorkspaceTools(true) : setPeopleTools(true)} />
            : <SettingsRow label={nextStep} hint={chatStep?.hint ?? (current.gatewayState === "ready" ? "Enrolled · gateway ready" : "Personal host")} />}
          {ready && !needsRefresh && <SettingsRow label={`On the hosted daemon, open ${ready.directory} and choose ${ready.agent?.name || "an agent in this channel"}.`} hint={visibility} />}
          {signingKey && <SettingsAction label="Add this public key to GitHub as a signing key"
            actionLabel="Copy GitHub signing key" disabled={disabled}
            onPress={() => copy(signingKey, "GitHub signing key copied.")} />}
          {current.catalogError && <SettingsRow label="Channel status needs attention" error="Refresh Ghost Kitchen access and channels to try again." />}
        </SettingsCard>
      </SettingsSection>
      {announce}
      {current.cleanupWarning && <Text accessibilityRole="alert" accessibilityLiveRegion="polite" style={textStyle}>{cliCleanupWarning}</Text>}
      {current.job && <Text accessibilityRole={current.job.phase === "error" ? "alert" : undefined}
        accessibilityLiveRegion="polite" style={textStyle}>{current.job.message}</Text>}
      {approved && <InvitedTeams key={`invited-${current.targetRevision}`} targetRevision={current.targetRevision} disabled={!!disabled} />}
      <WorkspaceRequestInbox key={current.targetRevision} embedded ready={current.gatewayState === "ready" && !disabled} />
      {(!approved || needsRefresh) && accessControls}
      {approved && !enrolled && hostedSetup}
      {approved && gateway?.admitted && <SettingsSection title="Pair your hosted daemon">
        <SettingsCard>
          <SettingsAction
            label="Show a QR code of the private pairing link to scan with your phone"
            actionLabel={pairingQr ? "Hide pairing QR code" : "Show pairing QR code"}
            disabled={disabled}
            onPress={() =>
              pairingQr ? setPairingQr(null) : perform(async () => {
                const { qr } = await readPairing({ targetRevision: current.targetRevision });
                setPairingQr(qr);
              }, "Cannot show the pairing QR code. Refresh Ghost Kitchen access and try again.")
            }
          />
          {!stale && pairingQr && <PairingQr rows={pairingQr} />}
          <SettingsAction
            label="In Paseo, add your hosted daemon with this private link"
            actionLabel="Copy pairing link"
            disabled={disabled}
            onPress={() =>
              perform(async () => {
                const { link } = await readPairing({ targetRevision: current.targetRevision });
                if (!active.current) return;
                await copyText(link);
                setFeedback({
                  message:
                    "Pairing link copied. Paste it when adding a host in Paseo.",
                });
              }, "Cannot copy the pairing link. Confirm setup finished and try again.")
            }
          />
        </SettingsCard>
      </SettingsSection>}
      {approved && enrolled && <SettingsSection title="Workspace tools">
        <SettingsCard>
          <SettingsAction label="Create, prepare, or edit workspaces"
            hint={day2Ready && current.channels.length === 0 ? "Deploy a starter team under Channels and agents first, or ask to join a channel." : undefined}
            actionLabel={workspaceTools ? "Hide workspace tools" : "Manage workspaces"}
            onPress={() => setWorkspaceTools(value => !value)} />
        </SettingsCard>
      </SettingsSection>}
      {workspaceTools && <>
      {approved && gateway?.admitted && (
        <>
          <SettingsSection title={enrolled ? "Prepare a workspace" : "First workspace"}>
            <SettingsCard>
              {current.channels.length === 0 ? (
                <SettingsRow label="Deploy a starter team under Channels and agents to create your private team channel, or ask a channel admin to add your owner key to an existing channel with posting access. Then refresh Ghost Kitchen access." />
              ) : (
                <SettingsSelect
                  label="Existing team channel"
                  value={channelId}
                  disabled={disabled}
                  onValueChange={(value) => {
                    setChannel(value);
                    setWorkspace("");
                    startNewWorkspace(value);
                  }}
                  options={[
                    { label: "Choose a channel", value: "" },
                    ...current.channels.map(({ channel_id, name }) => ({
                      label:
                        current.channels.filter((entry) => entry.name === name)
                          .length > 1
                          ? `${name} (${channel_id})`
                          : name || channel_id,
                      value: channel_id,
                    })),
                  ]}
                />
              )}
              {matching.length > 0 && (
                <SettingsSelect
                  label="Workspace for this channel"
                  value={creating ? newWorkspace : (selectedWorkspace?.slug ?? "")}
                  onValueChange={(value) => {
                    setWorkspace(value);
                    if (value === newWorkspace) startNewWorkspace(channelId);
                  }}
                  disabled={disabled}
                  options={[
                    ...matching.map(({ slug, directory }) => ({
                      label: directory,
                      value: slug,
                    })),
                    { label: "New workspace…", value: newWorkspace },
                  ]}
                />
              )}
              {selectedChannel && creating && (
                <NewWorkspaceFields
                  formKey={`${current.targetRevision}-${channelId}`}
                  initialName={workspaceName}
                  plan={plan}
                  sourceText={sourceText}
                  disabled={disabled}
                  textStyle={textStyle}
                  onName={setWorkspaceName}
                  onSources={setSourceText}
                />
              )}
              <SettingsSelect
                label="Remote agent"
                value={
                  hostedProvider ? "hosted" : (selectedAgent?.pubkey ?? "")
                }
                disabled={disabled}
                onValueChange={setAgent}
                options={[
                  { label: "Choose an agent", value: "" },
                  {
                    label: "Use a provider already in this channel",
                    value: "hosted",
                  },
                  ...current.agents.map(({ pubkey, name }) => ({
                    label: current.agents.some(other => other.name === name && other.pubkey !== pubkey) ? `${name} (${pubkey.slice(0, 8)})` : name,
                    value: pubkey,
                  })),
                ]}
              />
              {selectedAgent && (
                <SettingsAction
                  label="Agent public key for channel admins"
                  actionLabel="Copy agent public key"
                  disabled={disabled}
                  onPress={() =>
                    copy(selectedAgent.pubkey, "Agent public key copied.")
                  }
                />
              )}
              <SettingsRow label={visibility} />
              {selectedAgent && (
                <SettingsSwitch
                  label="Share the selected agent with this channel"
                  value={shareWorkspaceAgent}
                  hint={shareWorkspaceAgent ? sharedMeaning : privateMeaning}
                  disabled={disabled}
                  onValueChange={setShareWorkspaceAgent}
                />
              )}
              <SettingsAction
                label={
                  selectedWorkspace
                    ? `Reuse ${selectedWorkspace.directory}`
                    : plan.slug
                      ? `Create ${plan.slug} for the selected channel`
                      : "Create a workspace for the selected channel"
                }
                hint="Adds the gateway and selected agent to the channel if needed. The workspace name, channel UUID and source repository names are readable by community members."
                actionLabel="Prepare workspace"
                disabled={
                  disabled ||
                  !selectedChannel ||
                  (!selectedAgent && !hostedProvider) ||
                  (!selectedWorkspace && (!plan.slug || !!plan.refusal))
                }
                onPress={() =>
                  perform(async () => {
                    await startJob({
                      targetRevision: current.targetRevision,
                      operation: "workspace",
                      channel: channelId,
                      agent: selectedAgent?.pubkey,
                      shareAgent: !!selectedAgent && shareWorkspaceAgent,
                      ...(selectedWorkspace
                        ? { slug: selectedWorkspace.slug }
                        : { name: workspaceName.trim(), sources: plan.sources }),
                    });
                    // Keep the form until the job lists the new workspace, then offer it.
                    if (!selectedWorkspace && plan.slug) setWorkspace(plan.slug);
                  }, "Cannot start workspace preparation. Refresh Ghost Kitchen access and try again.")
                }
              />
              {ready && (
                <>
                  <SettingsRow
                    label={`On your hosted daemon, open ${ready.directory}, start a session with ${readyAgent?.name ?? "a provider whose agent already has posting access"}, and send a prompt.`}
                  />
                  {readyAgent && !ready.shared && (
                    <SettingsAction
                      label={`Optional teammate access for ${readyAgent.name}`}
                      actionLabel="Allow teammates to invoke this agent"
                      hint="Current members of this workspace’s channel can invoke this agent and its configured tools."
                      disabled={
                        disabled ||
                        ready.channel !== channelId ||
                        readyAgent.pubkey !== selectedAgent?.pubkey ||
                        (!!selectedWorkspace &&
                          ready.slug !== selectedWorkspace.slug)
                      }
                      onPress={() =>
                        perform(async () => {
                          await startJob({
                      targetRevision: current.targetRevision,
                            operation: "share",
                            channel: ready.channel,
                            slug: ready.slug,
                            agent: readyAgent.pubkey,
                          });
                        }, "Cannot enable teammate access. Prepare the workspace and try again.")
                      }
                    />
                  )}
                </>
              )}
            </SettingsCard>
          </SettingsSection>
          <TeamChannel
            channels={current.channels}
            workspaces={current.workspaces}
            disabled={!!disabled}
            onSetUp={(channel, workspaceName) => setTeamRequest((previous) => ({ channel, workspaceName, serial: (previous?.serial ?? 0) + 1 }))}
          />
          <NewWorkspace targetRevision={current.targetRevision} disabled={!!disabled} job={current.job} workspaces={current.workspaces} textStyle={textStyle} request={teamRequest} />
        </>
      )}
      {approved && <Workspaces targetRevision={current.targetRevision} disabled={!!disabled} job={current.job} channels={current.channels} textStyle={textStyle} />}
      </>}
      {approved && enrolled && <SettingsSection title="Channels and agents">
        <SettingsCard>
          <SettingsAction label="Add one agent, manage channel access, or deploy or import a team"
            actionLabel={peopleTools ? "Hide channel and agent tools" : "Manage channels and agents"}
            onPress={() => setPeopleTools(value => !value)} />
          {day2Ready && <SettingsAction label="Review what your hosted daemon can do for you while you’re offline"
            hint={`Current grant: ${grantNow ? (grantNow.map(gatewayPermissionLabel).join(", ") || "none") : "unknown"}. Review changes here before saving. Nothing changes until you save.`}
            actionLabel={inlinePermissions ? "Hide permissions" : "Review permissions"} disabled={disabled}
            onPress={() => setPermissionPanel(inlinePermissions ? null : "channels")} />}
          {inlinePermissions && permissionsAndSave}
        </SettingsCard>
      </SettingsSection>}
      {peopleTools && <>
      {approved && <Agents targetRevision={current.targetRevision} disabled={!!disabled} job={current.job} channels={current.channels} canAdd={!!gateway?.admitted} textStyle={textStyle} />}
      {approved && <ChannelAgents targetRevision={current.targetRevision} disabled={!!disabled} job={current.job} />}
      {approved && <RegisteredSettingsEditor snapshot={accountSnapshot?.targetRevision === current.targetRevision ? accountSnapshot.store : undefined} levelUpdate={levelUpdate} orderVersions={orderVersions} onAssigned={refreshAssignments} key={current.targetRevision} targetRevision={current.targetRevision} disabled={!!disabled} theme={theme} />}
      {approved && <AgentSettingsEditor targetRevision={current.targetRevision} agents={current.agents} disabled={!!disabled} job={current.job} theme={theme} />}
      {approved && <ChannelMembers targetRevision={current.targetRevision} disabled={!!disabled} job={current.job} workspaces={current.workspaces} />}
      {approved && gateway?.admitted && (
        <>
          <SettingsSection title="Starter team and import">
            <SettingsCard>
              <SettingsInput
                label="Developer handle"
                hint="Enter your developer handle to enable Deploy starter team. Use the same handle and host to resume an import."
                placeholder="Your GitHub handle"
                disabled={disabled}
                onChangeText={setNamePrefix}
              />
              <SettingsSelect<"codex" | "claude">
                label="Starter team runtime"
                value={runtime}
                onValueChange={setRuntime}
                disabled={disabled}
                options={[
                  { label: "Codex", value: "codex" },
                  { label: "Claude", value: "claude" },
                ]}
              />
              <SettingsRow label={visibility} />
              <SettingsSwitch label="Add to all my channels" hint="New agents also join active streams and forums where you can post. Turn off to use only the team channel." value={!firstChannelOnly} disabled={disabled} onValueChange={value => setFirstChannelOnly(!value)} />
              <SettingsSwitch
                label="Share the team in the channels it joins"
                value={shareTeam}
                hint={shareTeam ? sharedMeaning : privateMeaning}
                onValueChange={setShareTeam}
                disabled={disabled}
              />
              <SettingsAction
                label="Deploy the seven engineering starter roles"
                actionLabel="Deploy starter team"
                disabled={disabled || !prefix.success}
                onPress={() =>
                  perform(async () => {
                    if (prefix.success)
                      await startJob({
                      targetRevision: current.targetRevision,
                        operation: "starter",
                        handle: prefix.data,
                        runtime,
                        share: shareTeam,
                        ...(firstChannelOnly ? { firstChannelOnly: true } : {}),
                      });
                  }, "Cannot start the starter team. Check your developer handle and try again.")
                }
              />
              <SettingsSwitch
                label="Import a custom team snapshot"
                value={customImport}
                onValueChange={setCustomImport}
                disabled={disabled}
              />
              {customImport && (
                <>
                  <SettingsRow label="Custom team snapshot">
                    <TextInput
                      accessibilityLabel="Custom snapshot JSON"
                      value={snapshot}
                      style={[
                        textStyle,
                        {
                          minHeight: 96,
                          width: "100%",
                          textAlignVertical: "top",
                        },
                      ]}
                      multiline
                      editable={!disabled}
                      autoCapitalize="none"
                      autoCorrect={false}
                      maxLength={4 * 1024 * 1024}
                      onChangeText={setSnapshot}
                    />
                  </SettingsRow>
                  <SettingsAction
                    label="Use the developer handle above as an optional name prefix"
                    actionLabel="Import custom team"
                    disabled={
                      disabled ||
                      !snapshot.trim() ||
                      (!!namePrefix.trim() && !prefix.success)
                    }
                    onPress={() =>
                      perform(async () => {
                        await startJob({
                          targetRevision: current.targetRevision,
                          operation: "import",
                          snapshot,
                          namePrefix: prefix.data,
                          share: shareTeam,
                          ...(firstChannelOnly ? { firstChannelOnly: true } : {}),
                        });
                      }, "Cannot start the import. Check the snapshot and try again.")
                    }
                  />
                </>
              )}
            </SettingsCard>
          </SettingsSection>
        </>
      )}
      </>}
      {approved && enrolled && <HostedWorkAccounts theme={theme} onSnapshot={setAccountSnapshot} onAccountsChanged={refreshAssignments} key={`accounts-${current.targetRevision}`} targetRevision={current.targetRevision} disabled={!!disabled}>
        {(store, update) => <AutomaticRouting refreshRevision={routingRevision} snapshot={store} onRead={update} onModeChanged={refreshOrder}
            onLevelSaved={(worker, previousRevision) => setLevelUpdate({ targetRevision: current.targetRevision, worker, previousRevision })} targetRevision={current.targetRevision} disabled={!!disabled} />}
      </HostedWorkAccounts>}
      {approved && enrolled && hostedSetup}
      <SettingsSection title="Maintenance">
        <SettingsCard>
          <SettingsAction label="Bundle updates, connection details, and access refresh"
            actionLabel={maintenance ? "Hide maintenance" : "Open maintenance"}
            disabled={maintenance && (disabled || current.loginRunning || current.loginReady)}
            onPress={() => setMaintenance(value => !value)} />
        </SettingsCard>
      </SettingsSection>
      {maintenance && <>
        <BundleUpdates />
        <SettingsSection title="Connection details">
          <SettingsCard>
            {current.connection && <>
              <SettingsRow label="Ghost Kitchen relay URL" hint={current.connection.relay} />
              <SettingsRow label="Sandbox manager public key" hint={current.connection.manager} />
            </>}
          </SettingsCard>
        </SettingsSection>
        {bundleSection}
        {approved && !needsRefresh && accessControls}
      </>}
    </>
  );
}

const permissionHints: Record<GatewayPermission, string> = {
  "channel-create": "Create a private channel that you own, and its workspace. The hosted daemon joins it and your agents are enrolled.",
  "channel-members": "See who is in your channels and who can be added. Add community members as regular members, subject to their channel-add setting, and remove regular members, within your role in each channel.",
  "channel-admins": "Optional. Promote members to admin and demote admins, within your role in each channel.",
};

const permissionCan: Record<GatewayPermission, string> = {
  "channel-create": "create private channels you own",
  "channel-members": "see and change who is in your channels, within your role",
  "channel-admins": "promote and demote admins, within your role",
};

/**
 * What the next grant delegates to the hosted daemon. The switches start
 * from the current grant; leaving them untouched keeps it on renewal.
 */
function HostedPermissions({ current, chosen, onChange, disabled, textStyle, saveLabel, changed, pending }: {
  current: GatewayPermission[] | null;
  chosen: GatewayPermission[] | null;
  onChange: (next: GatewayPermission[]) => void;
  disabled: boolean;
  textStyle: object;
  saveLabel: string;
  changed: boolean;
  pending: string[];
}) {
  const shown = chosen ?? current ?? [];
  const names = (list: GatewayPermission[]) => list.map(gatewayPermissionLabel).join(", ") || "none";
  const now = current === null ? "unknown" : names(current);
  const listCan = (list: GatewayPermission[]) => list.map(value => permissionCan[value]).join("; ");
  // Current abilities come from the saved grant alone: unknown is not empty.
  const can = current === null
    ? "Unknown: the current grant could not be read, so Setup cannot say what it can do"
    : current.length ? `Right now it can ${listCan(current)}` : "Right now it has none of these three channel permissions";
  const proposed = chosen !== null && changed
    ? ` After saving it ${chosen.length ? `could ${listCan(chosen)}` : "would have none of these three channel permissions"}.`
    : "";
  return (
    <>
      <Text accessibilityRole="header" style={textStyle}>Hosted channel permissions</Text>
      <SettingsRow
        label="Let your hosted Paseo daemon act for you while this host is offline. The relay checks each request against this grant."
        hint={`Current grant: ${now}. ${chosen === null ? `${saveLabel} keeps it unless you change a switch.` : `${saveLabel} replaces it with the switches below.`}`}
      />
      {gatewayPermissions.map(([value, label]) => (
        <SettingsSwitch
          key={value}
          label={label}
          hint={permissionHints[value]}
          value={shown.includes(value)}
          onValueChange={(on) => onChange(on ? [...new Set([...shown, value])] : shown.filter((permission) => permission !== value))}
          disabled={disabled}
        />
      ))}
      <SettingsRow label="What your hosted assistant can do" hint={`${can}.${proposed} Turning every switch off only removes these three channel permissions: delegation stays active and your agents’ prompts are unchanged. Ownership, agent sharing and gateways are never delegated.`} />
      <SettingsRow label="What changes on save"
        hint={chosen === null || !changed
          ? `Nothing about channel permissions. The current grant (${now}) stays as it is.`
          : `The grant changes from ${now} to ${names(chosen)}.`} />
      {chosen !== null && current === null && <SettingsRow label="Your current grant could not be read."
        error="Saving replaces it with exactly the switches above. Refresh Ghost Kitchen access to check the saved grant. Refresh keeps your draft. Turn on every permission you want to keep before saving." />}
      {pending.length > 0 && <SettingsRow label="Also saving" hint={pending.join("; ")} />}
      <SettingsRow label="Where to change access later"
        hint="Ghost Kitchen Setup → Channels and agents → Review permissions. Who is in a channel, who is an admin and who can invoke an agent are set under People in channels and Agents in channels." />
    </>
  );
}
