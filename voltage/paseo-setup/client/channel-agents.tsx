import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import { useRpc } from "@getpaseo/plugin/client";
import {
  SettingsAction,
  SettingsCard,
  SettingsRow,
  SettingsSection,
  SettingsSelect,
} from "@getpaseo/plugin/client/ui";
import { Fragment } from "react";
import {
  agentGroups,
  allowlistSummary,
  allowlistUnavailable,
  channelAgentsPeople,
  pairPeople,
  type AllowlistAction,
  archivedAgents,
  channelAgentReasonMessage,
  channelAgentStates,
  channelAgentsApply,
  channelAgentsRead,
  maxChannelAgentChanges,
  pairNeedsChange,
  pairView,
  privateAgentsForShareAll,
  sharedMeaning,
  type ChannelAgentChange,
  type ChannelAgentResult,
  type ChannelAgentState,
  type ChannelAgentsSnapshot,
} from "../shared/channel-agents";
import { jobKeyOf, type SetupJob as Job } from "../shared/contracts";

type Notice = { message: string; error: boolean };

export type ChannelAgentsProps = {
  targetRevision: string;
  disabled: boolean;
  job: Job | null;
};

export type ChannelAgentsRpc = {
  read(input: { targetRevision: string }): Promise<{
    snapshot: ChannelAgentsSnapshot;
    results: ChannelAgentResult[] | null;
  }>;
  apply(input: { targetRevision: string; changes: ChannelAgentChange[] }): Promise<{ accepted: true }>;
  /** Edit one shared agent's person allowlist; absent on a bundle that lacks it. */
  people?(input: {
    targetRevision: string;
    channel_id: string;
    agent: string;
    action: AllowlistAction;
    people: string[];
  }): Promise<{ ok: boolean; reason: ChannelAgentResult["reason"]; people: string[] | null }>;
};

export type ChannelAgentsState = {
  targetRevision: string;
  /** The last confirmed read; null while unread or after a failed read. */
  data: ChannelAgentsSnapshot | null;
  results: ChannelAgentResult[] | null;
  loading: boolean;
  failed: boolean;
  /** The selected channel's ID, or "". */
  channel: string;
  /** Owner choices not yet applied, keyed by `channel:agent`. Never confirmed state. */
  desired: Record<string, ChannelAgentState>;
  /** Removal confirmation is showing. */
  confirming: boolean;
  applying: boolean;
  /** Apply was accepted; its end arrives through the global setup job. */
  awaitingJob: boolean;
  blocked: boolean;
  notice: Notice | null;
};

export const daemonPickup =
  "No daemon restart or refresh is needed. Mentions in a channel start an added agent within about a minute. A removed agent stops taking messages there at once, including in open threads; a reply already in progress may finish. Your hosted daemon's agent list does not change, and a workspace session with an agent outside that workspace's channel is refused when it starts. Sharing is checked on each teammate mention.";

export const unregisteredHint =
  "Your Sandbox manager has no registration for these agents: older identities, or agents that run somewhere else. Mentions do not start them in a Sandbox. Check the name and key before you add one.";

const key = (channel: string, agent: string) => `${channel}:${agent}`;
const stateLabel = (state: ChannelAgentState | null) =>
  state ? channelAgentStates.find(({ id }) => id === state)!.label : "Unknown";

/** Agent names, with a short key when two agents share a name. */
export function agentLabel(snapshot: ChannelAgentsSnapshot, pubkey: string) {
  const agent = snapshot.agents.find((entry) => entry.pubkey === pubkey);
  if (!agent) return `Agent ${pubkey.slice(0, 8)}`;
  const shared = snapshot.agents.filter(({ name }) => name === agent.name).length > 1;
  return shared ? `${agent.name} (${pubkey.slice(0, 8)})` : agent.name;
}

/** Channel names, with the ID when two channels share a name. */
export function channelLabel(snapshot: ChannelAgentsSnapshot, id: string) {
  const channel = snapshot.channels.find((entry) => entry.channel_id === id);
  if (!channel) return id;
  const name = channel.name ? `#${channel.name}` : id;
  return snapshot.channels.filter((entry) => entry.name === channel.name).length > 1 ? `${name} (${id})` : name;
}

export type PendingChange = ChannelAgentChange & {
  from: ChannelAgentState | null;
  /** The agent is listed in the channel now and would be removed. */
  removal: boolean;
};

/** Choices that still change something against the last confirmed read. */
export function pendingChanges(state: ChannelAgentsState): PendingChange[] {
  const { data } = state;
  if (!data) return [];
  const changes: PendingChange[] = [];
  for (const channel of data.channels)
    for (const agent of data.agents) {
      const desired = state.desired[key(channel.channel_id, agent.pubkey)];
      if (!desired) continue;
      const view = pairView(data, channel.channel_id, agent.pubkey);
      if (!pairNeedsChange(view, desired)) continue;
      changes.push({
        channel_id: channel.channel_id,
        agent: agent.pubkey,
        state: desired,
        from: view.state,
        removal: desired === "absent" && view.listed === true,
      });
    }
  return changes;
}

export function createChannelAgentsController(rpc: ChannelAgentsRpc) {
  let state: ChannelAgentsState = {
    targetRevision: "",
    data: null,
    results: null,
    loading: false,
    failed: false,
    channel: "",
    desired: {},
    confirming: false,
    applying: false,
    awaitingJob: false,
    blocked: false,
    notice: null,
  };
  let generation = 0;
  let readQueued = false;
  let jobKey: string | null | undefined;
  // The job key when the apply was sent (a status reply that shows its job's
  // end can arrive before the reply that accepts it), and whether it was seen
  // running since.
  let applyJob: { key: string | null | undefined; sawRunning: boolean } | null = null;
  let active = true;
  const listeners = new Set<() => void>();
  const set = (patch: Partial<ChannelAgentsState>) => {
    state = { ...state, ...patch };
    listeners.forEach((listener) => listener());
  };
  const editable = () => active && !!state.data && !state.blocked && !state.loading && !state.applying && !state.awaitingJob;

  const read = async () => {
    if (!active || state.blocked || state.loading || state.applying || !state.targetRevision) {
      readQueued = true;
      return;
    }
    readQueued = false;
    const mine = ++generation;
    const { targetRevision } = state;
    set({ loading: true });
    try {
      const { snapshot, results } = await rpc.read({ targetRevision });
      if (mine !== generation) return;
      // Keep only choices that still change something; drop vanished pairs.
      const desired: Record<string, ChannelAgentState> = {};
      for (const [pair, choice] of Object.entries(state.desired)) {
        const [channel, agent] = pair.split(":");
        if (pairNeedsChange(pairView(snapshot, channel, agent), choice)) desired[pair] = choice;
      }
      const channel = snapshot.channels.some(({ channel_id }) => channel_id === state.channel)
        ? state.channel
        : (snapshot.channels[0]?.channel_id ?? "");
      set({ data: snapshot, results, loading: false, failed: false, desired, channel, confirming: false });
    } catch {
      if (mine !== generation) return;
      // Unknown, never absent: drop the stale view and keep the choices.
      set({
        data: null,
        loading: false,
        failed: true,
        confirming: false,
        notice: { message: "Could not read your channels and agents. Their current state is unknown; nothing here is shown as not in channel. Refresh to retry.", error: true },
      });
    }
  };

  const drain = () => {
    if (readQueued && active && !state.blocked && !state.loading && !state.applying) void read();
  };

  const submit = async () => {
    const changes = pendingChanges(state);
    if (!editable() || !changes.length) return;
    set({ applying: true, confirming: false, notice: null });
    const mine = generation, key = jobKey;
    try {
      await rpc.apply({
        targetRevision: state.targetRevision,
        changes: changes.map(({ channel_id, agent, state: desired }) => ({ channel_id, agent, state: desired })),
      });
      if (mine !== generation) return;
      // The job's end triggers a read; the choices are now the relay's to confirm.
      applyJob = { key, sawRunning: false };
      set({ applying: false, awaitingJob: true, desired: {}, results: null });
    } catch {
      if (mine !== generation) return;
      set({
        applying: false,
        notice: { message: "The apply was not acknowledged. Refresh to see the current state before retrying.", error: true },
      });
      readQueued = true;
      drain();
    }
  };

  return {
    getSnapshot: () => state,
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    /** Mirror the parent's props. Safe to call on every render. */
    configure(props: { targetRevision: string; blocked: boolean; job: Job | null }) {
      const jobState = jobKeyOf(props.job);
      const finished = jobKey !== undefined && jobState !== jobKey && jobState !== "running";
      jobKey = jobState;
      active = true;
      if (props.blocked !== state.blocked) set({ blocked: props.blocked });
      if (props.targetRevision !== state.targetRevision) {
        generation += 1;
        applyJob = null;
        set({
          targetRevision: props.targetRevision,
          data: null,
          results: null,
          loading: false,
          failed: false,
          channel: "",
          desired: {},
          confirming: false,
          applying: false,
          awaitingJob: false,
          notice: null,
        });
        readQueued = true;
      }
      if (state.awaitingJob && applyJob) {
        if (jobState === "running") applyJob.sawRunning = true;
        else if (finished || applyJob.sawRunning || jobState !== applyJob.key) {
          applyJob = null;
          set({ awaitingJob: false });
          readQueued = true;
        }
      }
      // Other setup jobs (Prepare workspace, teammate access) can change membership too.
      if (finished && !state.awaitingJob) readQueued = true;
      if (!state.data && !state.failed && !state.loading) readQueued = true;
      drain();
    },
    /** Also the explicit way out of an apply whose job end was not seen. */
    refresh() {
      if (!active || state.blocked || state.loading || state.applying) return;
      applyJob = null;
      set({ notice: null, confirming: false, awaitingJob: false });
      void read();
    },
    selectChannel(channel: string) {
      if (!active || !state.data?.channels.some(({ channel_id }) => channel_id === channel)) return;
      set({ channel, confirming: false });
    },
    /** Record a choice. Unknown pairs cannot be edited. */
    choose(channel: string, agent: string, desired: ChannelAgentState) {
      if (!editable()) return;
      const data = state.data!;
      if (!data.channels.some(({ channel_id }) => channel_id === channel)) return;
      if (!data.agents.some(({ pubkey }) => pubkey === agent)) return;
      const view = pairView(data, channel, agent);
      if (view.state === null) return;
      const desiredMap = { ...state.desired };
      if (pairNeedsChange(view, desired)) desiredMap[key(channel, agent)] = desired;
      else delete desiredMap[key(channel, agent)];
      if (Object.keys(desiredMap).length > maxChannelAgentChanges) {
        set({ notice: { message: `Apply at most ${maxChannelAgentChanges} changes at once.`, error: true } });
        return;
      }
      set({ desired: desiredMap, confirming: false, notice: null });
    },
    /**
     * Edit who may invoke a shared agent. Does nothing, and sends nothing,
     * unless the relay advertised grant-v2 in the last read and the agent is
     * confirmed shared here. The result is the relay's re-read, never a guess.
     */
    async editPeople(channel: string, agent: string, action: AllowlistAction, people: string[] = []) {
      const data = state.data;
      if (!editable() || !data || data.features?.grant_v2 !== true || !rpc.people) return;
      if (pairView(data, channel, agent).state !== "shared") return;
      set({ applying: true, notice: null });
      const mine = generation;
      try {
        const report = await rpc.people({ targetRevision: state.targetRevision, channel_id: channel, agent, action, people });
        if (mine !== generation) return;
        set({
          applying: false,
          notice: report.ok
            ? null
            : { message: channelAgentReasonMessage(report.reason ?? "unconfirmed", agentLabel(data, agent), channelLabel(data, channel)), error: true },
        });
      } catch {
        if (mine !== generation) return;
        set({ applying: false, notice: { message: "The allowlist change was not acknowledged. Refresh to see what holds.", error: true } });
      }
      readQueued = true;
      drain();
    },
    /** An explicit owner action stages only confirmed absent, unshared agents. */
    joinTeam(channel: string) {
      if (!editable() || channel !== state.channel || Object.keys(state.desired).length) return;
      const desired: Record<string, ChannelAgentState> = {};
      for (const { pubkey } of state.data!.agents) {
        const pair = pairView(state.data!, channel, pubkey);
        if (pair.state === "absent" && pair.listed === false && pair.shared === false)
          desired[key(channel, pubkey)] = "private";
      }
      if (Object.keys(desired).length > maxChannelAgentChanges) {
        set({ notice: { message: "Too many agents for one update. Use smaller groups below.", error: true } });
        return;
      }
      set({ desired, confirming: false, notice: null });
    },
    /** Queue sharing private agents for review in the selected channel. */
    shareAll(channel: string) {
      if (!editable()) return;
      const entry = privateAgentsForShareAll(state.data!, state.channel).find(({ channel_id }) => channel_id === channel);
      if (!entry) return;
      const desiredMap = { ...state.desired };
      for (const agent of entry.agents) desiredMap[key(channel, agent)] = "shared";
      if (Object.keys(desiredMap).length > maxChannelAgentChanges) {
        set({ notice: { message: `Apply at most ${maxChannelAgentChanges} changes at once.`, error: true } });
        return;
      }
      set({ desired: desiredMap, channel, confirming: false, notice: null });
    },
    discard() {
      if (!editable()) return;
      set({ desired: {}, confirming: false, notice: null });
    },
    /** Removals need an explicit confirmation naming each agent and channel. */
    apply() {
      if (!editable() || !pendingChanges(state).length) return;
      if (pendingChanges(state).some(({ removal }) => removal)) set({ confirming: true });
      else void submit();
    },
    confirm() {
      if (state.confirming) void submit();
    },
    cancel() {
      if (state.confirming) set({ confirming: false });
    },
    /** Fence in-flight results after unmount; a later configure() resumes. */
    dispose() {
      active = false;
      generation += 1;
      if (state.loading) {
        state = { ...state, loading: false };
        readQueued = true;
      }
      if (state.applying) state = { ...state, applying: false, awaitingJob: true };
    },
  };
}

export type ChannelAgentsController = ReturnType<typeof createChannelAgentsController>;

function resultMessage(data: ChannelAgentsSnapshot | null, result: ChannelAgentResult) {
  const agent = data ? agentLabel(data, result.agent) : `Agent ${result.agent.slice(0, 8)}`;
  const channel = data ? channelLabel(data, result.channel_id) : result.channel_id;
  return channelAgentReasonMessage(result.reason ?? "unconfirmed", agent, channel);
}

/** Pure view of a snapshot. Uses no hooks. */
export function ChannelAgentsView({
  snapshot,
  controller,
}: {
  snapshot: ChannelAgentsState;
  controller: ChannelAgentsController;
}) {
  const { data, channel, loading, failed, blocked, applying, awaitingJob, confirming, notice } = snapshot;
  const locked = blocked || loading || applying || awaitingJob;
  const pending = pendingChanges(snapshot);
  const removals = pending.filter(({ removal }) => removal);
  const failures = (snapshot.results ?? []).filter(({ ok }) => !ok);
  const groups = data ? agentGroups(data) : { registered: [], unregistered: [] };
  const shown = (pubkey: string) => {
    const view = pairView(data!, channel, pubkey);
    return view.state === null || view.listed !== false || view.shared !== false || !!snapshot.desired[key(channel, pubkey)];
  };
  // Registered agents first; the rest follow in the same order.
  const inChannel = data && channel ? [...groups.registered, ...groups.unregistered].filter(({ pubkey }) => shown(pubkey)) : [];
  const addable = data && channel ? groups.registered.filter(({ pubkey }) => !shown(pubkey)) : [];
  const addableElsewhere = data && channel ? groups.unregistered.filter(({ pubkey }) => !shown(pubkey)) : [];
  const archived = data ? archivedAgents(data) : [];
  const shareable = data ? privateAgentsForShareAll(data, channel) : [];
  const addOptions = (agents: ChannelAgentsSnapshot["agents"]) => [
    { label: "Choose an agent", value: "" },
    ...agents.map(({ pubkey, channels }) => ({
      label: `${agentLabel(data!, pubkey)} · in ${channels} ${channels === 1 ? "channel" : "channels"}`,
      value: pubkey,
    })),
  ];
  return (
    <SettingsSection title="Agents in channels">
      <SettingsCard>
        <SettingsRow
          label="Choose which of your agents are in each of your channels, and whether channel members can invoke them. Nothing changes until you review and apply."
          hint={daemonPickup}
        />
        <SettingsAction
          label={loading ? "Reading membership and sharing from the relay…" : "Re-read membership and sharing from the relay"}
          actionLabel="Refresh"
          disabled={blocked || loading || applying}
          onPress={() => controller.refresh()}
        />
        {failed && !data && (
          <SettingsRow label="Membership and sharing: unknown." error="The last read failed, so no agent is shown as in or out of any channel." />
        )}
        {awaitingJob && <SettingsRow label="Applying your changes. Wait for the setup job to finish; the view then re-reads the relay." />}
        {data && data.channels.length === 0 && (
          <SettingsRow label="You are not a posting member of any active stream or forum channel." />
        )}
        {data && data.agents.length === 0 && (
          <SettingsRow label="No agents were found whose profile names you as their owner." />
        )}
        {data && data.channels.length > 0 && (
          <SettingsSelect
            label="Channel"
            value={channel}
            disabled={locked || confirming}
            onValueChange={(value) => controller.selectChannel(value)}
            options={data.channels.map(({ channel_id }) => ({ label: channelLabel(data, channel_id), value: channel_id }))}
          />
        )}
        {channel && <SettingsRow label="Membership lets an agent participate here. Sharing controls who can invoke it."
          hint="Channel members can read messages even when the agent is private. Private agents with the same owner can delegate that owner’s work to one another." />}
        {data?.warnings.map((warning) => <SettingsRow key={warning} label={warning} />)}
        {shareable.map(({ channel_id, agents }) => {
          const name = channelLabel(data!, channel_id);
          const queued = agents.every((agent) => snapshot.desired[key(channel_id, agent)] === "shared");
          return (
            <SettingsAction
              key={`share-all-${channel_id}`}
              label={`Private in ${name}: ${agents.map((agent) => agentLabel(data!, agent)).join(", ")}. Your private agents here can hand off your work without sharing.`}
              hint={queued
                ? "Sharing them is pending below. Apply changes to share them."
                : `Review the pending changes and choose Apply changes to share these agents. ${sharedMeaning}`}
              actionLabel={`Share all in ${name}`}
              disabled={locked || confirming || queued}
              onPress={() => controller.shareAll(channel_id)}
            />
          );
        })}
        {archived.length > 0 && (
          <SettingsRow
            label={`Archived agents hidden: ${archived.length}.`}
            hint="Archived agents still run and keep their channels. To change an archived agent's channels here, unarchive it first in Your agents above."
          />
        )}
        {data && data.archived_channels.length > 0 && (
          <SettingsRow
            label={`Archived channels are not listed here: ${data.archived_channels.map(({ name, channel_id }) => (name ? `#${name}` : channel_id)).join(", ")}.`}
            hint="Agents in an archived channel stay members, but their replies are refused and no mention there starts a session. Unarchive the channel in People in channels, Channel settings, to change its agents."
          />
        )}
      </SettingsCard>
      {data && channel && data.agents.length > 0 && (
        <SettingsCard>
          {!!(addable.length + addableElsewhere.length) && !pending.length &&
            <SettingsAction label={`Agents joining (${addable.length + addableElsewhere.length})`}
              hint="Review private additions for this channel. Choose Not in channel to exclude an agent before Apply changes."
              actionLabel="Review team" disabled={locked || confirming} onPress={() => controller.joinTeam(channel)} />}
          {inChannel.length === 0 && <SettingsRow label={`None of your agents is in ${channelLabel(data, channel)}.`} />}
          {inChannel.map(({ pubkey }) => {
            const view = pairView(data, channel, pubkey);
            const name = agentLabel(data, pubkey);
            if (view.state === null)
              return (
                <SettingsRow
                  key={pubkey}
                  label={name}
                  hint="Now: unknown. Its roster entry or sharing grant could not be read; refresh to read it again."
                />
              );
            const desired = snapshot.desired[key(channel, pubkey)];
            const now =
              view.state === "absent" && view.listed
                ? "Now: listed without posting access."
                : `Now: ${stateLabel(view.state)}.`;
            const stale = view.state === "absent" && view.shared ? " Its sharing grant is still enabled; choose Not in channel to disable it." : "";
            const unregistered = groups.unregistered.some((agent) => agent.pubkey === pubkey) ? " Not registered with your Sandbox manager." : "";
            const people = pairPeople(data, channel, pubkey);
            const person = (who: string) => `Person ${who.slice(0, 8)}`;
            return (
              <Fragment key={pubkey}>
                <SettingsSelect<ChannelAgentState>
                  label={name}
                  value={desired ?? view.state}
                  hint={(desired ? `${now} Pending: ${stateLabel(desired)}.` : now + stale) + unregistered}
                  disabled={locked || confirming}
                  onValueChange={(value) => controller.choose(channel, pubkey, value)}
                  options={channelAgentStates.map(({ id, label }) => ({ label, value: id }))}
                />
                {view.state === "shared" && data.features?.grant_v2 === true && (
                  <>
                    <SettingsRow label={`${name}: access`} hint={allowlistSummary(people, person)} />
                    {people === null ? (
                      <SettingsAction
                        label={`Restrict ${name} to only you`}
                        hint="Channel members you list later can invoke it; everyone else is refused."
                        actionLabel="Restrict"
                        disabled={locked || confirming || !!desired}
                        onPress={() => void controller.editPeople(channel, pubkey, "set", [])}
                      />
                    ) : (
                      <>
                        {people.map((who) => (
                          <SettingsAction
                            key={who}
                            label={`${person(who)} can invoke ${name}`}
                            actionLabel="Remove"
                            disabled={locked || confirming || !!desired}
                            onPress={() => void controller.editPeople(channel, pubkey, "remove", [who])}
                          />
                        ))}
                        <SettingsAction
                          label={`Let every channel member who can post invoke ${name}`}
                          actionLabel="Lift restriction"
                          disabled={locked || confirming || !!desired}
                          onPress={() => void controller.editPeople(channel, pubkey, "clear")}
                        />
                      </>
                    )}
                  </>
                )}
              </Fragment>
            );
          })}
          {data.features?.grant_v2 !== true && inChannel.some(({ pubkey }) => pairView(data, channel, pubkey).state === "shared") && (
            <SettingsRow label="Who can invoke shared agents" hint={allowlistUnavailable} />
          )}
          {addable.length > 0 && (
            <SettingsSelect
              label={`Add an agent to ${channelLabel(data, channel)}`}
              hint={sharedMeaning}
              value=""
              disabled={locked || confirming}
              onValueChange={(agent) => agent && controller.choose(channel, agent, "shared")}
              options={addOptions(addable)}
            />
          )}
          {addableElsewhere.length > 0 && (
            <SettingsSelect
              label={`Add an unregistered agent to ${channelLabel(data, channel)}`}
              hint={`${unregisteredHint} ${sharedMeaning}`}
              value=""
              disabled={locked || confirming}
              onValueChange={(agent) => agent && controller.choose(channel, agent, "shared")}
              options={addOptions(addableElsewhere)}
            />
          )}
        </SettingsCard>
      )}
      {data && pending.length > 0 && (
        <SettingsCard>
          <SettingsRow
            label={`Review ${pending.length === 1 ? "1 pending change" : `${pending.length} pending changes`}. These are your choices, not the relay's state, until you apply them.`}
          />
          {pending.some(change => change.channel_id !== channel) && <SettingsRow label="Apply changes includes the other channels listed here too." />}
          {pending.some(change => change.state === "shared") && <SettingsRow label={sharedMeaning} />}
          {pending.map((change) => (
            <SettingsRow
              key={key(change.channel_id, change.agent)}
              label={`${agentLabel(data, change.agent)} in ${channelLabel(data, change.channel_id)}`}
              hint={`${stateLabel(change.from)} → ${stateLabel(change.state)}`}
            />
          ))}
          {confirming ? (
            <>
              {removals.map((change) => {
                const agent = agentLabel(data, change.agent);
                const name = channelLabel(data, change.channel_id);
                const shared = pairView(data, change.channel_id, change.agent).shared !== false;
                return (
                  <SettingsRow
                    key={`remove-${key(change.channel_id, change.agent)}`}
                    label={`Remove ${agent} from ${name}?`}
                    hint={`${agent} stops replying in ${name}, including in threads that are open now.${shared ? " Its sharing there is turned off too." : ""}`}
                  />
                );
              })}
              <SettingsAction
                label={removals.length === 1 ? "Confirm this removal and apply every pending change" : `Confirm these ${removals.length} removals and apply every pending change`}
                actionLabel="Remove and apply"
                disabled={locked}
                onPress={() => controller.confirm()}
              />
              <SettingsAction label="Go back to the pending changes without applying" actionLabel="Keep editing" disabled={locked} onPress={() => controller.cancel()} />
            </>
          ) : (
            <>
              <SettingsAction
                label="Apply with your owner key, then re-read the relay"
                actionLabel="Apply changes"
                disabled={locked}
                onPress={() => controller.apply()}
              />
              <SettingsAction label="Drop every pending change" actionLabel="Discard" disabled={locked} onPress={() => controller.discard()} />
            </>
          )}
        </SettingsCard>
      )}
      {failures.length > 0 && (
        <SettingsCard>
          <SettingsRow label="Some changes from the last apply did not complete." />
          {failures.map((result) => (
            <SettingsRow
              key={`failed-${key(result.channel_id, result.agent)}`}
              label={data ? `${agentLabel(data, result.agent)} in ${channelLabel(data, result.channel_id)}` : "A requested change"}
              hint={`Requested: ${stateLabel(result.requested)}. Confirmed after the apply: ${stateLabel(result.confirmed)}.`}
              error={resultMessage(data, result)}
            />
          ))}
        </SettingsCard>
      )}
      {notice && <SettingsRow label={notice.error ? "Agents in channels needs attention." : notice.message} error={notice.error ? notice.message : undefined} />}
    </SettingsSection>
  );
}

/** A controller configured with the first props, so the first render is correct. */
export function startChannelAgents(
  rpc: ChannelAgentsRpc,
  props: Parameters<ChannelAgentsController["configure"]>[0],
) {
  const controller = createChannelAgentsController(rpc);
  controller.configure(props);
  return controller;
}

/**
 * "Agents in channels" for an admitted, configured owner host. Each target
 * gets its own controller, so a previous target's choices never render.
 */
export function ChannelAgents(props: ChannelAgentsProps) {
  return <TargetChannelAgents key={props.targetRevision} {...props} />;
}

function TargetChannelAgents({ targetRevision, disabled, job }: ChannelAgentsProps) {
  const read = useRpc(channelAgentsRead);
  const apply = useRpc(channelAgentsApply);
  const people = useRpc(channelAgentsPeople);
  const calls = useRef({ read, apply, people });
  calls.current = { read, apply, people };
  const blocked = disabled || job?.phase === "running";
  const [controller] = useState(() =>
    startChannelAgents(
      {
        read: (input) => calls.current.read(input),
        apply: (input) => calls.current.apply(input),
        people: (input) => calls.current.people(input),
      },
      { targetRevision, blocked, job },
    ),
  );
  useEffect(() => controller.configure({ targetRevision, blocked, job }));
  useEffect(() => () => controller.dispose(), [controller]);
  const snapshot = useSyncExternalStore(controller.subscribe, controller.getSnapshot, controller.getSnapshot);
  return <ChannelAgentsView snapshot={snapshot} controller={controller} />;
}
