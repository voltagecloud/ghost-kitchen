import { SettingsAction, SettingsCard, SettingsRow, SettingsSection } from "@getpaseo/plugin/client/ui";
import { defaultWorkspaceName } from "./workspace-form";

/** `people`: other people in the channel; null or absent when unknown. */
type Channel = { channel_id: string; name: string; people?: number | null };
type Workspace = { slug: string; channel: string; directory: string };

/** What the team channel step shows. */
export type TeamChannelStep =
  | { kind: "hidden" }
  | { kind: "unknown" }
  | { kind: "none" }
  | { kind: "offer"; channels: Channel[] };

/**
 * Once one of your workspaces exists, so your own channel works: the
 * channels you share with other people that have no workspace of yours. A
 * channel whose members could not be read is never offered, and never
 * counted as having nobody else in it.
 */
export function teamChannelStep(channels: readonly Channel[], workspaces: readonly Workspace[]): TeamChannelStep {
  if (!workspaces.length) return { kind: "hidden" };
  const yours = new Set(workspaces.map(({ channel }) => channel));
  const shared = channels.filter(({ people }) => (people ?? 0) > 0);
  const offer = shared.filter(({ channel_id }) => !yours.has(channel_id));
  if (offer.length) return { kind: "offer", channels: offer };
  // Every channel you share with teammates already has a workspace of yours.
  if (shared.length) return { kind: "hidden" };
  if (channels.some(({ people }) => people == null)) return { kind: "unknown" };
  return { kind: "none" };
}

/** What sharing means in a channel with teammates, said before the owner picks agents. */
export const teamSharing =
  "New workspace opens with the channel chosen. Agents you add there start private: only you can invoke them, and your other agents cannot hand them work there. Turn on Share the agents you add, or share one later in Agents in channels, and your teammates in that channel can invoke it and its configured tools.";

const label = (channels: readonly Channel[], channel: Channel) => {
  const name = channel.name ? `#${channel.name}` : channel.channel_id;
  return channels.filter(({ name: other }) => other === channel.name).length > 1 ? `${name} (${channel.channel_id})` : name;
};

/**
 * "Set up your team channel": after your first workspace, one action per
 * channel you share with teammates opens New workspace with it chosen.
 */
export function TeamChannel({
  channels,
  workspaces,
  disabled,
  onSetUp,
}: {
  channels: readonly Channel[];
  workspaces: readonly Workspace[];
  disabled: boolean;
  onSetUp(channel: string, workspaceName: string): void;
}) {
  const step = teamChannelStep(channels, workspaces);
  if (step.kind === "hidden") return null;
  return (
    <SettingsSection title="Set up your team channel">
      <SettingsCard>
        {step.kind === "offer" && (
          <>
            <SettingsRow
              label="You have a workspace. Next, add one for a channel you share with teammates, so your hosted daemon can work there too."
              hint={teamSharing}
            />
            {step.channels.map((channel) => {
              const name = label(channels, channel);
              const people = channel.people === 1 ? "1 other person" : `${channel.people} other people`;
              return (
                <SettingsAction
                  key={channel.channel_id}
                  label={`${name}: you and ${people}, and no workspace of yours yet`}
                  actionLabel={`Set up ${name}`}
                  disabled={disabled}
                  onPress={() => onSetUp(channel.channel_id, defaultWorkspaceName(channel.name, workspaces))}
                />
              );
            })}
          </>
        )}
        {step.kind === "none" && (
          <SettingsRow
            label="You are not in a channel with teammates yet."
            hint="A channel admin adds you from People in channels in their Ghost Kitchen Setup. Then choose Refresh Ghost Kitchen access and channels, and this step offers that channel."
          />
        )}
        {step.kind === "unknown" && (
          <SettingsRow
            label="Whether you share a channel with teammates: unknown."
            hint="Who is in your channels could not be read. Choose Refresh Ghost Kitchen access and channels to retry."
          />
        )}
      </SettingsCard>
    </SettingsSection>
  );
}
