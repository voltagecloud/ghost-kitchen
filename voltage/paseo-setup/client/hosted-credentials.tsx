import { useEffect, useState } from "react";
import { Text, View } from "react-native";
import { useRpc, type PluginSurfaceProps } from "@getpaseo/plugin/client";
import { SettingsAction, SettingsCard, SettingsInput, SettingsRow, SettingsSection, TextInput } from "@getpaseo/plugin/client/ui";
import { gatewayPermissionLabel } from "../shared/contracts";
import {
  hostedCredentialsStatus, hostedSetCredentials, type HostedCredentialsState,
} from "../shared/hosted-accounts";
import { Announce, message, useOnce, type Notice } from "./hosted-accounts";

function presenceLabel(value: boolean | null | undefined): string {
  if (value === true) return "Configured";
  if (value === false) return "Not set";
  return "Unavailable";
}

function formatDate(unixSeconds: number): string {
  return new Date(unixSeconds * 1000).toISOString().slice(0, 10);
}

/**
 * Hosted Setup Section 1: Credentials & identity.
 * Shows owner delegation status (with Check again) and write-only daemon
 * credential controls (`github_read_token`, `via_profile` + `op_token`) via
 * gateway-allowed `set_credentials`. Presence/status only; never displays any
 * secret value and never touches the owner-signed worker profile.
 */
export function HostedCredentials({ targetRevision, disabled, theme }: {
  targetRevision: string; disabled: boolean; theme?: PluginSurfaceProps["theme"];
}) {
  const readStatus = useRpc(hostedCredentialsStatus);
  const saveCredentials = useRpc(hostedSetCredentials);
  const [state, setState] = useState<HostedCredentialsState | null>(null);
  const [editing, setEditing] = useState(false);
  const [owner, setOwner] = useState("");
  const [gitToken, setGitToken] = useState("");
  const [viaProfile, setViaProfile] = useState("");
  const [opToken, setOpToken] = useState("");
  const [gitKey, setGitKey] = useState(0);
  const [viaKey, setViaKey] = useState(0);
  const [notice, setNotice] = useState<Notice>(null);
  const { busy, perform, active } = useOnce();

  const load = () => perform(async () => {
    const next = await readStatus({ targetRevision });
    if (active.current) { setState(next); setNotice(null); }
  }, error => setNotice({ message: message(error, "Could not check daemon credentials and delegation."), error: true }));

  useEffect(() => { if (!state && !disabled) void load(); }, [disabled]);

  const locked = busy || disabled;
  const profile = state?.profile ?? null;
  const delegation = state?.delegation ?? null;
  const textStyle = { color: theme?.colors.foreground };

  const applyPresence = (presence: { github_owners?: string[]; github_read_token: boolean; via_profile: boolean; op_token: boolean }) => {
    setState(current => current ? {
      ...current,
      profile: current.profile ? {
        ...current.profile,
        paseo_github_owners: presence.github_owners ?? [],
        paseo_github_read_token: presence.github_read_token,
        paseo_via_profile: presence.via_profile,
        paseo_op_token: presence.op_token,
      } : current.profile,
    } : current);
  };

  const scope = owner.trim() ? { github_owner: owner.trim().toLowerCase() } : {};
  const invalidOwner = !!owner.trim() && !/^[a-zA-Z0-9][a-zA-Z0-9-]{0,38}$/.test(owner.trim());
  const trimmedGit = gitToken.trim();
  const gitValid = !invalidOwner && /^github_pat_[A-Za-z0-9_]{1,4085}$/.test(trimmedGit);
  const trimmedVia = viaProfile.trim();
  const trimmedOp = opToken.trim();
  const viaReady = !!trimmedVia && !!trimmedOp;
  const viaPartial = (!!trimmedVia) !== (!!trimmedOp);

  const delegationLabel = delegation === null
    ? "Owner delegation: unavailable"
    : delegation.active
      ? `Owner delegation: active${delegation.expires_at ? ` until ${formatDate(delegation.expires_at)}` : ""}`
      : "Owner delegation: inactive or expired";
  const delegationHint = delegation === null
    ? "Select Check again to read this daemon's delegation from the relay."
    : delegation.active
      ? `Delegated permissions: ${delegation.permissions.length ? delegation.permissions.map(gatewayPermissionLabel).join(", ") : "none"}. Renew from your personal host before expiry.`
      : "Renew your hosted daemon grant from Ghost Kitchen Setup on your personal host.";

  return <SettingsSection title="Credentials & identity">
    <SettingsCard>
      <SettingsRow label={delegationLabel} hint={delegationHint} />
      {profile?.github_login && <SettingsRow label={`Enrolled GitHub account: ${profile.github_login}`}
        hint="Daemon GitHub read tokens must belong to this GitHub account." />}
      <SettingsRow label={`Daemon GitHub owners: ${profile?.paseo_github_owners?.join(", ") || (profile?.paseo_github_owners ? "none" : "unavailable")}`} />
      <SettingsRow label={`Daemon GitHub read token: ${presenceLabel(profile?.paseo_github_read_token)}`}
        hint="Write-only. Updates only your hosted Paseo daemon; your worker profile stays on your personal host." />
      <SettingsRow label={`Daemon Via credentials: ${presenceLabel(
        profile?.paseo_via_profile === true && profile?.paseo_op_token === true ? true
          : profile?.paseo_via_profile === false && profile?.paseo_op_token === false ? false : null,
      )}`}
        hint="Dedicated read-only Via TOML configuration and vault token for your hosted Paseo daemon." />
      <SettingsAction label="Check owner delegation and daemon credential status." actionLabel="Check again"
        disabled={locked} onPress={() => void load()} />
      <SettingsAction label="Replace or clear hosted daemon credentials (write-only)."
        actionLabel={editing ? "Hide daemon credentials" : "Update daemon credentials"}
        disabled={locked} onPress={() => setEditing(v => !v)} />
    </SettingsCard>
    {editing && <SettingsCard>
      <SettingsInput label="Daemon GitHub owner" initialValue={owner} disabled={locked}
        hint="Enter an organization or user to save or clear just that owner. Blank targets the default for unmatched repositories."
        error={invalidOwner ? "Enter a GitHub owner name." : undefined} onChangeText={(value: string) => {
          setOwner(value);
          setGitToken("");
          setGitKey(key => key + 1);
        }} />
      <SettingsInput key={`git-${gitKey}`} label="Daemon GitHub read token" initialValue="" secureTextEntry disabled={locked}
        hint="Fine-grained read-only token (github_pat_...) belonging to your enrolled GitHub login."
        error={trimmedGit && !gitValid ? "Enter a fine-grained GitHub token starting with github_pat_." : undefined}
        onChangeText={setGitToken} />
      <SettingsAction label="Replace the hosted daemon's GitHub read token." actionLabel="Save GitHub read token"
        disabled={locked || !gitValid}
        onPress={() => {
          if (locked || !gitValid) return;
          const token = trimmedGit;
          setGitToken(""); setGitKey(v => v + 1);
          void perform(async () => {
            const result = await saveCredentials({ targetRevision, ...scope, github_read_token: token });
            if (!active.current) return;
            applyPresence(result.credential_presence);
            setNotice({ message: "Daemon GitHub read token saved.", error: false });
          }, error => setNotice({ message: message(error, "Could not save the daemon GitHub read token."), error: true }));
        }} />
      <SettingsAction label="Clear the hosted daemon's GitHub read token." actionLabel="Clear GitHub read token"
        disabled={locked || invalidOwner}
        onPress={() => void perform(async () => {
          setGitToken(""); setGitKey(v => v + 1);
          const result = await saveCredentials({ targetRevision, ...scope, github_read_token: null });
          if (!active.current) return;
          applyPresence(result.credential_presence);
          setNotice({ message: "Daemon GitHub read token cleared.", error: false });
        }, error => setNotice({ message: message(error, "Could not clear the daemon GitHub read token."), error: true }))} />

      <Text aria-hidden style={textStyle}>Daemon Via TOML configuration</Text>
      <TextInput key={`via-${viaKey}`} accessibilityLabel="Daemon Via TOML configuration" value={viaProfile} multiline
        editable={!locked} maxLength={65_536} autoCapitalize="none" autoCorrect={false}
        style={[textStyle, { minHeight: 80, width: "100%", textAlignVertical: "top" }]}
        onChangeText={setViaProfile} />
      <SettingsInput key={`op-${viaKey}`} label="Daemon Via vault token" initialValue="" secureTextEntry disabled={locked}
        hint="Enter both Via TOML configuration and its dedicated read-only vault token."
        error={viaPartial ? "Enter both Via TOML configuration and vault token together." : undefined}
        onChangeText={setOpToken} />
      <SettingsAction label="Replace both hosted daemon Via credentials." actionLabel="Save Via credentials"
        disabled={locked || !viaReady}
        onPress={() => {
          if (locked || !viaReady) return;
          const nextVia = viaProfile, nextOp = trimmedOp;
          setViaProfile(""); setOpToken(""); setViaKey(v => v + 1);
          void perform(async () => {
            const result = await saveCredentials({ targetRevision, via_profile: nextVia, op_token: nextOp });
            if (!active.current) return;
            applyPresence(result.credential_presence);
            setNotice({ message: "Daemon Via credentials saved.", error: false });
          }, error => setNotice({ message: message(error, "Could not save daemon Via credentials."), error: true }));
        }} />
      <SettingsAction label="Clear both hosted daemon Via credentials." actionLabel="Clear Via credentials"
        disabled={locked}
        onPress={() => void perform(async () => {
          setViaProfile(""); setOpToken(""); setViaKey(v => v + 1);
          const result = await saveCredentials({ targetRevision, via_profile: null, op_token: null });
          if (!active.current) return;
          applyPresence(result.credential_presence);
          setNotice({ message: "Daemon Via credentials cleared.", error: false });
        }, error => setNotice({ message: message(error, "Could not clear daemon Via credentials."), error: true }))} />
    </SettingsCard>}
    <Announce notice={notice} label="Credentials & identity" />
  </SettingsSection>;
}
