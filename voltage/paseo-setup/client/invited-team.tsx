import { useEffect, useRef, useState } from "react";
import { useRpc } from "@getpaseo/plugin/client";
import { SettingsAction, SettingsCard, SettingsRow, SettingsSection, SettingsSwitch } from "@getpaseo/plugin/client/ui";
import { approveTeam, invitedTeams, type Proposal } from "../shared/invited-team";
import { maxChannelAgentChanges } from "../shared/channel-agents";

type Props = { targetRevision: string; disabled: boolean };

function Team({ proposal, targetRevision, disabled, refresh }: Props & { proposal: Proposal; refresh(): void }) {
  const approve = useRpc(approveTeam);
  const [advanced, expand] = useState(false);
  const [chosen, choose] = useState(() => proposal.agents.map(agent => agent.pubkey));
  const sending = useRef(false);
  const [message, setMessage] = useState("");
  useEffect(() => {
    sending.current = false;
    setMessage("");
  }, [proposal]);
  const locked = disabled || !!message || (proposal.uncertain && !proposal.agents.length);
  const over = chosen.length > maxChannelAgentChanges;
  async function submit() {
    if (sending.current || locked || over) return;
    sending.current = true;
    setMessage("Checking membership…");
    try {
      const result = await approve({ targetRevision, channel: proposal.channel, revision: proposal.revision, agents: chosen });
      setMessage(result.uncertain ? "Some memberships could not be confirmed. Check the roster before making further changes."
        : result.remaining ? `${result.confirmed} confirmed. ${result.remaining} still missing. Check again to retry.`
        : `${result.confirmed} private additions confirmed. Your workspace is available.`);
    } catch {
      setMessage("Team approval could not be confirmed. Check again before retrying.");
    }
  }
  return <SettingsCard>
    <SettingsRow label={proposal.name} hint={`Channel ${proposal.channel} · You can open this workspace while approval is pending.`} />
    {proposal.uncertain && <SettingsRow label="Check membership in Agents in channels. Unconfirmed additions will not be repeated."
      hint={proposal.unconfirmed.join("\n")} />}
    {message ? <SettingsAction label={message} actionLabel="Check again" disabled={disabled || message === "Checking membership…"} onPress={refresh} />
      : (!proposal.uncertain || proposal.agents.length > 0) && <>
        <SettingsAction label={`Agents joining (${chosen.length})`} hint="Private membership only. No sharing or grant changes."
          actionLabel={advanced ? "Hide advanced" : "Advanced"} disabled={locked} onPress={() => expand(!advanced)} />
        {over && <SettingsRow label="Up to 128 additions per approval. Exclude agents under Advanced before continuing." />}
        {advanced && <>
          <SettingsAction label="Join without agents" actionLabel="Exclude all" disabled={locked} onPress={() => choose([])} />
          {proposal.agents.map(({ pubkey, name }) => <SettingsSwitch key={pubkey} label={name} hint={pubkey}
            disabled={locked} value={chosen.includes(pubkey)}
            onValueChange={value => choose(previous => value ? [...new Set([...previous, pubkey])] : previous.filter(key => key !== pubkey))} />)}
        </>}
        <SettingsAction label={chosen.length ? "Add my team privately" : "Keep the current roster"}
          actionLabel={proposal.retry ? "Retry" : "Approve team"} disabled={locked || over} onPress={() => void submit()} />
      </>}
  </SettingsCard>;
}

export function InvitedTeams(props: Props) {
  const read = useRpc(invitedTeams);
  const [checking, setChecking] = useState(true);
  const [attempt, retry] = useState(0);
  const [entries, setEntries] = useState<Proposal[] | null>([]);
  const refresh = () => retry(value => value + 1);
  useEffect(() => {
    let active = true;
    setChecking(true);
    read({ targetRevision: props.targetRevision }).then(rows => {
      if (active) { setEntries(rows); setChecking(false); }
    }, () => { if (active) { setEntries(null); setChecking(false); } });
    return () => { active = false; };
  }, [props.targetRevision, attempt, read]);
  return <SettingsSection title="Invited workspaces">
    {entries?.map(proposal => <Team key={proposal.revision} {...props} disabled={props.disabled || checking} proposal={proposal} refresh={refresh} />)}
    <SettingsCard><SettingsAction label={entries ? "Check for new invitations" : "Could not check invited workspaces."}
      actionLabel={entries ? "Check invitations" : "Retry"} disabled={props.disabled || checking} onPress={refresh} /></SettingsCard>
  </SettingsSection>;
}
