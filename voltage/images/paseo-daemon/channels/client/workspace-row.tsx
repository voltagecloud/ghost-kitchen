// The workspace row item: the state and title of the workspace's most
// urgent Ghost Kitchen thread (`shared/status.mjs`), which opens that thread.
import type { PluginClientContext, PluginWorkspaceRowBadgeItemProps } from "@getpaseo/plugin/client";
import { useAgents, useWorkspace, useWorkspaces } from "@getpaseo/plugin/client";
import { WorkspaceRowBadge, type WorkspaceRowBadgeTone } from "@getpaseo/plugin/client/ui";
import { useMemo } from "react";
import { Platform, Pressable, StyleSheet, View, type GestureResponderEvent } from "react-native";
import type { ActivitySnapshot, InboxSnapshot } from "../shared/contracts";
import { ACTIVITY, ROW_RANK, STATES, boardOf, rowLink, sessionSummary } from "../shared/status.mjs";
import { requestThread } from "./open-thread";

type State = keyof typeof STATES;
type Card = NonNullable<ReturnType<typeof boardOf>>["own"][number];

/**
 * The board of `workspaceId` on host `hostId` with the workspace's channel
 * summary, or null before activity arrives or when the workspace is bound to
 * no channel. Each new activity snapshot, about once a minute, keeps a card
 * that went quiet past the window off the row.
 */
export function useWorkspaceBoard(workspaceId: string, hostId: string, snapshot: ActivitySnapshot | null, inbox: InboxSnapshot | null) {
  const directory = useWorkspace(workspaceId, (workspace) => workspace.directory);
  const directoryWorkspaces = useWorkspaces({
    hosts: [hostId],
    where: (workspace) => !!directory && !workspace.background && !workspace.archivingAt
      && workspace.directory.replace(/\/+$/, "") === directory.replace(/\/+$/, ""),
  });
  // Grouping by each session's summary reads every field the board needs in
  // one subscription, and re-renders only when one of them changes.
  const groups = useAgents({
    hosts: [hostId],
    where: (agent) => sessionSummary(agent) !== null,
    groupBy: (agent) => JSON.stringify(sessionSummary(agent)),
  });
  return useMemo(() => boardOf({ workspaceId, directory, snapshot, groups, inbox,
    directoryWorkspaceIds: directoryWorkspaces.map((ref) => ref.id), now: Math.floor(Date.now() / 1000),
  }), [workspaceId, directory, snapshot, groups, inbox, directoryWorkspaces]);
}

const stateOf = (state: string) => STATES[state as State];

const ago = (seconds: number) => {
  const delta = Math.max(0, Math.floor(Date.now() / 1000) - seconds);
  if (delta < 60) return "just now";
  if (delta < 3600) return `${Math.floor(delta / 60)}m ago`;
  if (delta < 86400) return `${Math.floor(delta / 3600)}h ago`;
  return `${Math.floor(delta / 86400)}d ago`;
};
/** A card's newest Ghost Kitchen event in words, `Last reply 2h ago`. */
const activityText = (activity: Card["activity"]) =>
  activity ? `${ACTIVITY[activity.kind as keyof typeof ACTIVITY]} ${ago(activity.at)}` : "No Ghost Kitchen activity in 24 hours";
const clip = (text: string, length: number) => {
  const characters = Array.from(text);
  return characters.length > length ? `${characters.slice(0, length - 1).join("").trimEnd()}…` : text;
};

/**
 * The workspace row item: only what the next decision needs, the state and
 * title of the workspace's most urgent thread and how many more of its
 * threads need someone or run. While none does, it shows the workspace's
 * newest recent quiet thread instead. Pressing it opens that thread: the
 * session bound to it, or the thread as a session (`thread.open`), through
 * the Ghost Kitchen mentions screen, because a row item has no navigation of its own.
 * The rest of the row still opens the workspace. Nothing renders
 * without a recent thread, and the item is a link only on a host that can
 * open a screen.
 */
export function workspaceStatusItem(client: PluginClientContext, useActivity: () => ActivitySnapshot | null,
  useInbox: () => InboxSnapshot | null) {
  return function WorkspaceStatus({ workspaceId, host }: PluginWorkspaceRowBadgeItemProps) {
    const board = useWorkspaceBoard(workspaceId, host.id, useActivity(), useInbox());
    const link = rowLink(workspaceId, board);
    if (!link || !board) return null;
    const { title, more } = link;
    // A quiet thread shows as Quiet, whatever its session state.
    const state = stateOf(link.state).rank > ROW_RANK ? { label: "Quiet", icon: "MessageSquare", tone: "muted" } : stateOf(link.state);
    const badges = (
      <>
        <WorkspaceRowBadge icon={state.icon} label={`${state.label}: ${clip(title, 40)}`} tone={state.tone as WorkspaceRowBadgeTone} />
        {/* The count keeps its width; the title gives way first. */}
        {more > 0 ? <View style={styles.count}><WorkspaceRowBadge label={`+${more}`} tone="muted" /></View> : null}
      </>
    );
    const accessibilityLabel = `Ghost Kitchen thread ${state.label}, ${activityText(link.activity)}: ${title}${more > 0 ? `, ${more} more` : ""}`;
    if (typeof client.openScreen !== "function") {
      return <View accessible accessibilityLabel={accessibilityLabel} style={styles.row}>{badges}</View>;
    }
    // Like the row's own pull request link: the press stays on this item.
    const keep = (event: GestureResponderEvent) => event.stopPropagation();
    const go = () => requestThread((input) => client.openScreen(input), {
      channel: board.channel.channel, root: link.root, title, directory: board.channel.directory,
      agentId: board.own.find((card) => card.root === link.root)?.agentId ?? null,
    });
    // On the web the row is a native button around this item. Enter on a
    // focused descendant would press the row, and the browser sends no click
    // to a link without an address, so the link handles Enter itself.
    const keyboard = Platform.select({
      web: {
        onKeyDown: (event: { key: string; preventDefault(): void; stopPropagation(): void }) => {
          if (event.key !== "Enter") return;
          event.preventDefault();
          event.stopPropagation();
          go();
        },
      },
    });
    return (
      <Pressable accessibilityRole="link" hitSlop={4} {...keyboard} accessibilityLabel={accessibilityLabel}
        accessibilityHint="Opens this thread's session"
        onPressIn={keep}
        onPress={(event) => {
          keep(event);
          go();
        }}
        style={({ pressed }) => [styles.row, { opacity: pressed ? 0.6 : 1 }]}>
        {badges}
      </Pressable>
    );
  };
}

const styles = StyleSheet.create({
  row: { flexDirection: "row", alignItems: "center", gap: 4, minWidth: 0, flexShrink: 1 },
  count: { flexShrink: 0 },
});
