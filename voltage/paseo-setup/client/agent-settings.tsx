import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import { View } from "react-native";
import { useRpc, type PluginSurfaceProps } from "@getpaseo/plugin/client";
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
import {
  agentEfforts,
  agentRuntimes,
  agentSettingsApply,
  agentSettingsLimits,
  agentSettingsRead,
  agentSettingsSave,
  defaultAgentSettings,
  formatEnvironment,
  instructionsError,
  modelError,
  environmentCredentialLines,
  parseEnvironment,
  sameAgentSettings,
  type AgentEffort,
  type AgentRuntime,
  type AgentSettings,
  type AgentSettingsSummary,
} from "../shared/agent-settings";
import { jobKeyOf, type SetupJob as Job } from "../shared/contracts";

type Agent = { pubkey: string; name: string };

export type AgentSettingsEditorProps = {
  targetRevision: string;
  agents: Agent[];
  disabled: boolean;
  job: Job | null;
  /** Optional; colors the multiline inputs like the rest of Ghost Kitchen Setup. */
  theme?: PluginSurfaceProps["theme"];
};

export type AgentSettingsForm = {
  runtime: AgentRuntime;
  model: string;
  effort: AgentEffort | "";
  fast: boolean;
  instructions: string;
  environment: string;
};

type Notice = { message: string; error: boolean };

export type AgentSettingsSnapshot = {
  targetRevision: string;
  agents: Agent[];
  /** The selected agent's public key, or "" for none. */
  agent: string;
  summary: AgentSettingsSummary | null;
  loading: boolean;
  failed: boolean;
  form: AgentSettingsForm | null;
  /** Changes whenever the form is replaced, to remount uncontrolled inputs. */
  formKey: number;
  replaceUnknown: boolean;
  busy: "save" | "apply" | null;
  /** Apply was accepted; the result arrives through the global setup job. */
  awaitingJob: boolean;
  /** The parent is busy or a global job is running. */
  blocked: boolean;
  notice: Notice | null;
};

export type AgentSettingsRpc = {
  read(input: { targetRevision: string; agent: string }): Promise<AgentSettingsSummary>;
  save(input: {
    targetRevision: string;
    agent: string;
    revision: number;
    replaceUnknown: boolean;
    settings: AgentSettings;
  }): Promise<AgentSettingsSummary>;
  apply(input: {
    targetRevision: string;
    agent: string;
    revision: number;
  }): Promise<{ accepted: true }>;
};

export const agentSettingsRecovery =
  "Agent settings can be changed only on the personal host that holds the agent's signer and private team journal. Use the original enrolled host, or restore that host's private journal and signer backup here. Agents already hosted in your channels keep working, and this editor never creates or replaces an agent identity.";

export function formFromSettings(settings: AgentSettings): AgentSettingsForm {
  return {
    runtime: settings.runtime,
    model: settings.model ?? "",
    effort: settings.effort ?? "",
    fast: settings.fast,
    instructions: settings.instructions,
    environment: formatEnvironment(settings.environment),
  };
}

/** Normalize the form; `settings` is null while any field is invalid. */
export function settingsFromForm(form: AgentSettingsForm): {
  settings: AgentSettings | null;
  errors: { model: string | null; instructions: string | null; environment: string[] };
} {
  const model = form.model.trim() || null;
  const { environment, errors: environmentErrors } = parseEnvironment(form.environment);
  const errors = {
    model: modelError(model, form.runtime),
    instructions: instructionsError(form.instructions),
    environment: environmentErrors,
  };
  const valid = !errors.model && !errors.instructions && !environmentErrors.length;
  return {
    settings: valid
      ? {
          runtime: form.runtime,
          model,
          effort: form.effort || null,
          fast: form.fast,
          instructions: form.instructions,
          environment,
        }
      : null,
    errors,
  };
}

/** Saved settings, else last applied, else defaults for a marked replacement. */
function baseline(summary: AgentSettingsSummary) {
  return summary.desired ?? summary.applied ?? defaultAgentSettings;
}

function sameForm(a: AgentSettingsForm, b: AgentSettingsForm) {
  return (
    a.runtime === b.runtime &&
    a.model === b.model &&
    a.effort === b.effort &&
    a.fast === b.fast &&
    a.instructions === b.instructions &&
    a.environment === b.environment
  );
}

function sameAgents(a: Agent[], b: Agent[]) {
  return (
    a.length === b.length &&
    a.every((agent, index) => agent.pubkey === b[index].pubkey && agent.name === b[index].name)
  );
}

export function isDirty(snapshot: AgentSettingsSnapshot) {
  const { summary, form } = snapshot;
  return !!summary && !!form && !sameForm(form, formFromSettings(baseline(summary)));
}

/** The form starts from defaults because this host has no detailed settings. */
export function isReplacement(summary: AgentSettingsSummary) {
  return !summary.desired && !summary.applied;
}

export function isEditable(snapshot: AgentSettingsSnapshot) {
  return (
    !!snapshot.summary &&
    !!snapshot.form &&
    !snapshot.summary.pending &&
    !snapshot.loading &&
    !snapshot.busy &&
    !snapshot.blocked &&
    !snapshot.awaitingJob
  );
}

export function canSave(snapshot: AgentSettingsSnapshot) {
  const { summary, form } = snapshot;
  if (!summary || !form || !isEditable(snapshot) || snapshot.failed) return false;
  if (!settingsFromForm(form).settings) return false;
  if (!summary.known && !snapshot.replaceUnknown) return false;
  return isDirty(snapshot) || isReplacement(summary);
}

/** Delays between reads that confirm an accepted apply while no job is visible. */
export const applyConfirmationDelays = [1000, 2000, 4000, 8000, 16000];

/** The saved settings are the last confirmed apply, with nothing pending. */
function confirmedApply(summary: AgentSettingsSummary) {
  return (
    !summary.pending &&
    !!summary.desired &&
    !!summary.applied &&
    sameAgentSettings(summary.desired, summary.applied)
  );
}

export function canApply(snapshot: AgentSettingsSnapshot) {
  const { summary } = snapshot;
  if (
    !summary ||
    snapshot.failed ||
    snapshot.loading ||
    snapshot.busy ||
    snapshot.blocked ||
    snapshot.awaitingJob
  )
    return false;
  // Settings that already match the last confirmed apply need no action.
  return (
    summary.pending || (!!summary.desired && !isDirty(snapshot) && !confirmedApply(summary))
  );
}

/**
 * The editor's state and RPC sequencing, without React. Every asynchronous
 * result is fenced by a generation that selection, target changes and each
 * new request advance; a stale result never reaches the form.
 */
export function createAgentSettingsController(rpc: AgentSettingsRpc) {
  let state: AgentSettingsSnapshot = {
    targetRevision: "",
    agents: [],
    agent: "",
    summary: null,
    loading: false,
    failed: false,
    form: null,
    formKey: 0,
    replaceUnknown: false,
    busy: null,
    awaitingJob: false,
    blocked: false,
    notice: null,
  };
  let generation = 0;
  let refreshQueued = false;
  let jobKey: string | null | undefined;
  let active = true;
  // Confirmation of an apply attempt comes from the agent's own record, never
  // from the global job, which has no identity: a job ending only triggers a
  // read. The host marks the record pending before accepting an apply and
  // clears it only when the apply is confirmed or refused, so the first read
  // that is not pending is the outcome. Reads follow a bounded backoff; if it
  // runs out, writes stay locked until a reload succeeds.
  let confirmAttempts = 0;
  let confirmTimer: ReturnType<typeof setTimeout> | undefined;
  const stopConfirming = () => {
    clearTimeout(confirmTimer);
    confirmTimer = undefined;
    confirmAttempts = 0;
  };
  const listeners = new Set<() => void>();
  const set = (patch: Partial<AgentSettingsSnapshot>) => {
    state = { ...state, ...patch };
    listeners.forEach((listener) => listener());
  };
  const nameOf = (agent: string) =>
    state.agents.find(({ pubkey }) => pubkey === agent)?.name || "this agent";

  const select = (agent: string) => {
    if (!active || agent === state.agent || state.busy || state.blocked) return;
    if (agent && !state.agents.some(({ pubkey }) => pubkey === agent)) return;
    clear(agent);
    void read();
  };

  // Drops the selected agent's summary, form, unsaved edits and notices.
  const clear = (agent: string) => {
    generation += 1;
    refreshQueued = false;
    stopConfirming();
    set({
      agent,
      summary: null,
      loading: false,
      failed: false,
      form: null,
      formKey: state.formKey + 1,
      replaceUnknown: false,
      busy: null,
      awaitingJob: false,
      notice: null,
    });
  };

  const adopt = (summary: AgentSettingsSummary, notice: Notice | null) =>
    set({
      summary,
      loading: false,
      failed: false,
      form: formFromSettings(baseline(summary)),
      formKey: state.formKey + 1,
      replaceUnknown: false,
      busy: null,
      notice,
    });

  const verified = (summary: AgentSettingsSummary, agent: string) => {
    if (summary.pubkey !== agent) throw new Error("The settings belong to another agent.");
    return summary;
  };

  const read = async (notice: Notice | null = null) => {
    const { agent, targetRevision, summary: previous } = state;
    if (!agent) return;
    if (!active || state.blocked || state.busy || state.loading) {
      refreshQueued = true;
      return;
    }
    refreshQueued = false;
    const mine = ++generation;
    set({ loading: true, failed: false, notice });
    try {
      const summary = verified(await rpc.read({ targetRevision, agent }), agent);
      if (mine !== generation) return;
      // Keep unsaved edits across a refresh that found nothing new.
      if (
        previous &&
        isDirty(state) &&
        !summary.pending &&
        summary.revision === previous.revision &&
        summary.pending === previous.pending
      )
        set({ summary, loading: false, failed: false });
      else adopt(summary, notice);
      if (state.awaitingJob) confirm(summary);
    } catch {
      if (mine !== generation) return;
      // While confirming an apply, a refused read is one unconfirmed attempt.
      if (state.awaitingJob && state.summary) {
        set({ loading: false });
        confirm(null);
      } else if (state.summary)
        // Keep the draft and its baseline; saving and applying wait for a reload.
        set({ loading: false, failed: true });
      else
        set({
          summary: null,
          loading: false,
          failed: true,
          form: null,
          formKey: state.formKey + 1,
          replaceUnknown: false,
        });
    } finally {
      if (mine === generation) drain();
    }
  };

  const finish = (notice: Notice | null) => {
    stopConfirming();
    set({ awaitingJob: false, notice });
  };

  const outcome = (summary: AgentSettingsSummary, name: string): Notice | null =>
    confirmedApply(summary)
      ? null
      : {
          message: `The apply for ${name} did not complete. The status above shows what this host has confirmed; you can apply the saved settings again.`,
          error: true,
        };

  const confirm = (summary: AgentSettingsSummary | null) => {
    clearTimeout(confirmTimer);
    confirmTimer = undefined;
    const name = nameOf(state.agent);
    if (summary && !summary.pending) return finish(outcome(summary, name));
    if (confirmAttempts >= applyConfirmationDelays.length) {
      // Stay locked: writes resume only after a reload succeeds.
      stopConfirming();
      set({
        notice: {
          message: `The apply for ${name} is not confirmed yet. When the setup status shows it has finished, choose Reload settings.`,
          error: true,
        },
      });
      return;
    }
    confirmTimer = setTimeout(() => {
      confirmTimer = undefined;
      if (state.awaitingJob) void read(state.notice);
    }, applyConfirmationDelays[confirmAttempts++]);
  };

  const drain = () => {
    if (refreshQueued && !state.busy && !state.loading && !state.blocked) void read(state.notice);
  };

  const save = async (formKey: number) => {
    const { agent, targetRevision, summary, form, replaceUnknown } = state;
    if (!active || !summary || !form || !canSave(state) || formKey !== state.formKey) return;
    const { settings } = settingsFromForm(form);
    if (!settings) return;
    const mine = ++generation;
    const name = nameOf(agent);
    set({ busy: "save", notice: null });
    try {
      const saved = verified(
        await rpc.save({
          targetRevision,
          agent,
          revision: summary.revision,
          replaceUnknown: !summary.known && replaceUnknown,
          settings,
        }),
        agent,
      );
      if (mine !== generation) return;
      adopt(saved, {
        message: `Saved on this host. ${name} keeps its current settings until you apply.`,
        error: false,
      });
    } catch {
      if (mine !== generation) return;
      try {
        const latest = verified(await rpc.read({ targetRevision, agent }), agent);
        if (mine !== generation) return;
        // The response was lost or refused; report only what the host confirms.
        if (latest.revision !== summary.revision && sameAgentSettings(latest.desired, settings))
          adopt(latest, {
            message: `Your settings for ${name} are saved on this host. The status above shows whether they are applied.`,
            error: false,
          });
        else if (latest.revision !== summary.revision || latest.pending !== summary.pending)
          adopt(latest, {
            message: `The saved settings for ${name} changed and do not contain your edits. Review the latest saved settings, then edit again.`,
            error: true,
          });
        else
          set({
            summary: latest,
            busy: null,
            notice: {
              message: "Cannot save these settings. Your edits are kept; check them and try again.",
              error: true,
            },
          });
      } catch {
        if (mine !== generation) return;
        set({
          busy: null,
          notice: {
            message:
              "Cannot save these settings or reload the saved ones. Your edits are kept; try again.",
            error: true,
          },
        });
      }
    } finally {
      if (mine === generation) drain();
    }
  };

  // `revision` and `formKey` are what the owner saw when pressing Apply or
  // Retry apply; a press rendered for another agent or revision is dropped.
  const apply = async (revision: number, formKey: number) => {
    const { agent, targetRevision, summary } = state;
    if (!active || !summary || !canApply(state)) return;
    if (summary.revision !== revision || formKey !== state.formKey) return;
    const mine = ++generation;
    const name = nameOf(agent);
    stopConfirming();
    set({ busy: "apply", notice: null });
    try {
      await rpc.apply({ targetRevision, agent, revision });
      if (mine !== generation) return;
      set({
        busy: null,
        awaitingJob: true,
        notice: {
          message: `Apply started for ${name}. This section refreshes when the setup job finishes.`,
          error: false,
        },
      });
      confirm(null);
    } catch {
      if (mine !== generation) return;
      try {
        const latest = verified(await rpc.read({ targetRevision, agent }), agent);
        if (mine !== generation) return;
        if (latest.revision !== revision)
          adopt(latest, {
            message: `The saved settings for ${name} changed since you reviewed them. Review the latest saved settings, then apply.`,
            error: true,
          });
        else if (!latest.pending)
          // Nothing is in flight: it was refused, never arrived, or finished.
          adopt(latest, outcome(latest, name));
        else {
          // The host accepted it and has not finished; confirm before writes.
          adopt(latest, {
            message: `Cannot confirm whether the apply for ${name} finished. Checking its status…`,
            error: true,
          });
          set({ awaitingJob: true });
          confirm(latest);
        }
      } catch {
        if (mine !== generation) return;
        // Neither outcome is known; confirm before allowing writes.
        set({
          busy: null,
          awaitingJob: true,
          notice: {
            message: `Cannot confirm whether the apply for ${name} started. Checking its status…`,
            error: true,
          },
        });
        confirm(null);
      }
    } finally {
      if (mine === generation) drain();
    }
  };

  return {
    getSnapshot: () => state,
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    /** Mirror the parent's props. Safe to call on every render. */
    configure(props: {
      targetRevision: string;
      agents: Agent[];
      blocked: boolean;
      job: Job | null;
    }) {
      const key = jobKeyOf(props.job);
      const finished = jobKey !== undefined && key !== jobKey && key !== "running";
      jobKey = key;
      const agents = props.agents.filter(
        (agent, index) =>
          props.agents.findIndex(({ pubkey }) => pubkey === agent.pubkey) === index,
      );
      if (!sameAgents(agents, state.agents)) set({ agents });
      active = true;
      const confirming = state.awaitingJob || state.busy === "apply";
      if (props.blocked !== state.blocked) {
        set({ blocked: props.blocked });
        // A visible job pauses confirmation; its end triggers a read.
        if (confirming) {
          stopConfirming();
          if (!props.blocked) refreshQueued = true;
        }
      }
      if (props.targetRevision !== state.targetRevision) {
        set({ targetRevision: props.targetRevision });
        if (state.agent || state.notice) clear("");
        return;
      }
      if (state.agent && !agents.some(({ pubkey }) => pubkey === state.agent)) {
        clear("");
        return;
      }
      if (!state.agent) return;
      if (finished) refreshQueued = true;
      if (!state.summary && !state.failed && !state.loading) refreshQueued = true;
      drain();
    },
    select,
    /** `formKey` is the rendered form's; a late edit for another form is dropped. */
    edit(patch: Partial<AgentSettingsForm>, formKey: number) {
      if (!active || !state.form || !isEditable(state) || formKey !== state.formKey) return;
      // Bound what one paste can make the editor store and validate.
      const limits = agentSettingsLimits;
      const form = { ...state.form, ...patch };
      let notice = state.notice?.error ? state.notice : null;
      if (patch.model !== undefined) form.model = patch.model.slice(0, limits.modelText);
      if (patch.instructions !== undefined)
        form.instructions = patch.instructions.slice(0, limits.instructionsText);
      if (patch.environment !== undefined) {
        const text = patch.environment.slice(0, limits.environmentText + 1);
        const credentials = environmentCredentialLines(text);
        if (credentials.length) {
          // Keep the previous draft; the rejected text is never stored.
          form.environment = state.form.environment;
          notice = {
            message: `Line ${credentials.slice(0, limits.errors).join(", ")} looked like a credential, so that change was not accepted. Add credentials through the account setup; this field is for nonsecret settings.`,
            error: true,
          };
        } else form.environment = text;
      }
      set({ form, notice });
    },
    setReplaceUnknown(replaceUnknown: boolean, formKey: number) {
      if (active && isEditable(state) && formKey === state.formKey) set({ replaceUnknown });
    },
    discard(formKey: number) {
      if (!active || !state.summary || !isEditable(state) || formKey !== state.formKey) return;
      set({
        form: formFromSettings(baseline(state.summary)),
        formKey: state.formKey + 1,
        replaceUnknown: false,
        notice: null,
      });
    },
    /** A successful reload is the explicit way out of an unconfirmed apply. */
    refresh(formKey: number) {
      if (!active || !state.agent || state.busy || state.loading || state.blocked) return;
      if (formKey !== state.formKey) return;
      stopConfirming();
      if (state.awaitingJob) set({ awaitingJob: false });
      void read();
    },
    save,
    apply,
    /**
     * Fence in-flight results and refuse actions after unmount. A later
     * configure() reactivates the controller and resumes any confirmation.
     */
    dispose() {
      active = false;
      generation += 1;
      clearTimeout(confirmTimer);
      confirmTimer = undefined;
      if (state.loading || state.busy || state.awaitingJob) refreshQueued = true;
      // An apply still in flight may have been accepted: keep it unresolved.
      const awaitingJob = state.awaitingJob || state.busy === "apply";
      if (state.loading || state.busy) state = { ...state, loading: false, busy: null, awaitingJob };
    },
  };
}

export type AgentSettingsController = ReturnType<typeof createAgentSettingsController>;

/** A controller already configured with the first props, so the first render is correct. */
export function startAgentSettings(
  rpc: AgentSettingsRpc,
  props: Parameters<AgentSettingsController["configure"]>[0],
) {
  const controller = createAgentSettingsController(rpc);
  controller.configure(props);
  return controller;
}

function statusRows(
  summary: AgentSettingsSummary,
  name: string,
  awaitingJob: boolean,
): { label: string; hint?: string }[] {
  if (summary.pending)
    return [
      {
        label: summary.applyStatus === "refused" ? `The manager refused the apply for ${name}.` : `An apply for ${name} may not have finished.`,
        hint: summary.applyStatus === "refused" ? "Retry apply keeps the same verification thread and launch settings with a new request ID. Editing stays paused until confirmed." : "Retry apply sends the same saved request again. Editing stays paused until the apply is confirmed.",
      },
    ];
  if (awaitingJob)
    return [{ label: `Applying the saved settings for ${name}. Wait for the setup job to finish.` }];
  if (isReplacement(summary))
    return summary.known
      ? [
          {
            label: `Current detailed settings for ${name} are unavailable on this host.`,
            hint: `This host recorded how ${name} was launched, but not these settings. The form starts from defaults, which are not ${name}'s current values. Saving and applying replaces its launch settings.`,
          },
        ]
      : [
          {
            label: `This host has no launch record for ${name}.`,
            hint: `The form starts from defaults, which are not ${name}'s current values. Confirm the replacement before saving.`,
          },
        ];
  if (summary.desired && summary.applied && sameAgentSettings(summary.desired, summary.applied))
    return [{ label: "Saved settings match the last apply confirmed from this host." }];
  if (summary.desired)
    return [
      {
        label: "Saved on this host and not yet applied.",
        hint: "Apply deploys the saved settings. Unsaved edits are never applied.",
      },
    ];
  return [{ label: "Showing the settings last applied from this host." }];
}

/** Pure view of a snapshot. Uses no hooks. */
export function AgentSettingsView({
  snapshot,
  controller,
  theme,
}: {
  snapshot: AgentSettingsSnapshot;
  controller: AgentSettingsController;
  theme?: PluginSurfaceProps["theme"];
}) {
  const { agents, agent, summary, form, loading, failed, busy, blocked, notice } = snapshot;
  const name = agents.find(({ pubkey }) => pubkey === agent)?.name || "this agent";
  const editable = isEditable(snapshot);
  const validation = form ? settingsFromForm(form) : null;
  const dirty = isDirty(snapshot);
  const runtime = agentRuntimes.find(({ id }) => id === form?.runtime) ?? agentRuntimes[0];
  // Bind callbacks to what this render shows.
  const { formKey } = snapshot;
  const edit = (patch: Partial<AgentSettingsForm>) => controller.edit(patch, formKey);
  const textStyle = theme ? { color: theme.colors.foreground } : undefined;
  const multiline = {
    multiline: true,
    autoCapitalize: "none" as const,
    autoCorrect: false,
    editable,
    style: [
      {
        minHeight: 96,
        minWidth: 280,
        width: "100%" as const,
        textAlignVertical: "top" as const,
        borderWidth: 1,
        borderRadius: 6,
        borderColor: theme?.colors.border ?? "rgba(128, 128, 128, 0.5)",
        paddingHorizontal: 8,
        paddingVertical: 6,
        opacity: editable ? 1 : 0.6,
      },
      textStyle,
    ],
  };

  return (
    <SettingsSection title="Remote agent settings">
      <SettingsCard>
        {agents.length === 0 ? (
          <SettingsRow label="No remote agent on this host can be edited." hint={agentSettingsRecovery} />
        ) : (
          <SettingsSelect
            label="Agent to configure"
            hint="Choosing an agent only loads its settings. Nothing is applied until you choose Apply."
            value={agent}
            disabled={blocked || !!busy}
            onValueChange={controller.select}
            options={[
              { label: "Choose an agent", value: "" },
              ...agents.map(({ pubkey, name: label }) => ({
                label:
                  agents.filter((entry) => entry.name === label).length > 1 || !label
                    ? `${label || "Unnamed agent"} (${pubkey.slice(0, 12)})`
                    : label,
                value: pubkey,
              })),
            ]}
          />
        )}
        {agent && loading && !summary && <SettingsRow label={`Loading settings for ${name}…`} />}
        {agent && failed && (
          <SettingsRow
            label={
              summary
                ? `Cannot reload settings for ${name}. Unsaved edits are kept; reload before saving or applying.`
                : `Cannot read settings for ${name}.`
            }
            error={agentSettingsRecovery}
          />
        )}
        {summary &&
          statusRows(summary, name, snapshot.awaitingJob).map((row) => (
            <SettingsRow key={row.label} label={row.label} hint={row.hint} />
          ))}
        {summary && (
          <SettingsRow
            label="When applied settings take effect"
            hint={`Apply updates ${name}'s registration for sessions that start afterwards. A thread that is already running may keep its current settings.`}
          />
        )}
        {summary && form && validation && (
          <>
            <SettingsSelect<AgentRuntime>
              label="Harness"
              value={form.runtime}
              disabled={!editable}
              onValueChange={(value) => edit({ runtime: value })}
              options={agentRuntimes.map(({ id, label }) => ({ label, value: id }))}
            />
            <SettingsInput
              key={`model-${snapshot.formKey}`}
              label="Model"
              hint={runtime.modelHint}
              initialValue={form.model}
              disabled={!editable}
              error={validation.errors.model}
              onChangeText={(value: string) => edit({ model: value })}
            />
            <SettingsSelect<AgentEffort | "">
              label="Reasoning effort"
              hint="Used when the model offers it; otherwise the model's default applies."
              value={form.effort}
              disabled={!editable}
              onValueChange={(value) => edit({ effort: value })}
              options={[
                { label: "Harness default", value: "" },
                ...agentEfforts.map(({ id, label }) => ({ label, value: id })),
              ]}
            />
            <SettingsSwitch
              label="Fast mode"
              hint="Used when the model offers it."
              value={form.fast}
              disabled={!editable}
              onValueChange={(value) => edit({ fast: value })}
            />
            <SettingsRow
              label="Instructions"
              hint={`Up to ${agentSettingsLimits.instructionsBytes / 1024} KiB. Saving an empty field removes the instructions.`}
              error={validation.errors.instructions}
            >
              <TextInput
                {...multiline}
                accessibilityLabel={`Instructions for ${name}`}
                maxLength={agentSettingsLimits.instructionsText}
                value={form.instructions}
                onChangeText={(value: string) => edit({ instructions: value })}
              />
            </SettingsRow>
            <SettingsRow
              label="Nonsecret environment"
              hint={`Launch settings for this agent only, one NAME=value per line, up to ${agentSettingsLimits.environmentEntries}, such as TZ=UTC or LANG=en_US.UTF-8. Never enter credentials. Credential, command and Ghost Kitchen runtime variables are refused, but this check cannot recognize every secret.`}
              error={validation.errors.environment.join("\n") || null}
            >
              <TextInput
                {...multiline}
                accessibilityLabel={`Environment variables for ${name}`}
                maxLength={agentSettingsLimits.environmentText + 1}
                value={form.environment}
                onChangeText={(value: string) => edit({ environment: value })}
              />
            </SettingsRow>
            {!summary.known && !summary.pending && (
              <SettingsSwitch
                label={`Replace ${name}'s unknown launch settings with these values`}
                value={snapshot.replaceUnknown}
                disabled={!editable}
                onValueChange={(value) => controller.setReplaceUnknown(value, formKey)}
              />
            )}
            {dirty && (
              <SettingsAction
                label="You have unsaved changes."
                actionLabel="Discard changes"
                disabled={!editable}
                onPress={() => controller.discard(formKey)}
              />
            )}
            <SettingsAction
              label="Save on this host only. The remote agent does not change."
              actionLabel="Save settings"
              disabled={!canSave(snapshot)}
              onPress={() => void controller.save(formKey)}
            />
            <SettingsAction
              label={
                summary.pending
                  ? `Finish the earlier apply for ${name} with its saved request`
                  : dirty
                    ? "Save or discard your changes before applying."
                    : !summary.desired
                      ? "Save settings before applying."
                      : confirmedApply(summary)
                        ? "The saved settings are already applied."
                        : `Deploy the saved settings to ${name}`
              }
              actionLabel={summary.pending ? "Retry apply" : "Apply saved settings"}
              disabled={!canApply(snapshot)}
              onPress={() => void controller.apply(summary.revision, formKey)}
            />
          </>
        )}
        {notice && (
          <View accessibilityLiveRegion="polite">
            {notice.error ? (
              <SettingsRow label={`Settings for ${name}`} error={notice.message} />
            ) : (
              <SettingsRow label={notice.message} />
            )}
          </View>
        )}
        {agent && (summary || failed) && (
          <SettingsAction
            label="Reload the saved settings and apply status from this host"
            actionLabel="Reload settings"
            disabled={loading || !!busy || blocked}
            onPress={() => controller.refresh(formKey)}
          />
        )}
      </SettingsCard>
    </SettingsSection>
  );
}

/**
 * Per-agent launch settings for agents whose signer this host holds. Render
 * it only on an admitted, configured owner host, with the global setup job.
 * Each target gets its own controller, so a previous target's form, actions
 * and late results never render after the target changes.
 */
export function AgentSettingsEditor(props: AgentSettingsEditorProps) {
  return <TargetAgentSettings key={props.targetRevision} {...props} />;
}

function TargetAgentSettings({
  targetRevision,
  agents,
  disabled,
  job,
  theme,
}: AgentSettingsEditorProps) {
  const read = useRpc(agentSettingsRead);
  const save = useRpc(agentSettingsSave);
  const apply = useRpc(agentSettingsApply);
  const calls = useRef({ read, save, apply });
  calls.current = { read, save, apply };
  const blocked = disabled || job?.phase === "running";
  const [controller] = useState(() =>
    startAgentSettings(
      {
        read: (input) => calls.current.read(input),
        save: (input) => calls.current.save(input),
        apply: (input) => calls.current.apply(input),
      },
      { targetRevision, agents, blocked, job },
    ),
  );
  useEffect(() => controller.configure({ targetRevision, agents, blocked, job }));
  useEffect(() => () => controller.dispose(), [controller]);
  const snapshot = useSyncExternalStore(
    controller.subscribe,
    controller.getSnapshot,
    controller.getSnapshot,
  );
  return <AgentSettingsView snapshot={snapshot} controller={controller} theme={theme} />;
}
