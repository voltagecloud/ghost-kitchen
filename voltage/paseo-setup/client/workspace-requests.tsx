import { InvitedTeams } from "./invited-team";
import { useRpc, type PluginClientContext, type PluginSidebarItemProps } from "@getpaseo/plugin/client";
import { SettingsAction, SettingsCard, SettingsRow, SettingsSection, SettingsSelect, SettingsSwitch, SidebarRow } from "@getpaseo/plugin/client/ui";
import { useCallback, useEffect, useRef, useState } from "react";
import { checkAccess, status } from "../shared/contracts";
import {
  newWorkspaceDiscard, workspaceRequestApprove, workspaceRequestReview, workspaceRequests,
} from "../shared/new-workspace";

const workspaceRequestVisibility = "Ghost Kitchen community members can read the workspace display name, channel ID, and source repository names. Only channel members can read private channel content.";

const screenId = "workspace-requests";
const noTeammate = "none";
const shortKey = (pubkey: string) => pubkey.slice(0, 8);

type Review = {
  requested: { pubkey: string; name: string; yours: boolean }[] | null;
  notRequested: string[];
  people: { pubkey: string; name?: string }[];
};

/** Exactly who an approval adds, as the owner reviews it. */
export function rosterPreview(review: Review, person: string | null, agents: string[] | null) {
  const teammate = person && review.people.find(({ pubkey }) => pubkey === person);
  return [
    "You, as the channel owner",
    "Your hosted daemon, as a member",
    ...(person ? [`${teammate && teammate.name ? `${teammate.name} (${shortKey(person)})` : shortKey(person)}, teammate`] : []),
    ...(agents === null
      ? ["Every eligible agent of yours"]
      : (review.requested ?? []).filter(({ pubkey }) => agents.includes(pubkey)).map(({ name }) => `${name}, your agent`)),
  ];
}

/** Your agents that an approval leaves out. */
export function notJoining(review: Review, agents: string[] | null) {
  if (agents === null) return [];
  return [
    ...(review.requested ?? []).filter(({ pubkey }) => !agents.includes(pubkey)).map(({ name }) => name),
    ...review.notRequested,
  ];
}

export function contributeWorkspaceRequests(client: PluginClientContext) {
  const screen = client.addScreen({ id: screenId, title: "Workspace requests", Component: WorkspaceRequestInbox });
  const sidebar = client.addSidebarHeaderItem({ id: screenId, title: "Workspace requests", Component: RequestSidebar });
  return () => { sidebar(); screen(); };
}

function RequestSidebar({ openScreen, currentScreen }: PluginSidebarItemProps) {
  const readStatus = useRpc(status);
  const [local, setLocal] = useState(true);
  useEffect(() => {
    let active = true;
    void readStatus({}).then((value) => {
      if (active) setLocal(value.hosted !== true);
    }, () => { /* The screen can retry a failed host status read. */ });
    return () => { active = false; };
  }, [readStatus]);
  return local ? <SidebarRow label="Workspace requests" icon="Folder"
    active={currentScreen?.screenId === screenId} onPress={() => openScreen({ screenId })} /> : null;
}

export function WorkspaceRequestInbox({ embedded = false, ready = false }: { embedded?: boolean; ready?: boolean } = {}) {
  const [expanded, setExpanded] = useState(!embedded);
  const shouldLoad = expanded || ready;
  const readStatus = useRpc(status);
  const check = useRpc(checkAccess);
  const readRequests = useRpc(workspaceRequests);
  const readReview = useRpc(workspaceRequestReview);
  const approve = useRpc(workspaceRequestApprove);
  const discard = useRpc(newWorkspaceDiscard);
  const [snapshot, setSnapshot] = useState<Awaited<ReturnType<typeof readRequests>> | null>(null);
  const [invitationRevision, setInvitationRevision] = useState("");
  const [revision, setRevision] = useState("");
  const [review, setReview] = useState<(Awaited<ReturnType<typeof readReview>> & { id: string }) | null>(null);
  const [person, setPerson] = useState("");
  // The approved subset of the hosted choice; null for an older request.
  const [agents, setAgents] = useState<string[] | null>(null);
  const [busy, setBusy] = useState(false);
  const [running, setRunning] = useState(false);
  const [message, setMessage] = useState("");
  const [error, setError] = useState("");
  const lock = useRef(false);

  async function load(refreshAccess = false) {
    let current = await readStatus({});
    if (current.hosted || !current.configured || !current.identity || current.identity.source === "unavailable")
      throw new Error("Open Workspace requests on your enrolled device after Ghost Kitchen Setup confirms gateway admission.");
    if (current.job?.phase !== "running" &&
        (current.gatewayState === "unchecked" || (refreshAccess && current.gatewayState !== "ready"))) {
      await check({});
      current = await readStatus({});
    }
    setInvitationRevision(!embedded && !current.hosted && current.admission === "admitted" ? current.targetRevision : "");
    setRevision(current.targetRevision);
    setRunning(current.job?.phase === "running");
    setMessage(current.job?.message ?? "");
    if (current.job?.phase !== "running") {
      if (current.gatewayState !== "ready")
        throw new Error("Ghost Kitchen Setup has not confirmed gateway admission. Refresh to check again.");
      setSnapshot(await readRequests({ targetRevision: current.targetRevision }));
    }
  }

  const refresh = useRef(load);
  refresh.current = load;
  useEffect(() => {
    if (!running) return;
    let active = true;
    let timer: ReturnType<typeof setTimeout>;
    const poll = async () => {
      try {
        const current = await readStatus({});
        if (!active) return;
        if (current.targetRevision !== revision) {
          setInvitationRevision("");
          setSnapshot(null);
          setError("Your Ghost Kitchen connection changed. Refresh to continue.");
          setRunning(false);
          return;
        }
        setMessage(current.job?.message ?? "");
        if (current.job?.phase === "running") timer = setTimeout(() => void poll(), 1_200);
        else await refresh.current();
      } catch {
        if (active) {
          setRunning(false);
          setError("Could not confirm progress. Refresh to see whether Ghost Kitchen finished.");
        }
      }
    };
    timer = setTimeout(() => void poll(), 1_200);
    return () => { active = false; clearTimeout(timer); };
  }, [readStatus, revision, running]);

  const action = useCallback(async (work: () => Promise<void>) => {
    if (lock.current) return;
    lock.current = true;
    setBusy(true);
    setError("");
    try { await work(); }
    catch (failure) {
      setError(failure instanceof Error ? failure.message : "Could not complete the workspace action. Retry.");
    } finally {
      lock.current = false;
      setBusy(false);
    }
  }, []);

  useEffect(() => {
    if (shouldLoad) void action(() => refresh.current());
  }, [action, shouldLoad]);

  async function submit(id: string, channel: string | null, teammate: string | null, approved: string[] | null) {
    await approve({ targetRevision: revision, id, channel, person: teammate, agents: approved });
    setReview(null);
    setSnapshot(null);
    setMessage("Applying the approved Ghost Kitchen workspace…");
    setRunning(true);
  }

  const pending = snapshot?.pending;
  const approval = pending?.plan.approval;
  const disabled = busy || running;
  const summary = running ? "An approval is in progress"
    : error ? "Workspace request status needs attention"
    : pending?.plan.approval ? "An approval needs attention"
    : snapshot?.requests.length ? `${snapshot.requests.length}${snapshot.truncated ? "+" : ""} pending workspace ${snapshot.requests.length === 1 && !snapshot.truncated ? "request" : "requests"}`
    : snapshot && !snapshot.truncated ? "No pending workspace requests"
    : snapshot?.truncated ? "Recent requests checked. Refresh to look again."
    : "Open the inbox to check for requests";
  return (
    <>
    {invitationRevision && <InvitedTeams key={invitationRevision} targetRevision={invitationRevision}
      disabled={disabled || !!review || !!pending || !!error} />}
    <SettingsSection title="Workspace requests">
      {embedded && <SettingsCard>
        <SettingsAction label={summary} actionLabel={expanded ? "Hide inbox" : "Open inbox"} onPress={() => {
          if (ready && !expanded) void action(() => load());
          setExpanded(value => !value);
        }} />
      </SettingsCard>}
      {expanded && <SettingsCard>
        {!embedded && message && <SettingsRow label={message} />}
        {error && <SettingsRow label="Workspace requests need attention" error={error} />}
        {!review && !pending && snapshot?.truncated &&
          <SettingsRow label="This inbox shows recent requests only" hint="If your workspace is missing, send the request again from the hosted Paseo host." />}
        {!review && !pending && snapshot?.requests.length === 0 && !snapshot.truncated &&
          <SettingsRow label="No pending workspace requests" hint="Start one from New workspace on your hosted Paseo host." />}
        {!review && !pending && snapshot?.requests.map(({ id, name }) => (
          <SettingsAction key={id} label={name} actionLabel={`Review ${name}`} disabled={disabled}
            onPress={() => void action(async () => {
              const checked = await readReview({ targetRevision: revision, id });
              setPerson(checked.allowNoTeammate ? noTeammate : checked.people[0]?.pubkey ?? "");
              // A review without the agent fields reads as an older request.
              const requested = checked.requested ?? null;
              setAgents(requested?.filter(({ yours }) => yours).map(({ pubkey }) => pubkey) ?? null);
              setReview({ ...checked, requested, notRequested: checked.notRequested ?? [], id });
            })}
          />
        ))}
        {review && <>
          <SettingsRow label={review.name}
            hint={`${review.channel ? "Use" : "Create"} private #${review.channelName}. ${review.requested === null
              ? "Your eligible agents join with their existing sharing settings."
              : "Only the agents you approve join, with their existing sharing settings."}`} />
          <SettingsRow label="Workspace visibility" hint={workspaceRequestVisibility} />
          <SettingsSelect label={review.channel ? "Teammate in this channel" : "Invite a teammate (optional)"} value={person} disabled={disabled}
            options={[
              ...(review.allowNoTeammate ? [{ value: noTeammate, label: "No teammate" }] : []),
              ...review.people.map(({ pubkey, name }) => ({ value: pubkey, label: name ? `${name} (${shortKey(pubkey)})` : shortKey(pubkey) })),
            ]}
            onValueChange={setPerson} />
          {review.requested === null ? (
            <SettingsRow label="Agents"
              hint="This request came from an older hosted daemon and names no agents, so every eligible agent of yours joins, as before." />
          ) : (
            <>
              <SettingsRow label="Agents the hosted form chose"
                hint={review.requested.length ? "Turn off any agent you do not approve. Only the agents left on join." : "The hosted form chose no agents. None join."} />
              {review.requested.map(({ pubkey, name, yours }) => yours ? (
                <SettingsSwitch key={pubkey} label={name} hint={shortKey(pubkey)} value={!!agents?.includes(pubkey)} disabled={disabled}
                  onValueChange={(on: boolean) => setAgents((list) => {
                    const rest = (list ?? []).filter((agent) => agent !== pubkey);
                    return on ? [...rest, pubkey] : rest;
                  })} />
              ) : (
                <SettingsRow key={pubkey} label={name} hint="Not one of your agents now, so it cannot join." />
              ))}
            </>
          )}
          <SettingsRow label="Who joins" hint={rosterPreview(review, person === noTeammate ? null : person, agents).join("\n")} />
          {review.requested !== null && notJoining(review, agents).length > 0 &&
            <SettingsRow label="Not joining" hint={notJoining(review, agents).join(", ")} />}
          <SettingsAction label="Create with your owner key" actionLabel="Approve workspace"
            disabled={disabled || (!review.allowNoTeammate && !person)} onPress={() => void action(() => submit(review.id, review.channel, person === noTeammate ? null : person, agents))} />
          <SettingsAction label="Return to requests" actionLabel="Back" disabled={disabled} onPress={() => setReview(null)} />
        </>}
        {pending && approval && <>
          <SettingsRow label={pending.plan.workspace.name}
            hint={approval.person ? `Teammate ${shortKey(approval.person)}. Retry keeps the same channel and teammate.` : "No teammate. Retry keeps the same channel."} />
          <SettingsAction label="Continue the saved approval" actionLabel="Retry" disabled={disabled}
            onPress={() => void action(() => submit(approval.id, null, approval.person, approval.agents ?? null))} />
          <SettingsAction label="Anything already created stays in Ghost Kitchen"
            actionLabel="Discard saved approval" disabled={disabled}
            onPress={() => void action(async () => {
              await discard({ targetRevision: revision });
              await load();
            })} />
        </>}
        {!review && <SettingsAction label="Read requests from Ghost Kitchen" actionLabel="Refresh" disabled={disabled}
          onPress={() => void action(() => load(true))} />}
      </SettingsCard>}
    </SettingsSection>
    </>
  );
}
