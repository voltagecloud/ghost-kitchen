import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import { useRpc } from "@getpaseo/plugin/client";
import { SettingsAction, SettingsCard, SettingsInput, SettingsRow, SettingsSelect } from "@getpaseo/plugin/client/ui";
import {
  channelSettingsApply,
  channelSettingsChangesOf,
  channelSettingsCheck,
  channelSettingsMessage,
  channelSettingsRead,
  channelSettingsRefusal,
  noChannelSettingsChanges,
  type ChannelSettings,
  type ChannelSettingsChanges,
  type ChannelSettingsRequest,
  type ChannelSettingsResult,
} from "../shared/channel-settings";
import { jobKeyOf, type SetupJob as Job } from "../shared/contracts";

type Notice = { message: string; error: boolean };
type Archive = "keep" | "archive" | "unarchive";

export type ChannelSettingsRpc = {
  read(input: { targetRevision: string; channel: string }): Promise<{ settings: ChannelSettings; result: ChannelSettingsResult | null }>;
  check(input: { targetRevision: string; channel: string; request: ChannelSettingsRequest }): Promise<{
    settings: ChannelSettings;
    changes: ChannelSettingsChanges;
    taken: boolean | null;
  }>;
  apply(input: { targetRevision: string; channel: string; request: ChannelSettingsRequest }): Promise<{ accepted: true }>;
};

export type ChannelSettingsState = {
  targetRevision: string;
  channel: string;
  /** The last confirmed read of `channel`; null while unread or after a failed read. */
  data: ChannelSettings | null;
  result: ChannelSettingsResult | null;
  loading: boolean;
  failed: boolean;
  /** The owner's edits, not the relay's state. */
  name: string;
  description: string;
  archive: Archive;
  /** Bumped to reset the inputs to `name` and `description`. */
  formKey: number;
  checking: boolean;
  /** The checked change awaiting confirmation. */
  review: { changes: ChannelSettingsChanges; taken: boolean | null; request: ChannelSettingsRequest } | null;
  applying: boolean;
  awaitingJob: boolean;
  blocked: boolean;
  notice: Notice | null;
};

const label = (name: string) => `#${name}`;
const list = (items: string[]) =>
  items.length <= 1 ? (items[0] ?? "") : `${items.slice(0, -1).join(", ")} and ${items[items.length - 1]}`;

/** The request the owner's edits make: only fields that differ from the read. */
export function requestOf(state: Pick<ChannelSettingsState, "data" | "name" | "description" | "archive">): ChannelSettingsRequest {
  const { data } = state;
  if (!data) return {};
  const request: ChannelSettingsRequest = {};
  const changes = channelSettingsChangesOf(data, { name: state.name, description: state.description });
  if (changes.name !== null) request.name = state.name;
  if (changes.description !== null) request.description = state.description;
  if (state.archive === "archive" && !data.archived) request.archived = true;
  if (state.archive === "unarchive" && data.archived) request.archived = false;
  return request;
}

/** Why the edits cannot be reviewed, or null. */
export function editRefusal(state: Pick<ChannelSettingsState, "data" | "name" | "description" | "archive">): string | null {
  const { data } = state;
  if (!data) return null;
  const request = requestOf(state);
  const refusal = channelSettingsRefusal(request);
  if (refusal) return refusal;
  if (data.archived && request.archived !== false && (request.name !== undefined || request.description !== undefined))
    return `${label(data.name)} is archived. Choose Unarchive to rename it or edit its description in the same change.`;
  return null;
}

/** What a rename changes and does not change. */
export function renameEffect(data: ChannelSettings, name: string, workspaces: string[]) {
  const from = label(data.name);
  const to = label(name);
  return [
    `${from} becomes ${to} in Ghost Kitchen channel lists and in these Ghost Kitchen Setup sections. Its ID, threads, members, agents and sharing stay as they are.`,
    workspaces.length
      ? `The Paseo name and directory of ${list(workspaces)} stay as they are, and your hosted daemon's Paseo inbox and thread list keep labelling the channel with that workspace name.`
      : "A workspace on this channel keeps its Paseo name and directory, and your hosted daemon's Paseo inbox and thread list keep labelling the channel with that workspace name.",
    "Text that already names the old channel, such as messages or agent instructions, is not rewritten.",
    data.listed
      ? `${to} must be unique among open channels in this community, ignoring case, and ${from} becomes free for another channel.`
      : "Private channel names may repeat.",
  ].join(" ");
}

/** What archiving changes, from the relay, CLI, Sandbox manager and hosted daemon. */
export function archiveEffect(data: ChannelSettings, workspaces: string[]) {
  const name = label(data.name);
  return [
    `Nobody can post, reply or react in ${name}, and its members, name and description cannot change, until it is unarchived. Members stay members, can still read its history, and can leave.`,
    `Agents: an agent already replying in a thread there keeps running, but the relay refuses its replies. No new mention can be posted, and a mention sent before the archive does not start a session. Running sessions are not stopped; they end when idle.`,
    `${workspaces.length ? `Workspaces: your hosted daemon retires ${list(workspaces)}` : `Workspaces: your hosted daemon retires any workspace on ${name}`} within about a minute. New Paseo sessions there are refused, existing ones cannot post, and ${name} leaves the Paseo inbox and thread list. The workspace record, its directory and its Paseo project stay, and Workspaces lists it under archived channels.`,
    ...(data.listed ? [`${name} keeps its name reserved among open channels while archived.`] : []),
    "Unarchiving restores posting for every member and agent, and the daemon re-activates the workspace on its next poll. It does not bring back sessions that ended or replies refused while the channel was archived.",
  ].join(" ");
}

/** What unarchiving restores, and what it does not. */
export function unarchiveEffect(data: ChannelSettings) {
  const name = label(data.name);
  return `Everyone in ${name} can post again: memberships never changed. Connected agents are resubscribed, and your hosted daemon re-activates workspaces on ${name} on its next poll, about a minute, keeping their directories unless more than 32 retired workspaces pushed one out. Sessions that ended while it was archived do not return; the next mention starts a new one.`;
}

/** One review line per change. */
export function describeChanges(data: ChannelSettings, changes: ChannelSettingsChanges) {
  const lines: string[] = [];
  if (changes.archived === false) lines.push(`Unarchive ${label(data.name)}`);
  if (changes.name !== null) lines.push(`Rename ${label(data.name)} to ${label(changes.name)}`);
  if (changes.description !== null)
    lines.push(changes.description ? `Set the description of ${label(changes.name ?? data.name)} to “${changes.description}”` : `Clear the description of ${label(changes.name ?? data.name)}`);
  if (changes.archived === true) lines.push(`Archive ${label(data.name)}`);
  return lines;
}

const formFrom = (data: ChannelSettings | null) => ({ name: data?.name ?? "", description: data?.description ?? "", archive: "keep" as Archive });

export function createChannelSettingsController(rpc: ChannelSettingsRpc) {
  let state: ChannelSettingsState = {
    targetRevision: "",
    channel: "",
    data: null,
    result: null,
    loading: false,
    failed: false,
    ...formFrom(null),
    formKey: 0,
    checking: false,
    review: null,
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
  const set = (patch: Partial<ChannelSettingsState>) => {
    state = { ...state, ...patch };
    listeners.forEach((listener) => listener());
  };
  const busy = () => state.loading || state.checking || state.applying || state.awaitingJob;
  const editable = () => active && !!state.data?.can_edit && !state.blocked && !busy();

  const read = async () => {
    if (!active || state.blocked || busy() || !state.targetRevision || !state.channel) {
      readQueued = !!state.channel;
      return;
    }
    readQueued = false;
    const mine = ++generation;
    const { targetRevision, channel } = state;
    set({ loading: true });
    try {
      const { settings, result } = await rpc.read({ targetRevision, channel });
      if (mine !== generation) return;
      // Edits survive a re-read of the same settings; anything else resets them.
      const same = state.data && settings.name === state.data.name && settings.description === state.data.description && settings.archived === state.data.archived;
      set({
        data: settings,
        result,
        loading: false,
        failed: false,
        review: null,
        ...(same ? {} : { ...formFrom(settings), formKey: state.formKey + 1 }),
      });
    } catch (error) {
      if (mine !== generation) return;
      set({
        data: null,
        loading: false,
        failed: true,
        review: null,
        notice: { message: error instanceof Error && error.message ? error.message.slice(0, 400) : "Could not read the channel's settings. They are unknown; refresh to retry.", error: true },
      });
    }
  };

  const drain = () => {
    if (readQueued && active && !state.blocked && !busy()) void read();
  };

  return {
    getSnapshot: () => state,
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    /** Mirror the parent's props. Safe to call on every render. */
    configure(props: { targetRevision: string; channel: string; blocked: boolean; job: Job | null }) {
      const jobState = jobKeyOf(props.job);
      const finished = jobKey !== undefined && jobState !== jobKey && jobState !== "running";
      jobKey = jobState;
      active = true;
      if (props.blocked !== state.blocked) set({ blocked: props.blocked });
      if (props.targetRevision !== state.targetRevision || props.channel !== state.channel) {
        generation += 1;
        applyJob = null;
        set({
          targetRevision: props.targetRevision,
          channel: props.channel,
          data: null,
          result: null,
          loading: false,
          failed: false,
          ...formFrom(null),
          formKey: state.formKey + 1,
          checking: false,
          review: null,
          applying: false,
          awaitingJob: false,
          notice: null,
        });
        readQueued = !!props.channel;
      }
      if (state.awaitingJob && applyJob) {
        if (jobState === "running") applyJob.sawRunning = true;
        else if (finished || applyJob.sawRunning || jobState !== applyJob.key) {
          applyJob = null;
          set({ awaitingJob: false });
          readQueued = true;
        }
      }
      // Other setup jobs can change channels too.
      if (finished && !state.awaitingJob && state.channel) readQueued = true;
      if (state.channel && !state.data && !state.failed && !state.loading) readQueued = true;
      drain();
    },
    refresh() {
      if (!active || state.blocked || state.loading || state.checking || state.applying) return;
      applyJob = null;
      set({ notice: null, review: null, awaitingJob: false });
      void read();
    },
    edit(patch: Partial<Pick<ChannelSettingsState, "name" | "description" | "archive">>) {
      if (!editable()) return;
      set({ ...patch, review: null, notice: null });
    },
    discard() {
      if (!editable()) return;
      set({ ...formFrom(state.data), formKey: state.formKey + 1, review: null, notice: null });
    },
    /** Check the edits against the relay's rules; nothing is written. */
    async review() {
      if (!editable() || editRefusal(state)) return;
      const request = requestOf(state);
      if (noChannelSettingsChanges(channelSettingsChangesOf(state.data!, request))) return;
      const mine = generation;
      set({ checking: true, review: null, notice: null });
      try {
        const { settings, changes, taken } = await rpc.check({ targetRevision: state.targetRevision, channel: state.channel, request });
        if (mine !== generation) return;
        const moved = settings.name !== state.data?.name || settings.description !== state.data?.description || settings.archived !== state.data?.archived;
        if (moved) {
          set({ checking: false, data: settings, ...formFrom(settings), formKey: state.formKey + 1, notice: { message: `${label(settings.name)} changed since it was read. Review its current settings and edit again.`, error: true } });
          return;
        }
        set({ checking: false, data: settings, review: noChannelSettingsChanges(changes) ? null : { changes, taken, request } });
      } catch (error) {
        if (mine !== generation) return;
        set({ checking: false, notice: { message: error instanceof Error && error.message ? error.message.slice(0, 400) : "The change could not be checked. Refresh and try again.", error: true } });
      }
    },
    cancel() {
      if (state.review && !state.applying) set({ review: null });
    },
    /** Apply the reviewed change with the owner key; the setup job re-reads the relay. */
    async confirm() {
      const review = state.review;
      if (!review || review.taken === true || !editable()) return;
      const mine = generation, key = jobKey;
      set({ applying: true, notice: null });
      try {
        await rpc.apply({ targetRevision: state.targetRevision, channel: state.channel, request: review.request });
        if (mine !== generation) return;
        applyJob = { key, sawRunning: false };
        set({ applying: false, awaitingJob: true, review: null, result: null });
      } catch (error) {
        if (mine !== generation) return;
        set({
          applying: false,
          review: null,
          notice: { message: error instanceof Error && error.message ? error.message.slice(0, 400) : "The apply was not acknowledged. Refresh to see the current settings before retrying.", error: true },
        });
        readQueued = true;
        drain();
      }
    },
    /** Fence in-flight results after unmount; a later configure() resumes. */
    dispose() {
      active = false;
      generation += 1;
      if (state.loading || state.checking) {
        state = { ...state, loading: false, checking: false };
        readQueued = true;
      }
      if (state.applying) state = { ...state, applying: false, awaitingJob: true };
    },
  };
}

export type ChannelSettingsController = ReturnType<typeof createChannelSettingsController>;

const roleWords: Record<NonNullable<ChannelSettings["role"]>, string> = {
  owner: "an owner",
  admin: "an admin",
  member: "a member",
  guest: "a guest",
  bot: "a bot",
};

/** Pure view of a snapshot. Uses no hooks. */
export function ChannelSettingsView({
  snapshot,
  controller,
  fallbackName,
  workspaces,
}: {
  snapshot: ChannelSettingsState;
  controller: ChannelSettingsController;
  /** The name People in channels shows, while the settings are unread. */
  fallbackName: string;
  /** Directories of your workspaces on this channel. */
  workspaces: string[];
}) {
  const { data, loading, failed, blocked, checking, applying, awaitingJob, review, notice, result } = snapshot;
  const locked = blocked || loading || checking || applying || awaitingJob;
  const name = data ? label(data.name) : fallbackName;
  const request = requestOf(snapshot);
  const pending = data ? !noChannelSettingsChanges(channelSettingsChangesOf(data, request)) : false;
  const refusal = editRefusal(snapshot);
  const unarchiving = data?.archived && snapshot.archive === "unarchive";
  return (
    <SettingsCard>
      <SettingsRow
        label={`Channel settings for ${name}`}
        hint="Rename the channel, edit its description, or archive or unarchive it. Nothing changes until you review and apply. Deleting a channel is permanent, so it is not offered here; it stays a deliberate buzz channels delete command in a terminal."
      />
      {loading && !data && <SettingsRow label="Reading the channel's settings from the relay…" />}
      {failed && !data && <SettingsRow label={`Settings of ${name}: unknown.`} error="The last read failed, so its name, description and archive state are not shown." />}
      {failed && !data && <SettingsAction label="Read the channel's settings again" actionLabel="Retry" disabled={blocked || loading} onPress={() => controller.refresh()} />}
      {data && (
        <SettingsRow
          label={`${name} · ${data.visibility === "private" ? "private" : "open"} ${data.type} · ${data.archived ? "archived" : "active"}`}
          hint={`${data.description ? `Description: “${data.description}”.` : "No description."} ${data.role ? `You are ${roleWords[data.role]} here.` : "Your role here is unknown."}`}
        />
      )}
      {data && !data.can_edit && (
        <SettingsRow label={`Only an owner or admin of ${name} can rename it, edit its description, or archive or unarchive it.`} />
      )}
      {data?.can_edit && (
        <>
          {data.archived && (
            <SettingsRow label={`${name} is archived. Nobody can post there, and its name and description stay as they are until it is unarchived; choose Unarchive to change them in the same apply.`} />
          )}
          <SettingsSelect<Archive>
            label="Archive state"
            value={snapshot.archive}
            disabled={locked || !!review}
            onValueChange={(archive: Archive) => controller.edit({ archive })}
            options={
              data.archived
                ? [{ label: "Keep archived", value: "keep" }, { label: "Unarchive", value: "unarchive" }]
                : [{ label: "Keep active", value: "keep" }, { label: "Archive", value: "archive" }]
            }
          />
          <SettingsInput
            key={`channel-name-${snapshot.formKey}`}
            label="Channel name"
            hint={data.listed ? "Open channel names are unique in this community, ignoring case." : "Private channel names may repeat."}
            initialValue={snapshot.name}
            disabled={locked || !!review || (data.archived && !unarchiving)}
            onChangeText={(text: string) => controller.edit({ name: text })}
          />
          <SettingsInput
            key={`channel-description-${snapshot.formKey}`}
            label="Description (optional)"
            hint="Everyone who can see the channel can read its description. Leave it empty to clear it."
            initialValue={snapshot.description}
            disabled={locked || !!review || (data.archived && !unarchiving)}
            onChangeText={(text: string) => controller.edit({ description: text })}
          />
          {refusal && <SettingsRow label="These settings cannot be applied yet." error={refusal} />}
          {!review && (
            <>
              <SettingsAction
                label={checking ? "Checking the change against the relay…" : "Review the change, checked against the relay's rules; nothing is written yet"}
                actionLabel="Review"
                disabled={locked || !pending || !!refusal}
                onPress={() => void controller.review()}
              />
              <SettingsAction label="Drop your edits" actionLabel="Discard" disabled={locked || !pending} onPress={() => controller.discard()} />
            </>
          )}
        </>
      )}
      {data && review && (
        <>
          {describeChanges(data, review.changes).map((line) => (
            <SettingsRow key={line} label={line} />
          ))}
          {review.changes.name !== null && review.taken === true && (
            <SettingsRow
              label={`${label(review.changes.name)} is taken.`}
              error="An open channel with this name already exists in this Ghost Kitchen community. Choose another name."
            />
          )}
          {review.changes.name !== null && review.taken === null && (
            <SettingsRow label="Not every channel name could be read, so this name was not checked here. The relay still refuses a taken name when it applies the rename." />
          )}
          {review.changes.name !== null && <SettingsRow label="What renaming changes" hint={renameEffect(data, review.changes.name, workspaces)} />}
          {review.changes.archived === true && <SettingsRow label={`Archive ${name}?`} hint={archiveEffect(data, workspaces)} />}
          {review.changes.archived === false && <SettingsRow label={`Unarchive ${name}?`} hint={unarchiveEffect(data)} />}
          <SettingsAction
            label={`Apply to ${name} with your owner key, then re-read the relay`}
            actionLabel={review.changes.archived === true ? `Archive ${name}` : review.changes.archived === false ? `Unarchive ${name}` : "Apply"}
            disabled={locked || review.taken === true}
            onPress={() => void controller.confirm()}
          />
          <SettingsAction label="Go back to your edits without applying" actionLabel="Keep editing" disabled={locked} onPress={() => controller.cancel()} />
        </>
      )}
      {awaitingJob && <SettingsRow label="Applying the channel settings. Wait for the setup job to finish; the settings are then re-read from the relay." />}
      {result && !result.ok && (
        <SettingsRow label="The last channel settings apply did not complete." error={channelSettingsMessage(result.reason ?? "unavailable", name)} />
      )}
      {notice && <SettingsRow label={notice.error ? "Channel settings need attention." : notice.message} error={notice.error ? notice.message : undefined} />}
    </SettingsCard>
  );
}

/** A controller configured with the first props, so the first render is correct. */
export function startChannelSettings(rpc: ChannelSettingsRpc, props: Parameters<ChannelSettingsController["configure"]>[0]) {
  const controller = createChannelSettingsController(rpc);
  controller.configure(props);
  return controller;
}

export type ChannelSettingsProps = {
  targetRevision: string;
  channel: string;
  fallbackName: string;
  workspaces: string[];
  disabled: boolean;
  job: Job | null;
  /** Called when an apply's job has ended, so the hosting section re-reads too. */
  onApplied?: () => void;
};

/** Channel settings for the channel People in channels has selected. */
export function ChannelSettingsCard(props: ChannelSettingsProps) {
  return <TargetChannelSettings key={props.targetRevision} {...props} />;
}

function TargetChannelSettings({ targetRevision, channel, fallbackName, workspaces, disabled, job, onApplied }: ChannelSettingsProps) {
  const read = useRpc(channelSettingsRead);
  const check = useRpc(channelSettingsCheck);
  const apply = useRpc(channelSettingsApply);
  const calls = useRef({ read, check, apply });
  calls.current = { read, check, apply };
  const blocked = disabled || job?.phase === "running";
  const [controller] = useState(() =>
    startChannelSettings(
      {
        read: (input) => calls.current.read(input),
        check: (input) => calls.current.check(input),
        apply: (input) => calls.current.apply(input),
      },
      { targetRevision, channel, blocked, job },
    ),
  );
  useEffect(() => controller.configure({ targetRevision, channel, blocked, job }));
  useEffect(() => () => controller.dispose(), [controller]);
  const snapshot = useSyncExternalStore(controller.subscribe, controller.getSnapshot, controller.getSnapshot);
  const awaiting = useRef(false);
  useEffect(() => {
    if (awaiting.current && !snapshot.awaitingJob) onApplied?.();
    awaiting.current = snapshot.awaitingJob;
  }, [snapshot.awaitingJob, onApplied]);
  return <ChannelSettingsView snapshot={snapshot} controller={controller} fallbackName={fallbackName} workspaces={workspaces} />;
}
