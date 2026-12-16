import { SettingsInput, SettingsRow, TextInput } from "@getpaseo/plugin/client/ui";
import { createRefusal, deriveSlug, parseSources, privacyNotice } from "../shared/workspaces";
import { sourceBox, sourcesHint } from "./workspaces";

type Workspace = { slug: string; channel: string; directory: string };

/** Choice value for creating another workspace when the channel has some. */
export const newWorkspace = "\0new";

/**
 * The default name for a channel's new workspace: the channel name, when it
 * yields a valid slug that none of the owner's workspaces uses. Otherwise
 * empty, so the owner types one. Never the channel ID.
 */
export function defaultWorkspaceName(channelName: string, workspaces: readonly Workspace[]) {
  const slug = deriveSlug(channelName);
  return slug && !workspaces.some((workspace) => workspace.slug === slug) ? channelName.trim() : "";
}

export type NewWorkspace = {
  /** The derived slug, which is the directory Paseo shows; null when none. */
  slug: string | null;
  sources: string[];
  /** A workspace of this channel already has the slug, so Prepare reuses it. */
  existing: Workspace | undefined;
  /** Why it cannot be created now, or null. */
  refusal: string | null;
};

/** What the typed name and sources would create, judged against known workspaces. */
export function planNewWorkspace(name: string, sourceText: string, channel: string, workspaces: readonly Workspace[]): NewWorkspace {
  const slug = deriveSlug(name.trim());
  const existing = slug ? workspaces.find((workspace) => workspace.slug === slug && workspace.channel === channel) : undefined;
  const parsed = parseSources(sourceText);
  const refusal = existing ? null : (createRefusal({ name, sources: parsed.sources, channel }, workspaces) ?? parsed.error);
  return { slug, sources: parsed.sources, existing, refusal };
}

/**
 * Whether First workspace is creating, and which workspace it reuses.
 * `choice` is the selected slug, `newWorkspace`, or "". A slug chosen for a
 * create keeps the form open until the list shows it, so a failed create
 * keeps the typed name and sources.
 */
export function chooseWorkspace(matching: readonly Workspace[], choice: string, plan: NewWorkspace) {
  const creating = matching.length === 0 || choice === newWorkspace || (!!choice && !matching.some(({ slug }) => slug === choice));
  return {
    creating,
    selected: creating ? plan.existing : (matching.find(({ slug }) => slug === choice) ?? matching[0]),
  };
}

/** Name and source inputs for a new workspace. Uses no hooks. */
export function NewWorkspaceFields(props: {
  /** Changes when the input should restart from `initialName`. */
  formKey: string;
  initialName: string;
  plan: NewWorkspace;
  sourceText: string;
  disabled: boolean;
  textStyle?: object;
  onName(name: string): void;
  onSources(text: string): void;
}) {
  const { plan } = props;
  const shown = plan.existing
    ? `This channel already has the workspace ${plan.existing.directory}. Prepare workspace reuses it; change its sources under Workspaces.`
    : plan.slug
      ? `Your hosted daemon shows this workspace in Paseo under the name you type, in the directory ${plan.slug}. You can rename it later in Workspaces; the directory cannot change.`
      : "A workspace's directory name is made from the letters a to z and digits in the name you type.";
  return (
    <>
      <SettingsInput
        key={props.formKey}
        label="Workspace name"
        hint={privacyNotice}
        initialValue={props.initialName}
        placeholder="For example Payments Review"
        disabled={props.disabled}
        onChangeText={props.onName}
      />
      {/* An empty name is a prompt, not an error. */}
      <SettingsRow label={shown} error={props.initialName.trim() ? plan.refusal : null} />
      {!plan.existing && (
        <SettingsRow label="Source repositories (optional)" hint={sourcesHint}>
          <TextInput
            accessibilityLabel="Source repositories (optional)"
            value={props.sourceText}
            multiline
            editable={!props.disabled}
            autoCapitalize="none"
            autoCorrect={false}
            maxLength={16 * 1024}
            style={[props.textStyle, sourceBox, { minHeight: 72 }]}
            onChangeText={props.onSources}
          />
        </SettingsRow>
      )}
    </>
  );
}
