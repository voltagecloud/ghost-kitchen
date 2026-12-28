import { linkedGoals, useLinkedGoals, type GoalRead, type UseGoals } from "./linked-goals";
import type { PluginClientContext, PluginTheme, PluginTimelineItemProps } from "@getpaseo/plugin/client";
import { useAgent } from "@getpaseo/plugin/client";
import { Markdown } from "@getpaseo/plugin/client/ui";
import { useEffect, useLayoutEffect, useMemo, useState, useSyncExternalStore, type ComponentType } from "react";
import { Pressable, StyleSheet, Text, View } from "react-native";
import { z } from "zod";
import { threadControl, type ActivitySnapshot, type InboxSnapshot, type ThreadSummary } from "../shared/contracts";
import { contributeThreadPill } from "./thread-pill";
import { freshness } from "../shared/thread-status.mjs";
import { useNowSecs } from "./clock";
import { useDecisionFocus } from "./open-thread";
import { personColor } from "../shared/colors.mjs";
import { THREAD_KEY } from "../shared/handoffs.mjs";
import { CHANNEL_KEY, PROVIDER } from "../shared/threads.mjs";
import {
  KINDS, KIND_VERSION, PRIVATE_TEXT, bubbleColors, controlLine, onRoute, ownerLine, progressLine, roleWord, roster, routeOf, safeMarkdown,
} from "../shared/thread-view.mjs";

type Colors = PluginTheme["colors"];
type Route = { channel: string; root: string };
// Items are validated by the server transformer (shared/thread-view.mjs
// `parseItem`); the renderer still requires the route fields it checks.
const item = z.object({ channel: z.string(), root: z.string() }).passthrough();
type Item = z.infer<typeof item> & {
  type: string; id: string; at: number; role: "you" | "person" | "agent"; author: string; name: string;
  owner: string | null; ownerName: string | null; colorKey: string;
  body?: string; state?: string; reason?: string; text?: string; action?: "stop" | "resume";
};

/** The session's recorded route, or null when it is not a Ghost Kitchen thread. */
export function useRoute(agentId: string): Route | null {
  const provider = useAgent(agentId, (agent) => agent.provider);
  const recorded = useAgent(agentId, (agent) => JSON.stringify([agent.metadata?.[CHANNEL_KEY] ?? null, agent.metadata?.[THREAD_KEY] ?? null])) ?? "[]";
  if (provider !== PROVIDER) return null;
  const [channel, thread] = JSON.parse(recorded);
  return routeOf({ ...(channel === null ? {} : { [CHANNEL_KEY]: channel }), [THREAD_KEY]: thread });
}

/** Bind both surfaces to the active Paseo tab and viewer, independently of the projected data. */
export function goalHook(useActivity: () => ActivitySnapshot | null,
  getActivity: () => ActivitySnapshot | null,
  useRead: ((parentId: string, generation: number, route: Route | null) => GoalRead | null) & Pick<UseGoals, "revoke">): UseGoals {
  // One instance per client, shared by all cards and the pill. A fresh role
  // denial fences old grants even after the popover closes. Only a new
  // authorized read started in the new generation may restore them.
  const generations = new Map<string, number>();
  const listeners = new Set<() => void>();
  const subscribe = (listener: () => void) => {
    listeners.add(listener);
    return () => { listeners.delete(listener); };
  };
  function useGoals(parentId: string) {
    const route = useRoute(parentId);
    const current = () => generations.get(route?.channel ?? "") ?? 0;
    const generation = useSyncExternalStore(subscribe, current, current);
    const read = useRead(parentId, generation, route);
    const activity = useActivity();
    const goals = linkedGoals(parentId, route, activity, read?.generation === generation ? read : null, useNowSecs());
    const focus = useDecisionFocus();
    // An open may outlive the tab or the activity grant that showed its link.
    const scope = useMemo(() => ({ active: false }), [
      parentId, route?.channel, route?.root, generation, activity?.viewer, activity?.marker?.epoch,
      activity?.status, activity?.channels.find((c) => c.channel === route?.channel)?.canPost,
    ]);
    useLayoutEffect(() => {
      scope.active = true;
      return () => { scope.active = false; };
    }, [scope]);
    const stillAllowed = () => {
      // The subscription may already have withdrawn access before React commits.
      const live = getActivity();
      return scope.active && current() === generation && live?.status === "live" &&
        live.viewer === activity?.viewer && live.marker?.epoch === activity?.marker?.epoch &&
        live.channels.some((c) => c.channel === route?.channel && c.canPost === true) &&
        !freshness(live, Math.floor(Date.now() / 1000)).stale;
    };
    return goals.map(({ open, ...goal }) => ({
      ...goal,
      focused: !!focus && !!goal.decisionId && focus.parentId === parentId && focus.runId === goal.runId && focus.decisionId === goal.decisionId,
      open: open ? (mounted: () => boolean) => open(() => mounted() && stillAllowed()) : null,
    })).sort((a, b) => Number(b.focused) - Number(a.focused));
  }
  useGoals.revoke = (channel: string) => {
    generations.set(channel, (generations.get(channel) ?? 0) + 1);
    useRead.revoke?.(channel);
    for (const listener of listeners) listener();
  };
  return useGoals;
}

/**
 * The renderer route check (Decision 9): a row shows only in the session
 * whose recorded channel and root are the item's. Anything else, including a
 * session whose route is not recorded yet, renders nothing.
 */
function routed(Row: ComponentType<{ data: Item; colors: Colors; at: number }>) {
  return function RoutedRow({ item: timeline, agentId, theme, timestamp }: PluginTimelineItemProps<Item>) {
    const route = useRoute(agentId);
    if (!onRoute(timeline.data, route)) return null;
    const at = Math.floor((timestamp?.getTime?.() ?? Date.now()) / 1000);
    return <Row data={timeline.data} colors={theme.colors} at={at} />;
  };
}

/** The name in the person's color, with the role in words next to it. */
function Speaker({ data, colors, align }: { data: Item; colors: Colors; align?: "right" }) {
  const shade = personColor(data.colorKey, colors, colors.foreground);
  return (
    <View accessible accessibilityRole="header" accessibilityLabel={`${data.name}, ${roleWord(data.role)}${data.role === "agent" ? `, ${ownerLine(data)}` : ""}`}
      style={[styles.speaker, align === "right" && styles.right]}>
      <Text numberOfLines={1} style={[styles.name, { color: shade }]}>{data.role === "you" ? "You" : data.name}</Text>
      <View style={[styles.badge, { borderColor: shade }]}>
        <Text style={[styles.badgeText, { color: colors.foreground }]}>{data.role === "agent" ? ownerLine(data) : roleWord(data.role)}</Text>
      </View>
    </View>
  );
}

/** A person's message: a bubble in their color; the viewer's own on the right. */
const PersonMessage = routed(({ data, colors }) => {
  const { border, fill } = bubbleColors(data.colorKey, colors);
  const own = data.role === "you";
  return (
    <View testID="buzz-person-message" style={[styles.bubbleRow, own && styles.right]}>
      <Speaker data={data} colors={colors} align={own ? "right" : undefined} />
      <View style={[styles.bubble, { borderColor: border, backgroundColor: fill }]}>
        <Markdown>{safeMarkdown(data.body)}</Markdown>
      </View>
    </View>
  );
});

/** An agent's reply: Markdown, not a bubble, with an owner-colored border and chip. */
const AgentReply = routed(({ data, colors }) => (
  <View testID="buzz-agent-reply" style={[styles.reply, { borderLeftColor: personColor(data.colorKey, colors, colors.border) }]}>
    <Speaker data={data} colors={colors} />
    <Markdown>{safeMarkdown(data.body)}</Markdown>
  </View>
));

/** A compact row in words, with the speaker's color on its left edge only. */
function Compact({ data, colors, text, testID }: { data: Item; colors: Colors; text: string; testID: string }) {
  return (
    <View testID={testID} accessible accessibilityLabel={text}
      style={[styles.compact, { borderLeftColor: personColor(data.colorKey, colors, colors.border) }]}>
      <Text style={[styles.compactText, { color: colors.foregroundMuted }]}>{text}</Text>
    </View>
  );
}

/** Freshness is decided when the row renders, and again each minute (`useNowSecs`). */
const Progress = routed(({ data, colors }) => {
  const nowSecs = useNowSecs();
  return <Compact data={data} colors={colors} testID="buzz-progress" text={progressLine(data, nowSecs)} />;
});

const PrivateActivity = routed(({ data, colors }) => (
  <Compact data={data} colors={colors} testID="buzz-private-activity" text={`${data.name} · ${PRIVATE_TEXT}`} />
));

const Control = routed(({ data, colors }) => (
  <Compact data={data} colors={colors} testID="buzz-control" text={controlLine(data)} />
));

/** The name chip before a run of tool calls from one of the viewer's agents. */
const ToolBurst = routed(({ data, colors }) => (
  <View testID="buzz-tool-burst" style={styles.burst}>
    <Speaker data={data} colors={colors} />
    <Text style={[styles.compactText, { color: colors.foregroundMuted }]}>Tool calls</Text>
  </View>
));

const RENDERERS: [string, ComponentType<PluginTimelineItemProps<Item>>][] = [
  [KINDS.person, PersonMessage], [KINDS.agent, AgentReply], [KINDS.progress, Progress],
  [KINDS.private, PrivateActivity], [KINDS.control, Control], [KINDS.tools, ToolBurst],
];

/** The thread of `route` in the activity snapshot, if the snapshot has it. */
export function threadOf(snapshot: ActivitySnapshot | null, route: Route | null): ThreadSummary | null {
  if (!snapshot || !route) return null;
  for (const channel of snapshot.channels) {
    if (channel.channel !== route.channel) continue;
    const found = [...channel.threads, ...(channel.older ?? [])].find((thread) => thread.root === route.root);
    if (found) return found;
  }
  return null;
}

type Action = "stop" | "resume";
/**
 * The Pause all agents / Resume control. After the CLI confirms a control,
 * it is `sent`: pending until the snapshot shows it. The first newer
 * snapshot may have been read before the control was published, so only
 * when a second newer snapshot still disagrees does it become `unconfirmed`.
 */
type Sending = { phase: "idle" } | { phase: "confirm" } | { phase: "sending"; action: Action }
  | { phase: "sent"; action: Action; last: number | null; newer: number } | { phase: "unconfirmed"; action: Action }
  | { phase: "failed"; message: string };

function Button({ label, name, hint, onPress, colors, primary, disabled }: {
  label: string; name?: string; hint?: string; onPress: () => void; colors: Colors; primary?: boolean; disabled?: boolean;
}) {
  return (
    <Pressable accessibilityRole="button" accessibilityLabel={name ?? label} accessibilityHint={hint}
      accessibilityState={{ disabled: Boolean(disabled) }} disabled={disabled} onPress={onPress}
      style={({ pressed }) => [styles.button, { borderColor: colors.border, opacity: disabled ? 0.5 : pressed ? 0.65 : 1 },
        primary && { backgroundColor: colors.surface2 }]}>
      <Text accessible={false} style={[styles.buttonText, { color: colors.foreground }]}>{label}</Text>
    </Pressable>
  );
}

/** An RPC a roster action calls: a `defineRpc` contract. */
type RosterRpc = Parameters<PluginClientContext["rpc"]>[0];
type ThreadAgent = NonNullable<ThreadSummary["agents"]>[number];

/**
 * Optional actions other features add to the roster strip; see `roster` in
 * shared/thread-view.mjs. Both callbacks are asked only for a `viewer`, and
 * each action shows only to the viewer it was returned for. The add entry's
 * RPC gets the thread's `{ channel, root }`.
 */
export type RosterActions = {
  viewer?: string | null;
  agentAction?: (agent: ThreadAgent, viewer: string) => { label: string; rpc: RosterRpc; args?: Record<string, unknown> } | null;
  addAction?: (thread: ThreadSummary, viewer: string) => { label: string; rpc: RosterRpc } | null;
};

type Acting = { phase: "idle" } | { phase: "sending"; label: string } | { phase: "done"; label: string } | { phase: "failed"; message: string };

/**
 * The roster strip below a thread session's conversation, and its Pause all
 * agents / Resume control. Each person and agent row says the name and the
 * state in words; the colored dot only repeats who it is. With `actions`, an
 * agent row can carry one primary action and the strip an "Add people or
 * agents" entry; without them the strip is unchanged.
 */
export function threadFooter(client: PluginClientContext, useActivity: () => ActivitySnapshot | null, actions: RosterActions = {}) {
  const { viewer = null, agentAction, addAction } = actions;
  return function ThreadFooter({ agentId, theme }: { agentId: string; theme: PluginTheme }) {
    const route = useRoute(agentId);
    const snapshot = useActivity();
    const nowSecs = useNowSecs();
    const thread = threadOf(snapshot, route);
    const [sending, setSending] = useState<Sending>({ phase: "idle" });
    const [acting, setActing] = useState<Acting>({ phase: "idle" });
    // Only the snapshot's `thread.paused` (the human `humanPause` found) says paused.
    const paused = Boolean(thread?.paused);
    const refreshedAt = snapshot?.refreshedAt ?? null;
    useEffect(() => {
      setSending((current) => {
        if (current.phase !== "sent") return current;
        if ((current.action === "stop") === paused) return { phase: "idle" };
        if (refreshedAt === current.last) return current;
        return current.newer >= 1 ? { phase: "unconfirmed", action: current.action } : { ...current, last: refreshedAt, newer: current.newer + 1 };
      });
    }, [refreshedAt, paused, sending.phase]);
    if (!route) return null;
    const { colors } = theme;
    const list = roster(thread, { nowSecs, viewer, agentAction, addAction });
    const mine = (action: { viewer: string | null } | undefined) => Boolean(action && viewer && action.viewer === viewer);
    const add = list?.add && mine(list.add) ? list.add : null;
    const hasActions = Boolean(add) || Boolean(list?.people.some((person) => person.agents.some((agent) => mine(agent.action))));
    const act = (label: string, rpc: RosterRpc, input: unknown) => {
      setActing({ phase: "sending", label });
      client.rpc(rpc, input as never).then(
        () => setActing({ phase: "done", label }),
        (error: unknown) => setActing({ phase: "failed", message: error instanceof Error ? error.message : String(error) }),
      );
    };
    // A sent control is pending, and says so, until the snapshot shows it;
    // the buttons and the Paused chip follow the snapshot only.
    const agrees = (action: Action) => (action === "stop") === paused;
    const pending = sending.phase === "sent" && !agrees(sending.action) ? sending.action : null;
    const unconfirmed = sending.phase === "unconfirmed" && !agrees(sending.action) ? sending.action : null;
    const send = (action: Action) => {
      const base = refreshedAt;
      setSending({ phase: "sending", action });
      client.rpc(threadControl, { channel: route.channel, root: route.root, action }).then(
        () => setSending({ phase: "sent", action, last: base, newer: 0 }),
        (error: unknown) => setSending({ phase: "failed", message: error instanceof Error ? error.message : String(error) }),
      );
    };
    const muted = { color: colors.foregroundMuted };
    return (
      <View testID="buzz-thread-footer" style={[styles.footer, { borderColor: colors.border }]}>
        <Text accessibilityRole="header" style={[styles.footerTitle, { color: colors.foreground }]}>In this thread</Text>
        {list && list.people.length > 0 ? list.people.map((person) => {
          const line = (
            <Text key={person.pubkey ?? person.name} style={[styles.rosterLine, { color: colors.foreground }]}>
              <Text accessible={false} style={{ color: personColor(person.pubkey, colors, colors.foregroundMuted) }}>● </Text>
              {person.text}
            </Text>
          );
          const rows = person.agents.filter((agent) => mine(agent.action));
          if (rows.length === 0) return line;
          return [line, ...rows.map((agent) => (
            <View key={`action:${agent.pubkey}`} testID="buzz-thread-agent-action" style={styles.actions}>
              <Text style={[styles.rosterLine, { color: colors.foreground }]}>{agent.name}</Text>
              <Button label={agent.action.label} name={`${agent.action.label}: ${agent.name}`} primary colors={colors}
                disabled={acting.phase === "sending"} onPress={() => act(agent.action.label, agent.action.rpc, agent.action.args)} />
            </View>
          ))];
        }) : <Text style={[styles.rosterLine, muted]}>No roster yet: it refreshes every minute.</Text>}
        {add ? (
          <View testID="buzz-thread-add" style={styles.actions}>
            <Button label={add.label} colors={colors} disabled={acting.phase === "sending"}
              onPress={() => act(add.label, add.rpc, { channel: route.channel, root: route.root })} />
          </View>
        ) : null}
        <View style={styles.chips}>
          {list?.meeting ? <Text style={[styles.chip, { borderColor: colors.border, color: colors.foreground }]}>Meeting</Text> : null}
          {list?.paused ? <Text style={[styles.chip, { borderColor: colors.border, color: colors.foreground }]}>Paused by {list.paused.name}</Text> : null}
          {pending ? <Text testID="buzz-thread-control-pending" style={[styles.chip, { borderColor: colors.border, color: colors.foregroundMuted }]}>
            {pending === "stop" ? "Pause pending" : "Resume pending"}</Text> : null}
        </View>
        <View style={styles.actions}>
          {sending.phase === "confirm" ? (
            <>
              <Text style={[styles.rosterLine, { color: colors.foreground }]}>Pause every agent in this thread?</Text>
              <Button label="Pause all agents now" primary colors={colors} onPress={() => send("stop")} />
              <Button label="Cancel" colors={colors} onPress={() => setSending({ phase: "idle" })} />
            </>
          ) : paused ? (
            <Button label="Resume" hint="Lets the agents in this thread work again" primary colors={colors}
              disabled={sending.phase === "sending"} onPress={() => send("resume")} />
          ) : (
            <Button label="Pause all agents" hint="Asks for confirmation, then stops every agent in this thread" primary colors={colors}
              disabled={sending.phase === "sending"} onPress={() => setSending({ phase: "confirm" })} />
          )}
        </View>
        <Text accessibilityLiveRegion="polite" style={[styles.rosterLine, sending.phase === "failed" || unconfirmed ? { color: colors.statusWarning } : muted]}>
          {sending.phase === "sending" ? (sending.action === "stop" ? "Sending the pause…" : "Sending the resume…")
            : pending === "stop" ? "Pause sent. The roster shows it after its next update."
              : pending === "resume" ? "Resume sent. The roster shows it after its next update."
                : unconfirmed === "stop" ? "The thread does not show the pause. The agents may still be running; try again."
                  : unconfirmed === "resume" ? "The thread still shows the pause; try again."
                    : sending.phase === "failed" ? sending.message : ""}
        </Text>
        {hasActions ? (
          <Text testID="buzz-thread-action-status" accessibilityLiveRegion="polite"
            style={[styles.rosterLine, acting.phase === "failed" ? { color: colors.statusWarning } : muted]}>
            {acting.phase === "sending" ? `${acting.label}: sending…` : acting.phase === "done" ? `${acting.label}: sent.`
              : acting.phase === "failed" ? acting.message : ""}
          </Text>
        ) : null}
      </View>
    );
  };
}

/**
 * Register the thread view: one renderer per item kind and, on apps with
 * chat footers (0.21), the roster strip with Pause all agents. Hosts without
 * timeline renderers keep the plain rows.
 */
export function contributeThreadView(client: PluginClientContext, useActivity: () => ActivitySnapshot | null, actions: RosterActions = {},
  useInbox?: () => InboxSnapshot | null, useGoals = useLinkedGoals) {
  const cleanups: (() => void)[] = [];
  if (typeof client.addTimelineRenderer === "function") {
    for (const [kind, Component] of RENDERERS) {
      cleanups.push(client.addTimelineRenderer({ kind, version: KIND_VERSION, schema: item, Component }));
    }
  }
  // Paseo 0.21 apps: the "In this thread" composer pill and its roster
  // popover replace the strip that scrolls with the conversation.
  if (useInbox && typeof client.addComposerPillItem === "function") {
    cleanups.push(contributeThreadPill(client, useActivity, useInbox, useGoals));
    return () => { for (const cleanup of cleanups) cleanup(); };
  }
  const footer = (client as { addChatFooterItem?: (item: { id: string; Component: ComponentType<{ agentId: string; theme: PluginTheme }> }) => () => void }).addChatFooterItem;
  if (typeof footer === "function") {
    cleanups.push(footer.call(client, { id: "buzz-thread-roster", Component: threadFooter(client, useActivity, actions) }));
  }
  return () => { for (const cleanup of cleanups) cleanup(); };
}

const styles = StyleSheet.create({
  speaker: { flexDirection: "row", alignItems: "center", gap: 6 },
  right: { alignSelf: "flex-end", alignItems: "flex-end" },
  name: { fontSize: 13, lineHeight: 18, fontWeight: "600", flexShrink: 1 },
  badge: { borderWidth: 1, borderRadius: 4, paddingHorizontal: 6, paddingVertical: 1 },
  badgeText: { fontSize: 11, lineHeight: 16, fontWeight: "500" },
  bubbleRow: { gap: 4, paddingVertical: 4, maxWidth: "85%" },
  bubble: { borderWidth: 1, borderRadius: 12, paddingHorizontal: 12, paddingVertical: 8 },
  reply: { borderLeftWidth: 3, paddingLeft: 10, gap: 4, paddingVertical: 4 },
  compact: { borderLeftWidth: 3, paddingLeft: 8, paddingVertical: 2 },
  compactText: { fontSize: 12, lineHeight: 18 },
  burst: { gap: 2, paddingTop: 4 },
  footer: { borderTopWidth: 1, paddingVertical: 8, gap: 4 },
  footerTitle: { fontSize: 12, lineHeight: 16, fontWeight: "600" },
  rosterLine: { fontSize: 12, lineHeight: 18 },
  chips: { flexDirection: "row", flexWrap: "wrap", gap: 4 },
  chip: { borderWidth: 1, borderRadius: 4, paddingHorizontal: 6, fontSize: 11, lineHeight: 16 },
  actions: { flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: 8 },
  button: { minHeight: 44, borderWidth: 1, borderRadius: 7, paddingHorizontal: 12, justifyContent: "center" },
  buttonText: { fontSize: 13, lineHeight: 18, fontWeight: "500" },
});
