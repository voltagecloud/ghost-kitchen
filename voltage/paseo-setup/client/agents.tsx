import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import { useRpc } from "@getpaseo/plugin/client";
import {
  SettingsAction,
  SettingsCard,
  SettingsInput,
  SettingsRow,
  SettingsSection,
  SettingsSelect,
  SettingsSwitch,
  TextInput,
} from "@getpaseo/plugin/client/ui";
import { privateMeaning, sharedMeaning } from "../shared/channel-agents";
import {
  addSteps,
  agentsAdd,
  agentsArchive,
  agentsDiscard,
  agentsRead,
  archivedNamesakes,
  archiveEffects,
  blankRole,
  harnesses,
  keyedName,
  maxAgentNameChars,
  maxInstructionsBytes,
  pickupWait,
  planInstructions,
  planRefusal,
  starterRoles,
  unarchiveEffects,
  type AddedAgent,
  type AgentList,
  type AgentPlan,
  type Harness,
  type PendingAdd,
} from "../shared/agents";
import { jobKeyOf, type SetupJob as Job } from "../shared/contracts";

type Notice = { message: string; error: boolean };
/** `solo`: only you, your agents and your gateways are in it; null or absent when unknown. */
type Channel = { channel_id: string; name: string; private?: boolean | null; solo?: boolean | null };

export type AgentsProps = {
  targetRevision: string;
  disabled: boolean;
  job: Job | null;
  /** The channels you can choose for a new agent's first start. */
  channels: Channel[];
  /** Daemon setup and gateway admission are done, so an agent can be added. */
  canAdd: boolean;
  textStyle?: object;
};

export type AgentsRpc = {
  read(input: { targetRevision: string }): Promise<{ list: AgentList | null; pending: PendingAdd | null; unreadable?: boolean; added: AddedAgent | null }>;
  add(input: { targetRevision: string; plan: AgentPlan }): Promise<{ accepted: true }>;
  discard(input: { targetRevision: string }): Promise<{ message: string }>;
  archive(input: { targetRevision: string; agent: string; archived: boolean }): Promise<{ accepted: true }>;
};

/** Sharing defaults on until the owner turns it off. */
export type AgentForm = { name: string; role: string; instructions: string; harness: Harness; channel: string; firstChannelOnly?: boolean; share: boolean | null };
const emptyForm: AgentForm = { name: "", role: starterRoles[0]?.id ?? blankRole, instructions: "", harness: "codex", channel: "", share: null };

export type AgentsState = {
  targetRevision: string;
  /** The last confirmed read; null while unread, after a failed read, or when the CLI could not read your agents. */
  data: AgentList | null;
  pending: PendingAdd | null;
  /** A saved add exists on this host but could not be read; Discard is the way out. */
  unreadable: boolean;
  added: AddedAgent | null;
  /** The last read reached the plugin; `data` null then means your agents are unknown. */
  read: boolean;
  loading: boolean;
  failed: boolean;
  /** The agent chosen for archive or unarchive, or "". */
  selected: string;
  /** The archive or unarchive confirmation is showing. */
  confirming: boolean;
  form: AgentForm;
  /** Changes when the form is reset, so uncontrolled inputs start again. */
  formKey: number;
  reviewing: boolean;
  submitting: boolean;
  /** An add or archive was accepted; its end arrives through the global setup job. */
  awaitingJob: boolean;
  blocked: boolean;
  notice: Notice | null;
};

export function formPlan(form: AgentForm): AgentPlan {
  const share = form.share ?? true;
  return { name: form.name, role: form.role, instructions: form.instructions, harness: form.harness, channel_id: form.channel, share, ...(form.firstChannelOnly ? { firstChannelOnly: true } : {}) };
}

export function createAgentsController(rpc: AgentsRpc) {
  let state: AgentsState = {
    targetRevision: "",
    data: null,
    pending: null,
    unreadable: false,
    added: null,
    read: false,
    loading: false,
    failed: false,
    selected: "",
    confirming: false,
    form: emptyForm,
    formKey: 0,
    reviewing: false,
    submitting: false,
    awaitingJob: false,
    blocked: false,
    notice: null,
  };
  let channels: Channel[] = [];
  let generation = 0;
  let readQueued = false;
  let jobKey: string | null | undefined;
  // The job key when the action was sent, and whether it was seen running since.
  let acceptedJob: { key: string | null | undefined; sawRunning: boolean } | null = null;
  let active = true;
  const listeners = new Set<() => void>();
  const set = (patch: Partial<AgentsState>) => {
    state = { ...state, ...patch };
    listeners.forEach((listener) => listener());
  };
  const idle = () => active && !state.blocked && !state.loading && !state.submitting && !state.awaitingJob;

  const read = async () => {
    if (!active || state.blocked || state.loading || state.submitting || !state.targetRevision) {
      readQueued = true;
      return;
    }
    readQueued = false;
    const mine = ++generation;
    set({ loading: true });
    try {
      const { list, pending, unreadable, added } = await rpc.read({ targetRevision: state.targetRevision });
      if (mine !== generation) return;
      const selected = list?.agents.some(({ pubkey }) => pubkey === state.selected) ? state.selected : "";
      set({ data: list, pending, unreadable: !!unreadable, added, read: true, loading: false, failed: false, selected, confirming: false });
    } catch {
      if (mine !== generation) return;
      // Unknown, never absent: drop the stale view.
      set({ data: null, read: false, loading: false, failed: true, confirming: false });
    }
  };
  const drain = () => {
    if (readQueued && active && !state.blocked && !state.loading && !state.submitting) void read();
  };
  // `key` is the job key when the action was sent: a status reply that shows
  // its job's end can arrive before the reply that accepts it.
  const accepted = (key: string | null | undefined, patch: Partial<AgentsState>) => {
    acceptedJob = { key, sawRunning: false };
    set({ submitting: false, awaitingJob: true, ...patch });
  };
  const notAcknowledged = (message: string) => {
    set({ submitting: false, notice: { message, error: true } });
    readQueued = true;
    drain();
  };
  const submitPlan = async (plan: AgentPlan, retry: boolean) => {
    set({ submitting: true, notice: null });
    const mine = generation, key = jobKey;
    try {
      await rpc.add({ targetRevision: state.targetRevision, plan });
      if (mine !== generation) return;
      accepted(key, { reviewing: false, ...(retry ? {} : { form: { ...emptyForm }, formKey: state.formKey + 1 }) });
    } catch (error) {
      if (mine !== generation) return;
      notAcknowledged(error instanceof Error && error.message ? error.message : "The add was not acknowledged. Refresh before retrying.");
    }
  };

  return {
    getSnapshot: () => state,
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    /** Mirror the parent's props. Safe to call on every render. */
    configure(props: { targetRevision: string; blocked: boolean; job: Job | null; channels: Channel[] }) {
      channels = props.channels;
      const jobState = jobKeyOf(props.job);
      const finished = jobKey !== undefined && jobState !== jobKey && jobState !== "running";
      jobKey = jobState;
      active = true;
      if (props.blocked !== state.blocked) set({ blocked: props.blocked });
      if (props.targetRevision !== state.targetRevision) {
        generation += 1;
        acceptedJob = null;
        set({
          targetRevision: props.targetRevision,
          data: null, pending: null, unreadable: false, added: null, read: false, loading: false, failed: false,
          selected: "", confirming: false, form: { ...emptyForm }, formKey: state.formKey + 1,
          reviewing: false, submitting: false, awaitingJob: false, notice: null,
        });
        readQueued = true;
      }
      if (state.awaitingJob && acceptedJob) {
        if (jobState === "running") acceptedJob.sawRunning = true;
        else if (finished || acceptedJob.sawRunning || jobState !== acceptedJob.key) {
          acceptedJob = null;
          set({ awaitingJob: false });
          readQueued = true;
        }
      }
      // Other jobs (starter team, Agents in channels) can change your agents too.
      if (finished && !state.awaitingJob) readQueued = true;
      if (!state.read && !state.failed && !state.loading) readQueued = true;
      drain();
    },
    /** Also the explicit way out of an action whose job end was not seen. */
    refresh() {
      if (!active || state.blocked || state.loading || state.submitting) return;
      acceptedJob = null;
      set({ notice: null, confirming: false, awaitingJob: false });
      void read();
    },
    select(agent: string) {
      if (!idle() || (agent && !state.data?.agents.some(({ pubkey }) => pubkey === agent))) return;
      set({ selected: agent, confirming: false, notice: null });
    },
    /** Archive and unarchive need a confirmation naming the agent by name and key. */
    toggleArchive() {
      const agent = state.data?.agents.find(({ pubkey }) => pubkey === state.selected);
      if (!idle() || !agent || agent.archived === null) return;
      set({ confirming: true, notice: null });
    },
    async confirmArchive() {
      const agent = state.data?.agents.find(({ pubkey }) => pubkey === state.selected);
      if (!state.confirming || !idle() || !agent || agent.archived === null) return;
      set({ submitting: true, confirming: false, notice: null });
      const mine = generation, key = jobKey;
      try {
        await rpc.archive({ targetRevision: state.targetRevision, agent: agent.pubkey, archived: !agent.archived });
        if (mine !== generation) return;
        accepted(key, {});
      } catch {
        if (mine !== generation) return;
        notAcknowledged("The change was not acknowledged. Refresh to see the current state before retrying.");
      }
    },
    cancel() {
      if (state.confirming) set({ confirming: false });
    },
    edit(patch: Partial<AgentForm>) {
      if (!idle() || state.pending || state.unreadable || state.reviewing) return;
      set({ form: { ...state.form, ...patch }, notice: null });
    },
    /** Show the review, or the reason the plan cannot be added. */
    review() {
      if (!idle() || state.pending || state.unreadable) return;
      const refusal = planRefusal(formPlan(state.form), state.data?.agents ?? null, channels);
      if (refusal) set({ notice: { message: refusal, error: true } });
      else set({ reviewing: true, notice: null });
    },
    back() {
      if (state.reviewing && !state.submitting) set({ reviewing: false });
    },
    async add() {
      if (!idle() || !state.reviewing || state.pending || state.unreadable) return;
      const plan = formPlan(state.form);
      if (planRefusal(plan, state.data?.agents ?? null, channels)) return set({ reviewing: false });
      await submitPlan(plan, false);
    },
    /** Retry the saved add as it is: the same agent key, welcome and start request. */
    async retry() {
      if (!idle() || !state.pending) return;
      await submitPlan(state.pending.plan, true);
    },
    async discard() {
      if (!idle() || (!state.pending && !state.unreadable)) return;
      set({ submitting: true, notice: null });
      const mine = generation;
      try {
        const { message } = await rpc.discard({ targetRevision: state.targetRevision });
        if (mine !== generation) return;
        set({ submitting: false, pending: null, unreadable: false, notice: { message, error: false } });
        readQueued = true;
        drain();
      } catch {
        if (mine !== generation) return;
        notAcknowledged("The saved add could not be discarded. Refresh and retry.");
      }
    },
    /** Fence in-flight results after unmount; a later configure() resumes. */
    dispose() {
      active = false;
      generation += 1;
      if (state.loading) {
        state = { ...state, loading: false };
        readQueued = true;
      }
      if (state.submitting) state = { ...state, submitting: false, awaitingJob: true };
    },
  };
}

export type AgentsController = ReturnType<typeof createAgentsController>;

const roleLabel = (role: string) => (role === blankRole ? "Blank role, with your own instructions" : role);
const harnessLabel = (harness: string) => harnesses.find(({ id }) => id === harness)?.label ?? harness;
const channelLabel = (channels: Channel[], id: string) => {
  const channel = channels.find(({ channel_id }) => channel_id === id);
  if (!channel) return "the chosen channel";
  return channels.filter(({ name }) => name === channel.name).length > 1 ? `#${channel.name} (${id})` : `#${channel.name || id}`;
};
const yesNo = (value: boolean | null, yes: string, no: string) => (value === null ? "unknown" : value ? yes : no);

/** Pure view of a snapshot. Uses no hooks. */
export function AgentsView({
  snapshot,
  controller,
  channels,
  canAdd,
  textStyle,
}: {
  snapshot: AgentsState;
  controller: AgentsController;
  channels: Channel[];
  canAdd: boolean;
  textStyle?: object;
}) {
  const { data, pending, unreadable, added, loading, failed, blocked, submitting, awaitingJob, confirming, form, reviewing, notice } = snapshot;
  const locked = blocked || loading || submitting || awaitingJob;
  const agents = data?.agents ?? [];
  const selected = agents.find(({ pubkey }) => pubkey === snapshot.selected);
  const label = (agent: { name: string; pubkey: string }) =>
    agents.filter(({ name }) => name === agent.name).length > 1 ? keyedName(agent) : agent.name || keyedName(agent);
  const plan = formPlan(form);
  const instructions = planInstructions(plan);
  const archivedSameName = data ? archivedNamesakes(form.name, data.agents) : [];
  return (
    <SettingsSection title="Your agents">
      <SettingsCard>
        <SettingsRow label="Add one agent" hint={`Create a single new agent with a starter role or your own instructions. ${pickupWait}`} />
        {unreadable ? (
          <>
            <SettingsRow
              label="A saved add on this host could not be read."
              error="Discard it to add agents again. An agent it created stays and is listed under Your agents, where you can archive it."
            />
            <SettingsAction label="Forget the unreadable saved add" actionLabel="Discard" disabled={locked} onPress={() => void controller.discard()} />
          </>
        ) : !canAdd ? (
          <SettingsRow label="Complete daemon setup and gateway admission above to add an agent." />
        ) : pending ? (
          <>
            <SettingsRow
              label={`An add of ${pending.plan.name.trim()} in ${channelLabel(channels, pending.plan.channel_id)} is saved on this host.`}
              hint={pending.agent ? `Its agent key is ${pending.agent}. Retry reuses it.` : pending.sent ? "An attempt may have started. Retry reuses the same agent key, so it never creates a second agent." : "Nothing was sent yet."}
              error={pending.error ?? undefined}
            />
            <SettingsAction label={`Retry adding ${pending.plan.name.trim()} as it was reviewed`} actionLabel="Retry add" disabled={locked} onPress={() => void controller.retry()} />
            <SettingsAction
              label="Forget this saved add. Anything it created stays and is listed under Your agents."
              actionLabel="Discard"
              disabled={locked}
              onPress={() => void controller.discard()}
            />
          </>
        ) : reviewing ? (
          <>
            <SettingsRow label={`Review: add ${form.name.trim()}`} hint={addSteps(form.name.trim(), channelLabel(channels, form.channel), plan.share, plan.firstChannelOnly)} />
            <SettingsRow label={`Role: ${roleLabel(form.role)}. Harness: ${harnessLabel(form.harness)}.`} hint={instructions ? `Instructions: ${instructions}` : "No instructions."} />
            {archivedSameName.length > 0 && (
              <SettingsRow label={`Archived agents with this name stay archived and separate: ${archivedSameName.map(keyedName).join("; ")}.`} />
            )}
            {plan.share && <SettingsRow label={sharedMeaning} />}
            <SettingsRow label={pickupWait} />
            <SettingsAction label="Create and start this agent with your owner key" actionLabel={`Add ${form.name.trim()}`} disabled={locked} onPress={() => void controller.add()} />
            <SettingsAction label="Go back to the form without adding" actionLabel="Edit" disabled={locked} onPress={() => controller.back()} />
          </>
        ) : channels.length === 0 ? (
          <SettingsRow label="You post in no active stream or forum channel, and a new agent starts in one. Deploy a starter team or join a channel, then refresh Ghost Kitchen access." />
        ) : (
          <>
            <SettingsInput
              key={`agent-name-${snapshot.formKey}`}
              label="Name"
              hint={`Teammates see this name. Include your handle, for example yourhandle-reviewer. At most ${maxAgentNameChars} characters.`}
              initialValue={form.name}
              placeholder="yourhandle-reviewer"
              disabled={locked}
              onChangeText={(name: string) => controller.edit({ name })}
            />
            <SettingsSelect
              label="Role"
              value={form.role}
              disabled={locked}
              onValueChange={(role: string) => controller.edit({ role })}
              options={[
                ...starterRoles.map(({ id }) => ({ label: `Starter role: ${id}`, value: id })),
                { label: "Blank role, with your own instructions", value: blankRole },
              ]}
            />
            {form.role === blankRole ? (
              <SettingsRow label="Instructions" hint={`At most ${maxInstructionsBytes} bytes.`}>
                <TextInput
                  key={`agent-instructions-${snapshot.formKey}`}
                  accessibilityLabel="Instructions for the new agent"
                  value={form.instructions}
                  style={[textStyle, { minHeight: 96, width: "100%", textAlignVertical: "top" }]}
                  multiline
                  editable={!locked}
                  onChangeText={(text: string) => controller.edit({ instructions: text })}
                />
              </SettingsRow>
            ) : (
              <SettingsRow label="This role's instructions" hint={instructions ?? ""} />
            )}
            <SettingsSelect
              label="Channel for its first start"
              hint="The agent joins this channel and answers a welcome there once, so later mentions can start it."
              value={form.channel}
              disabled={locked}
              onValueChange={(channel: string) => controller.edit({ channel, share: null })}
              options={[
                { label: "Choose a channel", value: "" },
                ...channels.map(({ channel_id }) => ({ label: channelLabel(channels, channel_id), value: channel_id })),
              ]}
            />
            <SettingsSelect<Harness>
              label="Harness" hint="Choose the runtime that executes this role in the Sandbox. It needs a compatible account."
              value={form.harness}
              disabled={locked}
              onValueChange={(harness: Harness) => controller.edit({ harness })}
              options={harnesses.map(({ id, label }) => ({ label, value: id }))}
            />
            <SettingsSwitch label="Add to all my channels" hint="All active streams and forums where you can post are included by default. Archived channels, direct messages and read-only channels are excluded. Turn off for just the first channel." value={!form.firstChannelOnly} disabled={locked} onValueChange={value => controller.edit({ firstChannelOnly: !value })} />
            {form.channel && <SettingsRow label={form.firstChannelOnly
              ? `Only ${channelLabel(channels, form.channel)}. All other channels excluded.`
              : `All eligible channels · starts in ${channelLabel(channels, form.channel)}.`} />}
            {form.channel && (
              <SettingsSwitch
                label="Share in the channels it joins"
                value={plan.share}
                hint={plan.share ? sharedMeaning : privateMeaning}
                disabled={locked}
                onValueChange={(share) => controller.edit({ share })}
              />
            )}
            <SettingsAction label="Check the name and review what will be created" actionLabel="Review" disabled={locked} onPress={() => controller.review()} />
          </>
        )}
        {added && !pending && !unreadable && (
          <>
            <SettingsRow
              label={`Added ${keyedName(added)} with ${harnessLabel(added.harness)}.`}
              hint={`Key ${added.pubkey}. It joined ${channelLabel(channels, added.channel_id)}${added.shared ? ", is shared there for teammate access," : " as a private member"} and started there. ${pickupWait}`}
            />
            <SettingsRow label="To place it in more channels or share it with a channel, use Agents in channels below. To change its harness, model or instructions, use Agent settings." />
          </>
        )}
      </SettingsCard>
      <SettingsCard>
        <SettingsRow
          label="Agents you list whose profile names you as their owner. Archive hides an agent from pickers; it does not stop it."
          hint="Archived agents keep running, posting, their channels, their sharing and their Sandbox manager registration. Retiring an agent, which would also remove its registration, needs a Sandbox manager change and is not offered here."
        />
        <SettingsAction
          label={loading ? "Reading your agents from the relay…" : "Re-read your agents from the relay"}
          actionLabel="Refresh"
          disabled={blocked || loading || submitting}
          onPress={() => controller.refresh()}
        />
        {(failed || (snapshot.read && !data)) && (
          <SettingsRow label="Your agents: unknown." error="The last read failed, so no agent is shown as archived or not. Refresh to retry." />
        )}
        {awaitingJob && <SettingsRow label="Wait for the setup job to finish; Your agents then re-reads the relay." />}
        {data?.warnings.map((warning) => <SettingsRow key={warning} label={warning} />)}
        {data && agents.length === 0 && <SettingsRow label="No agents were found whose profile names you as their owner." />}
        {agents.length > 0 && (
          <SettingsSelect
            label="Agent"
            value={snapshot.selected}
            disabled={locked || confirming}
            onValueChange={(value: string) => controller.select(value)}
            options={[
              { label: "Choose an agent to archive or unarchive", value: "" },
              ...agents.map((agent) => ({
                label: `${label(agent)}${agent.archived === true ? " · archived" : agent.archived === null ? " · archive state unknown" : ""}`,
                value: agent.pubkey,
              })),
            ]}
          />
        )}
        {selected && (
          <>
            <SettingsRow
              label={`${label(selected)}: ${selected.archived === null ? "archive state unknown" : selected.archived ? "archived" : "not archived"}`}
              hint={`Key ${selected.pubkey}. In ${selected.channels} ${selected.channels === 1 ? "channel" : "channels"}. Registered with your Sandbox manager: ${yesNo(selected.registered, "yes", "no")}.`}
            />
            {confirming ? (
              <>
                <SettingsRow
                  label={`${selected.archived ? "Unarchive" : "Archive"} ${selected.name || "this agent"}, key ${selected.pubkey}?`}
                  hint={selected.archived ? unarchiveEffects(selected.name || "it") : archiveEffects(selected.name || "it")}
                />
                <SettingsAction
                  label={`Confirm with your owner key, then re-read the relay's archive list`}
                  actionLabel={selected.archived ? `Unarchive ${keyedName(selected)}` : `Archive ${keyedName(selected)}`}
                  disabled={locked}
                  onPress={() => void controller.confirmArchive()}
                />
                <SettingsAction label="Go back without changing anything" actionLabel="Cancel" disabled={locked} onPress={() => controller.cancel()} />
              </>
            ) : (
              <SettingsAction
                label={selected.archived === null ? "Refresh to read whether this agent is archived" : selected.archived ? "Show this agent in pickers again" : "Hide this agent from pickers"}
                actionLabel={selected.archived ? "Unarchive…" : "Archive…"}
                disabled={locked || selected.archived === null}
                onPress={() => controller.toggleArchive()}
              />
            )}
          </>
        )}
      </SettingsCard>
      {notice && <SettingsRow label={notice.error ? "Your agents needs attention." : notice.message} error={notice.error ? notice.message : undefined} />}
    </SettingsSection>
  );
}

/** A controller configured with the first props, so the first render is correct. */
export function startAgents(rpc: AgentsRpc, props: Parameters<AgentsController["configure"]>[0]) {
  const controller = createAgentsController(rpc);
  controller.configure(props);
  return controller;
}

/** "Your agents" for an admitted, configured owner host; one controller per target. */
export function Agents(props: AgentsProps) {
  return <TargetAgents key={props.targetRevision} {...props} />;
}

function TargetAgents({ targetRevision, disabled, job, channels, canAdd, textStyle }: AgentsProps) {
  const read = useRpc(agentsRead);
  const add = useRpc(agentsAdd);
  const discard = useRpc(agentsDiscard);
  const archive = useRpc(agentsArchive);
  const calls = useRef({ read, add, discard, archive });
  calls.current = { read, add, discard, archive };
  const blocked = disabled || job?.phase === "running";
  const [controller] = useState(() =>
    startAgents(
      {
        read: (input) => calls.current.read(input),
        add: (input) => calls.current.add(input),
        discard: (input) => calls.current.discard(input),
        archive: (input) => calls.current.archive(input),
      },
      { targetRevision, blocked, job, channels },
    ),
  );
  useEffect(() => controller.configure({ targetRevision, blocked, job, channels }));
  useEffect(() => () => controller.dispose(), [controller]);
  const snapshot = useSyncExternalStore(controller.subscribe, controller.getSnapshot, controller.getSnapshot);
  return <AgentsView snapshot={snapshot} controller={controller} channels={channels} canAdd={canAdd} textStyle={textStyle} />;
}
