import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import { useRpc } from "@getpaseo/plugin/client";
import { SettingsAction, SettingsCard, SettingsInput, SettingsRow, SettingsSection, TextInput } from "@getpaseo/plugin/client/ui";
import {
  labelChars,
  maxDistinctSources,
  maxSourcesPerWorkspace,
  maxWorkspaces,
  parseSources,
  paseoLabel,
  privacyNotice,
  renameRefusal,
  workspaceDelete,
  workspaceRename,
  workspaceSources,
  workspacesRead,
  type WorkspaceRecord,
  type WorkspacesSnapshot,
} from "../shared/workspaces";
import { jobKeyOf, type SetupJob as Job } from "../shared/contracts";

type Notice = { message: string; error: boolean };
type Channel = { channel_id: string; name: string };

export type WorkspacesProps = {
  targetRevision: string;
  disabled: boolean;
  job: Job | null;
  /** Channels the owner belongs to, for names. Others show their ID. */
  channels: Channel[];
  /** Styles the source text inputs. */
  textStyle?: object;
};

export type WorkspacesRpc = {
  read(input: { targetRevision: string }): Promise<WorkspacesSnapshot>;
  sources(input: { targetRevision: string; slug: string; sources: string[] }): Promise<{ done: true }>;
  rename(input: { targetRevision: string; slug: string; name: string }): Promise<{ done: true }>;
  remove(input: { targetRevision: string; slug: string }): Promise<{ done: true }>;
};

export type WorkspacesState = {
  targetRevision: string;
  /** The last confirmed read; null while unread or after a failed read. */
  data: WorkspacesSnapshot | null;
  loading: boolean;
  failed: boolean;
  blocked: boolean;
  /** The workspace whose sources are being edited, and the text so far. */
  editing: { slug: string; text: string } | null;
  /** The workspace being renamed, and the name typed so far. */
  renaming: { slug: string; text: string } | null;
  /** The workspace whose deletion is waiting for confirmation. */
  confirming: string | null;
  saving: boolean;
  notice: Notice | null;
};

export const daemonPickup =
  "Your hosted daemon reads this list about once a minute. A new workspace appears in its Paseo project list, and a new name becomes its label, within about a minute. Changed sources reach its assistant within about two minutes. A deleted workspace refuses new sessions at once.";

export const labelHint =
  "If you change a workspace's label yourself in your hosted daemon's Paseo, including clearing it, the daemon leaves that label alone, and Rename here no longer changes it. To hand it back, rename the workspace here to the label Paseo shows.";

/** What renaming changes, where, and when. */
export function renameHint(directory: string) {
  return [
    `Your hosted daemon reads your workspaces about once a minute, then shows the new name as this workspace's label in Paseo, up to ${labelChars} characters.`,
    "Open Paseo apps show the new label without a reload.",
    `The directory and slug stay ${directory}, and its channel, sessions and threads do not change.`,
    "A label you edited yourself in Paseo is left alone.",
    privacyNotice,
  ].join(" ");
}

/** A visible text box in light and dark themes. */
export const sourceBox = { width: "100%", textAlignVertical: "top", backgroundColor: "rgba(127,127,127,0.12)", borderRadius: 8, padding: 8 } as const;

export const sourcesHint = `One GitHub repository URL per line, such as https://github.com/owner/repository, up to ${maxSourcesPerWorkspace}. Sources tell your hosted daemon's assistant which repositories belong to this workspace. Nothing is cloned, and they grant no GitHub access.`;

/** What deleting does and does not do, from the CLI and the hosted daemon. */
export function deleteConsequences(workspace: WorkspaceRecord, channel: string) {
  return [
    `This deletes the Ghost Kitchen workspace record ${workspace.directory}.`,
    `It does not delete ${channel} or its threads, and it keeps every channel membership: you, your hosted daemon's gateway and your agents stay in ${channel}.`,
    `On your hosted daemon, new sessions in ${workspace.directory} are refused and post nothing. A session that already has a thread keeps replying in that thread; /fresh there is refused.`,
    `The empty ${workspace.directory} directory stays on the hosted daemon as a retired workspace, still in its Paseo project list; the daemon removes the oldest unused retired directories only when it keeps more than 32.`,
  ].join(" ");
}

export function channelName(channels: Channel[], id: string) {
  const channel = channels.find((entry) => entry.channel_id === id);
  return channel?.name ? `#${channel.name}` : `channel ${id}`;
}

const sameSources = (a: readonly string[], b: readonly string[]) =>
  a.length === b.length && [...a].sort().every((source, index) => source === [...b].sort()[index]);
const message = (error: unknown, fallback: string) =>
  error instanceof Error && error.message ? error.message.slice(0, 400) : fallback;

export function createWorkspacesController(rpc: WorkspacesRpc) {
  let state: WorkspacesState = {
    targetRevision: "",
    data: null,
    loading: false,
    failed: false,
    blocked: false,
    editing: null,
    renaming: null,
    confirming: null,
    saving: false,
    notice: null,
  };
  let generation = 0;
  let readQueued = false;
  let jobKey: string | null | undefined;
  let active = true;
  const listeners = new Set<() => void>();
  const set = (patch: Partial<WorkspacesState>) => {
    state = { ...state, ...patch };
    listeners.forEach((listener) => listener());
  };
  const idle = () => active && !state.blocked && !state.loading && !state.saving;
  const find = (slug: string) => state.data?.workspaces.find((workspace) => workspace.slug === slug);

  const read = async () => {
    if (!idle() || !state.targetRevision) {
      readQueued = true;
      return;
    }
    readQueued = false;
    const mine = ++generation;
    set({ loading: true });
    try {
      const data = await rpc.read({ targetRevision: state.targetRevision });
      if (mine !== generation) return;
      // Drop an edit or confirmation whose workspace is gone.
      const editing = state.editing && data.workspaces.some(({ slug }) => slug === state.editing!.slug) ? state.editing : null;
      const renaming = state.renaming && data.workspaces.some(({ slug }) => slug === state.renaming!.slug) ? state.renaming : null;
      const confirming = state.confirming && data.workspaces.some(({ slug }) => slug === state.confirming) ? state.confirming : null;
      set({ data, loading: false, failed: false, editing, renaming, confirming });
    } catch (error) {
      if (mine !== generation) return;
      // Unknown, never empty: drop the stale list.
      set({
        data: null,
        loading: false,
        failed: true,
        editing: null,
        renaming: null,
        confirming: null,
        notice: { message: message(error, "Could not read your workspaces. They are unknown, not absent; refresh to retry."), error: true },
      });
    }
  };
  const drain = () => {
    if (readQueued && idle()) void read();
  };

  /** One write, then a re-read that shows what the relay holds. */
  const write = async (call: () => Promise<unknown>, done: string, failure: string) => {
    if (!idle() || !state.data) return;
    const mine = generation;
    set({ saving: true, notice: null });
    try {
      await call();
      if (mine !== generation) return;
      set({ saving: false, editing: null, renaming: null, confirming: null, notice: { message: done, error: false } });
    } catch (error) {
      if (mine !== generation) return;
      set({ saving: false, notice: { message: message(error, failure), error: true } });
    }
    readQueued = true;
    drain();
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
        set({
          targetRevision: props.targetRevision,
          data: null,
          loading: false,
          failed: false,
          editing: null,
          renaming: null,
          confirming: null,
          saving: false,
          notice: null,
        });
        readQueued = true;
      }
      // Prepare workspace can create one.
      if (finished) readQueued = true;
      if (!state.data && !state.failed && !state.loading) readQueued = true;
      drain();
    },
    refresh() {
      if (!idle()) return;
      set({ notice: null });
      void read();
    },
    editSources(slug: string) {
      const workspace = find(slug);
      if (!idle() || !workspace) return;
      set({ editing: { slug, text: workspace.sources.join("\n") }, renaming: null, confirming: null, notice: null });
    },
    setText(text: string) {
      if (state.editing) set({ editing: { ...state.editing, text } });
    },
    cancel() {
      if (!state.saving) set({ editing: null, renaming: null, confirming: null });
    },
    rename(slug: string) {
      const workspace = find(slug);
      if (!idle() || !workspace) return;
      set({ renaming: { slug, text: workspace.name }, editing: null, confirming: null, notice: null });
    },
    setName(text: string) {
      if (state.renaming) set({ renaming: { ...state.renaming, text } });
    },
    saveName() {
      const renaming = state.renaming;
      const workspace = renaming && find(renaming.slug);
      if (!renaming || !workspace) return;
      const refusal = renameRefusal(renaming.text);
      if (refusal) return set({ notice: { message: refusal, error: true } });
      const name = renaming.text.trim();
      if (name === workspace.name) return set({ renaming: null, notice: { message: `The name of ${workspace.directory} is unchanged.`, error: false } });
      void write(
        () => rpc.rename({ targetRevision: state.targetRevision, slug: renaming.slug, name }),
        `Renamed ${workspace.directory} to “${name}”. Your hosted daemon shows the new label within about a minute, unless the label was edited in Paseo.`,
        `The new name of ${workspace.directory} was not confirmed. Refresh to see what holds.`,
      );
    },
    saveSources() {
      const editing = state.editing;
      const workspace = editing && find(editing.slug);
      if (!editing || !workspace) return;
      const parsed = parseSources(editing.text);
      if (parsed.error) return set({ notice: { message: parsed.error, error: true } });
      if (sameSources(parsed.sources, workspace.sources))
        return set({ editing: null, notice: { message: `The sources of ${workspace.directory} are unchanged.`, error: false } });
      void write(
        () => rpc.sources({ targetRevision: state.targetRevision, slug: editing.slug, sources: parsed.sources }),
        `Saved the sources of ${workspace.directory}. Your hosted daemon's assistant sees them within about two minutes.`,
        `The sources of ${workspace.directory} were not confirmed. Refresh to see what holds.`,
      );
    },
    clearSources() {
      const editing = state.editing;
      const workspace = editing && find(editing.slug);
      if (!editing || !workspace || !workspace.sources.length) return;
      void write(
        () => rpc.sources({ targetRevision: state.targetRevision, slug: editing.slug, sources: [] }),
        `Cleared the sources of ${workspace.directory}.`,
        `Clearing the sources of ${workspace.directory} was not confirmed. Refresh to see what holds.`,
      );
    },
    askDelete(slug: string) {
      if (!idle() || !find(slug)) return;
      set({ confirming: slug, editing: null, renaming: null, notice: null });
    },
    confirmDelete() {
      const slug = state.confirming;
      const workspace = slug && find(slug);
      if (!slug || !workspace) return;
      void write(
        () => rpc.remove({ targetRevision: state.targetRevision, slug }),
        `Deleted ${workspace.directory}. Its channel and memberships are unchanged.`,
        `Deleting ${workspace.directory} was not confirmed. Refresh to see what holds.`,
      );
    },
    /** Fence in-flight results after unmount; a later configure() resumes. */
    dispose() {
      active = false;
      generation += 1;
      if (state.loading || state.saving) {
        state = { ...state, loading: false, saving: false };
        readQueued = true;
      }
    },
  };
}

export type WorkspacesController = ReturnType<typeof createWorkspacesController>;

/** Pure view of a snapshot. Uses no hooks. */
export function WorkspacesView({
  snapshot,
  controller,
  channels,
  textStyle,
}: {
  snapshot: WorkspacesState;
  controller: WorkspacesController;
  channels: Channel[];
  textStyle?: object;
}) {
  const { data, loading, failed, blocked, saving, editing, renaming, confirming, notice } = snapshot;
  const locked = blocked || loading || saving;
  const full = data && data.workspaces.length >= maxWorkspaces;
  return (
    <SettingsSection title="Workspaces">
      <SettingsCard>
        <SettingsRow
          label="Each workspace sends sessions in its directory on your hosted daemon to one Ghost Kitchen channel, and the daemon shows it in Paseo under its name. Rename changes that name; the directory comes from the name the workspace was created with and never changes."
          hint={daemonPickup}
        />
        <SettingsRow label="A label edited in Paseo stays" hint={labelHint} />
        <SettingsAction
          label={loading ? "Reading your workspaces from the relay…" : "Re-read your workspaces from the relay"}
          actionLabel="Refresh"
          disabled={locked}
          onPress={() => controller.refresh()}
        />
        {failed && !data && <SettingsRow label="Workspaces: unknown." error="The last read failed, so no workspace is shown as present or absent." />}
        {data && data.workspaces.length === 0 && (
          <SettingsRow
            label={data.onArchivedChannels.length ? "None of your workspaces is active: each is on an archived channel, listed below." : "You have no workspaces yet. Create one in New workspace or First workspace."}
          />
        )}
        {full && <SettingsRow label={`You have ${maxWorkspaces} workspaces, the most your hosted daemon uses. Delete one before you create another.`} />}
        {data?.capped && (
          <SettingsRow
            label={`Some of your older workspaces are over your hosted daemon's limits of ${maxWorkspaces} workspaces and ${maxDistinctSources} different source repositories, so it does not use them and they are not listed here.`}
            hint="Deleting a listed workspace, or removing its sources, lets the newest hidden one return."
          />
        )}
      </SettingsCard>
      {data?.workspaces.map((workspace) => {
        const channel = channelName(channels, workspace.channel);
        const dir = workspace.directory;
        const summary = `Channel ${channel}. Sources: ${workspace.sources.length ? workspace.sources.join(", ") : "none"}.`;
        return (
          <SettingsCard key={workspace.slug}>
            <SettingsRow label={paseoLabel(workspace.name) || dir} hint={`Directory ${dir}. ${summary}`} />
            {renaming?.slug === workspace.slug ? (
              <>
                <SettingsInput
                  key={`rename-${workspace.slug}`}
                  label={`New name for ${dir}`}
                  hint={renameHint(dir)}
                  error={renaming.text.trim() ? renameRefusal(renaming.text) : null}
                  initialValue={renaming.text}
                  disabled={locked}
                  onChangeText={(text: string) => controller.setName(text)}
                />
                {!renameRefusal(renaming.text) && paseoLabel(renaming.text) !== renaming.text.trim() && (
                  <SettingsRow label={`Paseo will show “${paseoLabel(renaming.text)}”.`} />
                )}
                <SettingsAction label={`Rename ${dir} to the name above`} actionLabel="Save name" disabled={locked || !!renameRefusal(renaming.text)} onPress={() => controller.saveName()} />
                <SettingsAction label={`Keep the current name of ${dir}`} actionLabel="Cancel" disabled={saving} onPress={() => controller.cancel()} />
              </>
            ) : editing?.slug === workspace.slug ? (
              <>
                <SettingsRow label={`Source repositories for ${dir}`} hint={`${sourcesHint} ${privacyNotice}`} error={parseSources(editing.text).error}>
                  <TextInput
                    accessibilityLabel={`Source repositories for ${dir}`}
                    value={editing.text}
                    multiline
                    editable={!locked}
                    autoCapitalize="none"
                    autoCorrect={false}
                    maxLength={16 * 1024}
                    style={[textStyle, sourceBox, { minHeight: 96 }]}
                    onChangeText={(text: string) => controller.setText(text)}
                  />
                </SettingsRow>
                <SettingsAction label={`Replace the sources of ${dir} with this list`} actionLabel="Save sources" disabled={locked} onPress={() => controller.saveSources()} />
                <SettingsAction label={`Remove every source from ${dir}`} actionLabel="Clear sources" disabled={locked || !workspace.sources.length} onPress={() => controller.clearSources()} />
                <SettingsAction label={`Keep the current sources of ${dir}`} actionLabel="Cancel" disabled={saving} onPress={() => controller.cancel()} />
              </>
            ) : confirming === workspace.slug ? (
              <>
                <SettingsRow label={`Delete ${dir}?`} hint={deleteConsequences(workspace, channel)} />
                <SettingsAction label={`Delete the workspace record ${dir}`} actionLabel="Delete workspace" disabled={locked} onPress={() => controller.confirmDelete()} />
                <SettingsAction label={`Keep ${dir}`} actionLabel="Keep workspace" disabled={saving} onPress={() => controller.cancel()} />
              </>
            ) : (
              <>
                <SettingsAction label={`Rename ${dir}`} actionLabel="Rename" disabled={locked} onPress={() => controller.rename(workspace.slug)} />
                <SettingsAction label={`Change the source repositories of ${dir}`} actionLabel="Edit sources" disabled={locked} onPress={() => controller.editSources(workspace.slug)} />
                <SettingsAction label={`Delete ${dir}`} actionLabel="Delete…" disabled={locked} onPress={() => controller.askDelete(workspace.slug)} />
              </>
            )}
          </SettingsCard>
        );
      })}
      {data && data.onArchivedChannels.length > 0 && (
        <SettingsCard>
          <SettingsRow
            label="On archived channels"
            hint="Your hosted daemon retired these workspaces because their channel is archived: new Paseo sessions there are refused and existing ones cannot post. Each record, its directory and its Paseo project stay. Unarchive the channel in People in channels, Channel settings, and the daemon uses the workspace again on its next poll. To delete one, unarchive its channel first and delete it here, or run buzz paseo workspace delete --slug with its name."
          />
          {data.onArchivedChannels.map((workspace) => (
            <SettingsRow
              key={workspace.slug}
              label={workspace.directory}
              hint={`Channel ${workspace.channel_name ? `#${workspace.channel_name}` : workspace.channel}, archived. Sources: ${workspace.sources.length ? workspace.sources.join(", ") : "none"}.${workspace.name !== workspace.slug ? ` Name “${paseoLabel(workspace.name) || workspace.directory}”.` : ""}`}
            />
          ))}
        </SettingsCard>
      )}
      {notice && <SettingsRow label={notice.error ? "Workspaces needs attention." : notice.message} error={notice.error ? notice.message : undefined} />}
    </SettingsSection>
  );
}

/** A controller configured with the first props, so the first render is correct. */
export function startWorkspaces(rpc: WorkspacesRpc, props: Parameters<WorkspacesController["configure"]>[0]) {
  const controller = createWorkspacesController(rpc);
  controller.configure(props);
  return controller;
}

/** The owner's workspaces for an admitted, configured host, one controller per target. */
export function Workspaces(props: WorkspacesProps) {
  return <TargetWorkspaces key={props.targetRevision} {...props} />;
}

function TargetWorkspaces({ targetRevision, disabled, job, channels, textStyle }: WorkspacesProps) {
  const read = useRpc(workspacesRead);
  const sources = useRpc(workspaceSources);
  const rename = useRpc(workspaceRename);
  const remove = useRpc(workspaceDelete);
  const calls = useRef({ read, sources, rename, remove });
  calls.current = { read, sources, rename, remove };
  const blocked = disabled || job?.phase === "running";
  const [controller] = useState(() =>
    startWorkspaces(
      {
        read: (input) => calls.current.read(input),
        sources: (input) => calls.current.sources(input),
        rename: (input) => calls.current.rename(input),
        remove: (input) => calls.current.remove(input),
      },
      { targetRevision, blocked, job },
    ),
  );
  useEffect(() => controller.configure({ targetRevision, blocked, job }));
  useEffect(() => () => controller.dispose(), [controller]);
  const snapshot = useSyncExternalStore(controller.subscribe, controller.getSnapshot, controller.getSnapshot);
  return <WorkspacesView snapshot={snapshot} controller={controller} channels={channels} textStyle={textStyle} />;
}
