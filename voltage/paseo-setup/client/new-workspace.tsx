import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import { useRpc } from "@getpaseo/plugin/client";
import { SettingsAction, SettingsCard, SettingsInput, SettingsRow, SettingsSection, SettingsSelect, SettingsSwitch } from "@getpaseo/plugin/client/ui";
import {
  agentGroups,
  channelAgentReasonMessage,
  channelAgentStates,
  channelAgentsRead,
  maxChannelAgentChanges,
  pairNeedsChange,
  pairView,
  privateMeaning,
  sharedMeaning,
  type ChannelAgentResult,
  type ChannelAgentState,
  type ChannelAgentsSnapshot,
} from "../shared/channel-agents";
import {
  canonicalChannelName,
  channelEditable,
  channelNameError,
  maxDescriptionChars,
  newWorkspaceApply,
  newWorkspaceCheck,
  newWorkspaceDiscard,
  newWorkspaceRead,
  ownerNotice,
  visibilities,
  visibilityNotice,
  type NewWorkspacePlan,
  type PendingWorkspace,
  type StepName,
  type Visibility,
} from "../shared/new-workspace";
import { deriveSlug, parseSources, privacyNotice } from "../shared/workspaces";
import { agentLabel, channelLabel, daemonPickup as agentPickup } from "./channel-agents";
import { NewWorkspaceFields, planNewWorkspace } from "./workspace-form";
import { daemonPickup } from "./workspaces";
import { jobKeyOf, type SetupJob as Job } from "../shared/contracts";

type Notice = { message: string; error: boolean };
type Workspace = { slug: string; channel: string; directory: string };

/** Choice value for creating a channel instead of using an existing one. */
export const newChannel = "\0new";

export type NewWorkspaceProps = {
  targetRevision: string;
  disabled: boolean;
  job: Job | null;
  /** The owner's workspaces, for name collisions before the server check. */
  workspaces: Workspace[];
  textStyle?: object;
  /** Open the form with this channel chosen; a new serial asks again. */
  request?: TeamRequest | null;
};

/** The team channel step's ask to open the form for a channel. */
export type TeamRequest = { channel: string; workspaceName: string; serial: number };

export type NewWorkspaceRpc = {
  read(input: { targetRevision: string }): Promise<{ pending: PendingWorkspace | null; completed: PendingWorkspace | null }>;
  agents(input: { targetRevision: string }): Promise<{ snapshot: ChannelAgentsSnapshot }>;
  check(input: { targetRevision: string; plan: NewWorkspacePlan }): Promise<{ refusal: string | null }>;
  apply(input: { targetRevision: string; plan: NewWorkspacePlan }): Promise<{ accepted: true }>;
  discard(input: { targetRevision: string }): Promise<{ message: string }>;
};

export type NewWorkspaceForm = {
  /** `newChannel` or an existing channel ID. */
  channel: string;
  name: string;
  visibility: Visibility;
  description: string;
  workspaceName: string;
  sourceText: string;
  /**
   * Chosen states, keyed by agent key. Never confirmed state. For an agent
   * not in the channel yet, any state but "absent" means add it, and
   * `share` decides whether it is shared.
   */
  agents: Record<string, ChannelAgentState>;
  /** Share the agents you add; null follows the channel's default. */
  share: boolean | null;
};

export type NewWorkspaceState = {
  targetRevision: string;
  blocked: boolean;
  /** A saved plan with steps not confirmed done; null when none or unread. */
  pending: PendingWorkspace | null;
  /** The last plan whose every step was confirmed. */
  completed: PendingWorkspace | null;
  /** The saved plan could not be read: unknown, so only Discard is offered. */
  failed: boolean;
  /** Owner channels and agents; null while unread or after a failed read. */
  agents: ChannelAgentsSnapshot | null;
  agentsFailed: boolean;
  loading: boolean;
  view: "closed" | "editing" | "reviewing" | "discarding";
  form: NewWorkspaceForm;
  /** Changes when the text inputs restart from `form`. */
  formKey: number;
  /** The checked plan the review shows; Apply sends exactly this. */
  reviewed: NewWorkspacePlan | null;
  working: boolean;
  /** Apply was accepted; its end arrives through the global setup job. */
  awaitingJob: boolean;
  notice: Notice | null;
};

const emptyForm = (): NewWorkspaceForm => ({
  channel: newChannel, name: "", visibility: "private", description: "", workspaceName: "", sourceText: "", agents: {}, share: null,
});

/**
 * The form a saved plan was applied from, so a retry edits only what is not
 * done. The share switch follows the agents the plan adds to the channel,
 * judged against `snapshot` in `channel` ("" for a channel not created yet).
 */
export function formFromPlan(plan: NewWorkspacePlan, snapshot: ChannelAgentsSnapshot | null = null, channel = ""): NewWorkspaceForm {
  // An agent counts as added unless the channel is known to have it already.
  const added = plan.agents.filter(({ agent }) => {
    const now = channel && snapshot ? pairView(snapshot, channel, agent).state : "absent";
    return now !== "private" && now !== "shared";
  });
  return {
    ...(plan.channel.mode === "new"
      ? { channel: newChannel, name: plan.channel.name, visibility: plan.channel.visibility, description: plan.channel.description }
      : { channel: plan.channel.channel_id, name: "", visibility: "private" as const, description: "" }),
    workspaceName: plan.workspace.name,
    sourceText: plan.workspace.sources.join("\n"),
    agents: Object.fromEntries(plan.agents.map(({ agent, state }) => [agent, state])),
    // Keep the reviewed sharing of the agents it adds; they all share one choice.
    share: added.some(({ state }) => state === "shared") ? true : added.length ? false : null,
  };
}

/**
 * The channel agent choices are judged against: an existing channel, or a new
 * channel once it is created; "" before then.
 */
const targetChannel = (form: NewWorkspaceForm, pending: PendingWorkspace | null) =>
  pending?.steps.channel === "done" ? pending.channel_id : form.channel === newChannel ? "" : form.channel;

/** Agent changes the form asks for. Against a channel that exists, only those that change something. */
export function chosenAgents(form: NewWorkspaceForm, snapshot: ChannelAgentsSnapshot | null, pending: PendingWorkspace | null = null): NewWorkspacePlan["agents"] {
  const channel = targetChannel(form, pending);
  const added = (form.share ?? false) ? "shared" : "private";
  return Object.entries(form.agents)
    .filter((entry): entry is [string, "private" | "shared"] => entry[1] !== "absent")
    .map(([agent, state]): [string, "private" | "shared"] => {
      // An agent not in the channel yet is added as the share choice says.
      const now = channel && snapshot ? pairView(snapshot, channel, agent).state : "absent";
      return [agent, now === "absent" ? added : state];
    })
    .filter(([agent, state]) => !channel || !snapshot || pairNeedsChange(pairView(snapshot, channel, agent), state))
    .map(([agent, state]) => ({ agent, state }));
}

export function formPlan(form: NewWorkspaceForm, snapshot: ChannelAgentsSnapshot | null, pending: PendingWorkspace | null = null): NewWorkspacePlan {
  return {
    channel:
      form.channel === newChannel
        ? { mode: "new", name: form.name, visibility: form.visibility, description: form.description.trim() }
        : { mode: "existing", channel_id: form.channel },
    workspace: { name: form.workspaceName.trim(), sources: parseSources(form.sourceText).sources },
    agents: chosenAgents(form, snapshot, pending),
  };
}

/** Why the form cannot be reviewed yet, or null. The server checks again before anything is written. */
export function formRefusal(form: NewWorkspaceForm, workspaces: readonly Workspace[], pending: PendingWorkspace | null) {
  if (form.channel === newChannel && channelEditable(pending)) {
    const name = channelNameError(form.name);
    if (name) return name;
    if ([...form.description.trim()].length > maxDescriptionChars)
      return `Use a channel description of at most ${maxDescriptionChars} characters.`;
  }
  if (pending?.steps.workspace !== "done") {
    const channel = pending?.channel_id ?? targetChannel(form, null);
    const plan = planNewWorkspace(form.workspaceName, form.sourceText, channel, workspaces);
    if (!plan.slug) return form.workspaceName.trim() ? plan.refusal : "Enter a workspace name.";
    if (plan.existing && !pending) return `This channel already has the workspace ${plan.existing.directory}. Choose another name, or prepare it in First workspace.`;
    if (plan.refusal) return plan.refusal;
  }
  if (chosenAgents(form, null).length > maxChannelAgentChanges) return `Add at most ${maxChannelAgentChanges} agents at once.`;
  return null;
}

const message = (error: unknown, fallback: string) =>
  error instanceof Error && error.message ? error.message.slice(0, 600) : fallback;

export function createNewWorkspaceController(rpc: NewWorkspaceRpc) {
  let state: NewWorkspaceState = {
    targetRevision: "",
    blocked: false,
    pending: null,
    completed: null,
    failed: false,
    agents: null,
    agentsFailed: false,
    loading: false,
    view: "closed",
    form: emptyForm(),
    formKey: 0,
    reviewed: null,
    working: false,
    awaitingJob: false,
    notice: null,
  };
  let generation = 0;
  let readQueued = false;
  let requestSerial: number | undefined;
  let jobKey: string | null | undefined;
  // The job key when the apply was sent (a status reply that shows its job's
  // end can arrive before the reply that accepts it), and whether it was seen
  // running since.
  let applyJob: { key: string | null | undefined; sawRunning: boolean } | null = null;
  let active = true;
  const listeners = new Set<() => void>();
  const set = (patch: Partial<NewWorkspaceState>) => {
    state = { ...state, ...patch };
    listeners.forEach((listener) => listener());
  };
  const idle = () => active && !state.blocked && !state.loading && !state.working && !state.awaitingJob;

  const read = async () => {
    if (!active || state.blocked || state.loading || state.working || !state.targetRevision) {
      readQueued = true;
      return;
    }
    readQueued = false;
    const mine = ++generation;
    const { targetRevision } = state;
    set({ loading: true });
    let saved: Awaited<ReturnType<NewWorkspaceRpc["read"]>> | null = null;
    let failure: string | null = null;
    try {
      saved = await rpc.read({ targetRevision });
    } catch (error) {
      failure = message(error, "The saved progress of a new workspace could not be read. It is unknown, not absent.");
    }
    if (mine !== generation) return;
    let agents: ChannelAgentsSnapshot | null = null;
    try {
      agents = (await rpc.agents({ targetRevision })).snapshot;
    } catch {
      agents = null;
    }
    if (mine !== generation) return;
    // A plan that is no longer pending cannot be edited or reviewed.
    const view = state.view !== "closed" && (state.pending && !saved?.pending) ? "closed" : state.view;
    set({
      loading: false,
      failed: !!failure,
      pending: saved?.pending ?? null,
      completed: saved?.completed ?? null,
      agents,
      agentsFailed: !agents,
      view: failure ? "closed" : view,
      ...(failure ? { notice: { message: failure, error: true } } : {}),
    });
  };
  const drain = () => {
    if (readQueued && active && !state.blocked && !state.loading && !state.working) void read();
  };

  const submit = async (plan: NewWorkspacePlan) => {
    if (!idle()) return;
    const mine = generation, key = jobKey;
    set({ working: true, notice: null });
    try {
      await rpc.apply({ targetRevision: state.targetRevision, plan });
      if (mine !== generation) return;
      applyJob = { key, sawRunning: false };
      set({ working: false, awaitingJob: true, view: "closed", reviewed: null, completed: null });
    } catch (error) {
      if (mine !== generation) return;
      set({ working: false, notice: { message: message(error, "The apply was not acknowledged. Refresh to see what holds before retrying."), error: true } });
      readQueued = true;
      drain();
    }
  };

  // Only fresh, explicit creates and joins propose a team. Never reconstruct
  // a saved choice from the current roster, even when the choice was empty.
  function teamDefaults(channel: string) {
    const data = state.agents;
    const agents: Record<string, ChannelAgentState> = {};
    for (const { pubkey } of data?.agents ?? []) {
      const pair = data && channel !== newChannel ? pairView(data, channel, pubkey) : null;
      if (!pair || (pair.state === "absent" && pair.listed === false && pair.shared === false)) agents[pubkey] = "private";
    }
    return { agents, share: false };
  }

  /** Open a fresh form with an existing channel chosen, as the team channel step asks. */
  const startWith = (channel: string, workspaceName = "") => {
    if (state.pending || state.failed)
      return set({ notice: { message: "Finish or discard the unfinished new workspace first, then set up the team channel again.", error: true } });
    if (state.view !== "closed")
      return set({ notice: { message: "Finish or cancel the open New workspace form first, then set up the team channel again.", error: true } });
    if (!idle()) return set({ notice: { message: "Wait for the current Ghost Kitchen request to finish, then set up the team channel again.", error: true } });
    set({
      view: "editing",
      form: { ...emptyForm(), ...teamDefaults(channel), channel, workspaceName },
      formKey: state.formKey + 1,
      reviewed: null,
      completed: null,
      notice: null,
    });
  };

  return {
    getSnapshot: () => state,
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    /** Mirror the parent's props. Safe to call on every render. */
    configure(props: { targetRevision: string; blocked: boolean; job: Job | null; request?: TeamRequest | null }) {
      const jobState = jobKeyOf(props.job);
      const finished = jobKey !== undefined && jobState !== jobKey && jobState !== "running";
      jobKey = jobState;
      active = true;
      if (props.blocked !== state.blocked) set({ blocked: props.blocked });
      if (props.targetRevision !== state.targetRevision) {
        generation += 1;
        applyJob = null;
        set({
          targetRevision: props.targetRevision, pending: null, completed: null, failed: false, agents: null, agentsFailed: false,
          loading: false, view: "closed", form: emptyForm(), formKey: state.formKey + 1, reviewed: null, working: false,
          awaitingJob: false, notice: null,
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
      // Other setup jobs can create workspaces or change channels and agents.
      if (finished && !state.awaitingJob) readQueued = true;
      if (!state.loading && !state.failed && !state.agents && !state.agentsFailed) readQueued = true;
      drain();
      // The team channel step asks once per serial; a request seen at the
      // first configure is from before this form existed and never replays.
      if (props.request !== undefined) {
        const serial = props.request?.serial ?? 0;
        if (requestSerial !== undefined && props.request && serial !== requestSerial)
          startWith(props.request.channel, props.request.workspaceName);
        requestSerial = serial;
      }
    },
    /** Also the way out of an apply whose job end was not seen. */
    refresh() {
      if (!active || state.blocked || state.loading || state.working) return;
      applyJob = null;
      set({ notice: null, awaitingJob: false });
      void read();
    },
    /** Open the form: a fresh one, or the saved plan with its done steps locked. */
    start() {
      if (!idle() || state.failed) return;
      const { pending } = state;
      // A saved plan's added agents are judged in the channel it uses.
      const channel = pending && targetChannel(formFromPlan(pending.plan), pending);
      set({
        view: "editing",
        form: pending ? formFromPlan(pending.plan, state.agents, channel ?? "") : { ...emptyForm(), ...teamDefaults(newChannel) },
        formKey: state.formKey + 1,
        reviewed: null,
        completed: null,
        notice: null,
      });
    },
    startWith,
    edit(patch: Partial<Omit<NewWorkspaceForm, "agents">>) {
      if (state.view !== "editing" || state.working) return;
      // A saved plan keeps its channel choice.
      if (patch.channel !== undefined && state.pending) return;
      set({ form: { ...state.form, ...patch, ...(patch.channel !== undefined && patch.channel !== state.form.channel ? teamDefaults(patch.channel) : {}) } });
    },
    chooseAgent(agent: string, desired: ChannelAgentState) {
      if (state.view !== "editing" || state.working || !state.agents?.agents.some(({ pubkey }) => pubkey === agent)) return;
      const agents = { ...state.form.agents };
      if (desired === "absent") delete agents[agent];
      else agents[agent] = desired;
      set({ form: { ...state.form, agents } });
    },
    /** Check the plan with the relay, then show what will be written. */
    async review(workspaces: readonly Workspace[]) {
      if (state.view !== "editing" || !idle()) return;
      const refusal = formRefusal(state.form, workspaces, state.pending);
      if (refusal) return set({ notice: { message: refusal, error: true } });
      const plan = formPlan(state.form, state.agents, state.pending);
      const mine = generation;
      set({ working: true, notice: null });
      try {
        const checked = await rpc.check({ targetRevision: state.targetRevision, plan });
        if (mine !== generation) return;
        set(checked.refusal
          ? { working: false, notice: { message: checked.refusal, error: true } }
          : { working: false, view: "reviewing", reviewed: plan });
      } catch (error) {
        if (mine !== generation) return;
        set({ working: false, notice: { message: message(error, "Could not check this new workspace. Nothing was written; retry."), error: true } });
      }
    },
    back() {
      if (state.view === "reviewing" || state.view === "discarding") set({ view: state.view === "discarding" ? "closed" : "editing", reviewed: null });
    },
    apply() {
      if (state.view === "reviewing" && state.reviewed) void submit(state.reviewed);
    },
    /** Retry the saved plan as reviewed; steps already done are skipped. */
    retry() {
      if (state.pending && state.view === "closed") void submit(state.pending.plan);
    },
    cancel() {
      if (!state.working) set({ view: "closed", reviewed: null, notice: null });
    },
    askDiscard() {
      if (idle() && (state.pending || state.failed)) set({ view: "discarding", notice: null });
    },
    async confirmDiscard() {
      if (state.view !== "discarding" || !idle()) return;
      const mine = generation;
      set({ working: true });
      try {
        const { message: done } = await rpc.discard({ targetRevision: state.targetRevision });
        if (mine !== generation) return;
        set({ working: false, view: "closed", pending: null, failed: false, form: emptyForm(), formKey: state.formKey + 1, notice: { message: done, error: false } });
      } catch (error) {
        if (mine !== generation) return;
        set({ working: false, notice: { message: message(error, "Discarding was not confirmed. Refresh to see what holds."), error: true } });
      }
      readQueued = true;
      drain();
    },
    /** Fence in-flight results after unmount; a later configure() resumes. */
    dispose() {
      active = false;
      generation += 1;
      if (state.loading || state.working) {
        state = { ...state, loading: false, working: false };
        readQueued = true;
      }
    },
  };
}

export type NewWorkspaceController = ReturnType<typeof createNewWorkspaceController>;

const stepWords: Record<StepName, string> = { channel: "Channel", person: "Invited person", workspace: "Workspace", agents: "Agents" };

function planChannelName(plan: NewWorkspacePlan, pending: PendingWorkspace | null, snapshot: ChannelAgentsSnapshot | null) {
  if (pending?.created.channel) return `#${pending.created.channel.name}`;
  if (plan.channel.mode === "new") return `#${canonicalChannelName(plan.channel.name)}`;
  return snapshot ? channelLabel(snapshot, plan.channel.channel_id) : `channel ${plan.channel.channel_id}`;
}

function agentList(plan: NewWorkspacePlan, snapshot: ChannelAgentsSnapshot | null) {
  return plan.agents.map(({ agent, state }) => {
    const name = snapshot ? agentLabel(snapshot, agent) : `Agent ${agent.slice(0, 8)}`;
    return `${name} (${channelAgentStates.find(({ id }) => id === state)!.label})`;
  });
}

/** The three steps of a plan, in apply order, as the review and progress rows show them. */
export function planSteps(plan: NewWorkspacePlan, pending: PendingWorkspace | null, snapshot: ChannelAgentsSnapshot | null) {
  const channel = planChannelName(plan, pending, snapshot);
  const slug = pending?.created.slug ?? deriveSlug(plan.workspace.name) ?? plan.workspace.name;
  const sources = plan.workspace.sources.length
    ? `with ${plan.workspace.sources.length === 1 ? "1 source repository" : `${plan.workspace.sources.length} source repositories`}`
    : "with no source repositories";
  const agents = agentList(plan, snapshot);
  // A created channel is described as the relay confirmed it.
  const created = pending?.created.channel;
  const visibility = created?.visibility ?? (plan.channel.mode === "new" ? plan.channel.visibility : "private");
  return [
    {
      step: "channel" as const,
      label:
        plan.channel.mode === "new"
          ? `1. Create the ${visibility} channel ${channel} with your owner key. You become its owner.`
          : `1. Use the existing channel ${channel}. Its visibility and members stay as they are.`,
      hint:
        plan.channel.mode === "new"
          ? `${visibilityNotice(visibility, created?.name ?? plan.channel.name)}${plan.channel.description ? ` Description: ${plan.channel.description}` : " No description."}`
          : undefined,
    },
    {
      step: "workspace" as const,
      label: `2. Create the workspace ${slug} for ${channel} ${sources}, and add your hosted daemon's gateway to ${channel}.`,
      hint: `${privacyNotice}${plan.workspace.sources.length ? ` Sources: ${plan.workspace.sources.join(", ")}.` : ""}`,
    },
    {
      step: "agents" as const,
      label: agents.length ? `3. Add ${agents.join(", ")} to ${channel}.` : `3. Add no agents. You can add them later in Agents in channels.`,
      hint: agents.length ? `${privateMeaning} ${sharedMeaning}` : undefined,
    },
  ];
}

function stepStatus(pending: PendingWorkspace, step: StepName, results: ChannelAgentResult[] | null, snapshot: ChannelAgentsSnapshot | null) {
  const state = pending.steps[step];
  if (state === "done") {
    if (step === "channel" && pending.created.channel?.created === false)
      return { text: "Done: an earlier attempt created this channel; confirmed that you own it.", error: undefined };
    return { text: "Done, confirmed by a re-read.", error: undefined };
  }
  if (state === "pending") return { text: "Not done yet.", error: undefined };
  const failures = step === "agents" && results
    ? results.filter(({ ok }) => !ok).map((result) => {
        const agent = snapshot ? agentLabel(snapshot, result.agent) : `Agent ${result.agent.slice(0, 8)}`;
        return channelAgentReasonMessage(result.reason ?? "unconfirmed", agent, planChannelName(pending.plan, pending, snapshot));
      })
    : [];
  return { text: "Not done.", error: [pending.errors[step], ...failures].filter(Boolean).join(" ") || "Not confirmed." };
}

/** Pure view of a snapshot. Uses no hooks. */
export function NewWorkspaceView({
  snapshot,
  controller,
  workspaces,
  textStyle,
}: {
  snapshot: NewWorkspaceState;
  controller: NewWorkspaceController;
  workspaces: Workspace[];
  textStyle?: object;
}) {
  const { pending, completed, agents: data, form, view, working, awaitingJob, loading, blocked, notice } = snapshot;
  const locked = blocked || loading || working || awaitingJob;
  if (pending?.plan.approval)
    return <SettingsSection title="New workspace">
      <SettingsRow label="A hosted workspace approval is in progress" hint="Continue in Workspace requests in the Paseo sidebar." />
    </SettingsSection>;
  const channelDone = pending?.steps.channel === "done";
  const channelLocked = !channelEditable(pending);
  const workspaceDone = pending?.steps.workspace === "done";
  const creating = form.channel === newChannel;
  const plan = planNewWorkspace(form.workspaceName, form.sourceText, pending?.channel_id ?? targetChannel(form, null), workspaces);
  const refusal = view === "editing" ? formRefusal(form, workspaces, pending) : null;
  const typed = !!(form.name.trim() || form.workspaceName.trim() || form.sourceText.trim() || pending);
  const groups = data ? agentGroups(data) : { registered: [], unregistered: [] };
  const channel = targetChannel(form, pending);
  const share = form.share ?? false;
  return (
    <SettingsSection title="New workspace">
      <SettingsCard>
        <SettingsRow
          label="Start a project: a channel, its workspace on your hosted daemon, and the agents in it. Nothing is written until you review and apply."
          hint={daemonPickup}
        />
        <SettingsAction
          label={loading ? "Reading saved progress and your channels…" : "Re-read saved progress, channels and agents"}
          actionLabel="Refresh"
          disabled={blocked || loading || working}
          onPress={() => controller.refresh()}
        />
        {snapshot.failed && <SettingsRow label="New workspace progress: unknown." error="The saved progress on this host could not be read, so nothing is shown as done or not done." />}
        {snapshot.agentsFailed && !snapshot.failed && <SettingsRow label="Your channels and agents: unknown." error="They could not be read, so only a new channel is offered and no agent can be chosen. Refresh to retry." />}
        {awaitingJob && <SettingsRow label="Applying your new workspace. Wait for the setup job to finish; this section then re-reads." />}
        {view === "closed" && !pending && !snapshot.failed && (
          <SettingsAction label="Create a channel, its workspace and its agents" actionLabel="New workspace…" disabled={locked} onPress={() => controller.start()} />
        )}
      </SettingsCard>
      {pending && view === "closed" && (
        <SettingsCard>
          <SettingsRow label="This new workspace is not finished. Retry continues with the same channel and never creates a second one." />
          {planSteps(pending.plan, pending, data).map(({ step, label }) => {
            const status = stepStatus(pending, step, pending.agent_results, data);
            return <SettingsRow key={step} label={`${label} ${status.text}`} error={status.error} />;
          })}
          <SettingsAction label="Retry the steps that are not done, with the choices you reviewed" actionLabel="Retry" disabled={locked} onPress={() => controller.retry()} />
          <SettingsAction label="Change the steps that are not done, then review them again" actionLabel="Edit…" disabled={locked} onPress={() => controller.start()} />
          <SettingsAction label="Forget this new workspace; what it created stays" actionLabel="Discard…" disabled={locked} onPress={() => controller.askDiscard()} />
        </SettingsCard>
      )}
      {snapshot.failed && view === "closed" && (
        <SettingsCard>
          <SettingsAction label="Forget the saved progress on this host; what it created stays" actionLabel="Discard…" disabled={locked} onPress={() => controller.askDiscard()} />
        </SettingsCard>
      )}
      {view === "discarding" && (
        <SettingsCard>
          <SettingsRow
            label="Discard this new workspace?"
            hint="Ghost Kitchen Setup forgets its saved progress. Nothing is deleted: a channel or workspace it already created stays, and you can choose that channel as an existing channel later."
          />
          <SettingsAction label="Forget the saved progress of this new workspace" actionLabel="Discard" disabled={locked} onPress={() => void controller.confirmDiscard()} />
          <SettingsAction label="Keep the saved progress of this new workspace" actionLabel="Keep" disabled={working} onPress={() => controller.back()} />
        </SettingsCard>
      )}
      {completed && !pending && view === "closed" && (
        <SettingsCard>
          <SettingsRow label="Your new workspace is ready. Each step was confirmed by re-reading the relay." hint={agentPickup} />
          {planSteps(completed.plan, completed, data).map(({ step, label }) => (
            <SettingsRow key={step} label={`${label} ${stepStatus(completed, step, completed.agent_results, data).text}`} />
          ))}
        </SettingsCard>
      )}
      {view === "editing" && (
        <>
          <SettingsCard>
            <SettingsSelect
              label="Channel for the new workspace"
              value={form.channel}
              disabled={locked || !!pending}
              hint={pending ? "A saved new workspace keeps its channel choice. Discard it to choose another." : undefined}
              onValueChange={(value: string) => controller.edit({ channel: value })}
              options={[
                { label: "Create a new channel", value: newChannel },
                ...(data?.channels ?? []).map(({ channel_id }) => ({ label: channelLabel(data!, channel_id), value: channel_id })),
              ]}
            />
            {creating ? (
              <>
                <SettingsInput
                  key={`name-${snapshot.formKey}`}
                  label="Channel name"
                  hint={ownerNotice}
                  initialValue={form.name}
                  placeholder="For example payments"
                  disabled={locked || channelLocked}
                  onChangeText={(name: string) => controller.edit({ name })}
                />
                <SettingsSelect<Visibility>
                  label="Who can see the channel"
                  value={form.visibility}
                  disabled={locked || channelLocked}
                  hint={visibilityNotice(form.visibility, form.name)}
                  onValueChange={(visibility: Visibility) => controller.edit({ visibility })}
                  options={visibilities.map(({ id, label }) => ({ label, value: id }))}
                />
                <SettingsInput
                  key={`description-${snapshot.formKey}`}
                  label="Channel description (optional)"
                  hint="Everyone who can see the channel can read its description."
                  initialValue={form.description}
                  disabled={locked || channelLocked}
                  onChangeText={(description: string) => controller.edit({ description })}
                />
                {channelDone && <SettingsRow label={`${planChannelName(pending!.plan, pending, data)} is created, so its name, visibility and description stay as they are.`} />}
                {channelLocked && !channelDone && <SettingsRow label="An earlier create of this channel may have landed, so its name, visibility and description stay as sent until Retry confirms the channel. Discard to choose others." />}
              </>
            ) : (
              <SettingsRow
                label={`The workspace uses ${data ? channelLabel(data, channel) : channel}. Its visibility and members stay as they are, apart from what you add here.`}
                hint={data?.channels.find(({ channel_id }) => channel_id === channel)?.private
                  ? "It is private: only its members can see its name and members."
                  : "It is open: everyone in this Ghost Kitchen community can see its name and members."}
              />
            )}
          </SettingsCard>
          <SettingsCard>
            {workspaceDone ? (
              <SettingsRow label={`The workspace ${pending!.created.slug} is created with your hosted daemon's gateway, so it stays as it is.`} />
            ) : (
              <NewWorkspaceFields
                formKey={`workspace-${snapshot.formKey}`}
                initialName={form.workspaceName}
                plan={{ ...plan, existing: undefined, refusal: plan.existing && !pending ? `This channel already has the workspace ${plan.existing.directory}.` : plan.refusal }}
                sourceText={form.sourceText}
                disabled={locked}
                textStyle={textStyle}
                onName={(workspaceName: string) => controller.edit({ workspaceName })}
                onSources={(sourceText: string) => controller.edit({ sourceText })}
              />
            )}
          </SettingsCard>
          {data && data.agents.length > 0 && (
            <SettingsCard>
              <SettingsRow
                label={`Agents joining (${chosenAgents(form, data, pending).length})`}
                hint={`${privateMeaning} ${sharedMeaning} Change these later in Agents in channels.`}
              />
              <SettingsSwitch
                label="Share the agents you add"
                value={share}
                hint={share ? sharedMeaning : privateMeaning}
                disabled={locked}
                onValueChange={(value: boolean) => controller.edit({ share: value })}
              />
              {[...groups.registered, ...groups.unregistered].map(({ pubkey }) => {
                const name = agentLabel(data, pubkey);
                const unregistered = groups.unregistered.some((agent) => agent.pubkey === pubkey) ? " Not registered with your Sandbox manager." : "";
                const current = channel ? pairView(data, channel, pubkey) : { state: "absent" as const, listed: false, shared: false };
                if (current.state === null)
                  return <SettingsRow key={pubkey} label={name} hint="Now: unknown. Refresh to read it again; Agents in channels can change it later." />;
                if (current.state === "shared") return <SettingsRow key={pubkey} label={name} hint="Already shared with this channel." />;
                if (current.state === "absent") {
                  // Added agents follow the share switch.
                  const added = share ? "shared" : "private";
                  return (
                    <SettingsSelect<"absent" | "shared" | "private">
                      key={pubkey}
                      label={name}
                      value={(form.agents[pubkey] ?? "absent") === "absent" ? "absent" : added}
                      hint={unregistered.trim() || undefined}
                      disabled={locked}
                      onValueChange={(value) => controller.chooseAgent(pubkey, value === "absent" ? "absent" : added)}
                      options={[
                        { label: channelAgentStates[0].label, value: "absent" },
                        { label: share ? "Add, shared with channel" : "Add, private", value: added },
                      ]}
                    />
                  );
                }
                return (
                  <SettingsSelect<ChannelAgentState>
                    key={pubkey}
                    label={name}
                    value={form.agents[pubkey] ?? current.state}
                    hint={"Now: In channel, private." + unregistered}
                    disabled={locked}
                    onValueChange={(value: ChannelAgentState) => controller.chooseAgent(pubkey, value)}
                    options={channelAgentStates.slice(1).map(({ id, label }) => ({ label, value: id }))}
                  />
                );
              })}
            </SettingsCard>
          )}
          <SettingsCard>
            {/* Before anything is typed, the first missing field is a prompt, not an error. */}
            {refusal && (typed ? <SettingsRow label="Not ready to review." error={refusal} /> : <SettingsRow label={refusal} />)}
            <SettingsAction
              label="Check these choices with the relay, then review them before anything is written"
              actionLabel={working ? "Checking…" : "Review"}
              disabled={locked || !!refusal}
              onPress={() => void controller.review(workspaces)}
            />
            <SettingsAction label="Close the form without writing anything" actionLabel="Cancel" disabled={working} onPress={() => controller.cancel()} />
          </SettingsCard>
        </>
      )}
      {view === "reviewing" && snapshot.reviewed && (
        <SettingsCard>
          <SettingsRow label="Review. Nothing is written until you apply. Ghost Kitchen Setup then does these steps in order and confirms each one by re-reading the relay:" />
          {planSteps(snapshot.reviewed, pending, data).map(({ step, label, hint }) => (
            <SettingsRow key={step} label={pending?.steps[step] === "done" ? `${label} Already done.` : label} hint={hint} />
          ))}
          <SettingsAction label="Create these with your owner key" actionLabel="Apply" disabled={locked} onPress={() => controller.apply()} />
          <SettingsAction label="Go back and change these choices" actionLabel="Back" disabled={working} onPress={() => controller.back()} />
        </SettingsCard>
      )}
      {notice && <SettingsRow label={notice.error ? "New workspace needs attention." : notice.message} error={notice.error ? notice.message : undefined} />}
    </SettingsSection>
  );
}

/** A controller configured with the first props, so the first render is correct. */
export function startNewWorkspace(rpc: NewWorkspaceRpc, props: Parameters<NewWorkspaceController["configure"]>[0]) {
  const controller = createNewWorkspaceController(rpc);
  controller.configure(props);
  return controller;
}

/** "New workspace" for an admitted host with an admitted gateway, one controller per target. */
export function NewWorkspace(props: NewWorkspaceProps) {
  return <TargetNewWorkspace key={props.targetRevision} {...props} />;
}

function TargetNewWorkspace({ targetRevision, disabled, job, workspaces, textStyle, request }: NewWorkspaceProps) {
  const read = useRpc(newWorkspaceRead);
  const agents = useRpc(channelAgentsRead);
  const check = useRpc(newWorkspaceCheck);
  const apply = useRpc(newWorkspaceApply);
  const discard = useRpc(newWorkspaceDiscard);
  const calls = useRef({ read, agents, check, apply, discard });
  calls.current = { read, agents, check, apply, discard };
  const blocked = disabled || job?.phase === "running";
  const [controller] = useState(() =>
    startNewWorkspace(
      {
        read: (input) => calls.current.read(input),
        agents: (input) => calls.current.agents(input),
        check: (input) => calls.current.check(input),
        apply: (input) => calls.current.apply(input),
        discard: (input) => calls.current.discard(input),
      },
      { targetRevision, blocked, job, request: request ?? null },
    ),
  );
  useEffect(() => controller.configure({ targetRevision, blocked, job, request: request ?? null }));
  useEffect(() => () => controller.dispose(), [controller]);
  const snapshot = useSyncExternalStore(controller.subscribe, controller.getSnapshot, controller.getSnapshot);
  return <NewWorkspaceView snapshot={snapshot} controller={controller} workspaces={workspaces} textStyle={textStyle} />;
}
