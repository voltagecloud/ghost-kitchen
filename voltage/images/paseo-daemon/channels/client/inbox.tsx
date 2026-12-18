import type { PluginClientContext, PluginScreenProps } from "@getpaseo/plugin/client";
import { FlatList } from "@getpaseo/plugin/client/ui";
import { useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { Pressable, StyleSheet, Text, View } from "react-native";
import { InboxCard, NeedsYouCard, inboxDirectory, type InboxAction } from "./inbox-card";
import {
  inboxItems, inboxMarkRead, threadOpen, inboxAssist,
  type ActivitySnapshot, type InboxSnapshot, type InboxItem, type ThreadAgent, type ThreadSummary,
} from "../shared/contracts";
import { RECENT_SECS, threadKey } from "../shared/status.mjs";
import { FUTURE_SKEW_SECS, effectiveState } from "../shared/progress.mjs";
import { useNowSecs } from "./clock";
import { INBOX_SCREEN, focusQuestion, takeThreadRequest, useThreadRequest, type ThreadRequest } from "./open-thread";

export { INBOX_SCREEN };
let snapshot: InboxSnapshot | null = null;
const listeners = new Set<() => void>();
const store = {
  subscribe(listener: () => void) { listeners.add(listener); return () => { listeners.delete(listener); }; },
  read: () => snapshot,
};
export const useInbox = () => useSyncExternalStore(store.subscribe, store.read, store.read);
const attentionAt = (item: InboxItem) => item.owner_mention?.unread ? item.owner_mention.event_time : null;

/** A thread whose agents wait on a decision: its channel, its summary, and those agents. */
export type NeedsYou = { key: string; channel: string; thread: ThreadSummary; agents: ThreadAgent[]; at: number };

/**
 * Whether `agent` asks for a decision at `nowSecs` by fresh evidence: a
 * verified progress summary that says `needs-you`, posted within the
 * activity window and not dated in the future. Anyone in the thread may see
 * that state as a word; only its owner is asked.
 */
const asksForDecision = (agent: ThreadAgent, nowSecs: number) => agent.source === "summary" && agent.at !== null
  && effectiveState(agent, nowSecs).state === "needs-you"
  && agent.at <= nowSecs + FUTURE_SKEW_SECS && nowSecs - agent.at <= RECENT_SECS;

/**
 * The threads of the activity `snapshot` with an agent of its viewer, the
 * daemon owner, that asks for a decision at `nowSecs`, once each across
 * workspaces that share a channel, newest summary first. Other owners'
 * agents wait on their own owners, not on the viewer. Without a viewer (an
 * older daemon) nothing waits on the viewer. The snapshot has states only
 * from public owners' summaries, so an owner whose workspace keeps activity
 * private gets no entry here; Paseo's own session attention still shows
 * their sessions.
 */
export function needsYouThreads(snapshot: ActivitySnapshot | null, nowSecs: number): NeedsYou[] {
  const viewer = snapshot?.viewer?.toLowerCase();
  const found = new Map<string, NeedsYou>();
  if (!viewer) return [];
  for (const channel of snapshot?.channels ?? []) {
    for (const thread of channel.threads) {
      const key = threadKey(channel.channel, thread.root);
      const agents = (thread.agents ?? []).filter((agent) => agent.owner?.pubkey.toLowerCase() === viewer && asksForDecision(agent, nowSecs));
      if (agents.length === 0 || found.has(key)) continue;
      found.set(key, { key, channel: channel.channel, thread, agents, at: Math.max(...agents.map((agent) => agent.at ?? 0)) });
    }
  }
  return [...found.values()].sort((a, b) => b.at - a.at || a.key.localeCompare(b.key));
}

/**
 * One inbox row: a mention item from the CLI, a thread that needs you from
 * the activity snapshot, or both for one thread. A thread that needs you is
 * unread and needs attention until its agents report another state; only a
 * mention can be marked read.
 */
export type InboxEntry = {
  key: string; channel: string; root: string; at: number; unread: boolean; attention: boolean;
  item: InboxItem | null; needs: NeedsYou | null;
};

/** The inbox rows of mention `items` and the threads that need you, one per thread. */
export function inboxEntries(items: readonly InboxItem[], needs: readonly NeedsYou[]): InboxEntry[] {
  const waiting = new Map(needs.map((entry) => [entry.key, entry]));
  const entries = items.map((item): InboxEntry => {
    const key = threadKey(item.channel, item.root_id);
    const need = waiting.get(key) ?? null;
    waiting.delete(key);
    const mentionAt = attentionAt(item);
    return {
      key, channel: item.channel, root: item.root_id, item, needs: need,
      unread: item.unread || need !== null, attention: mentionAt !== null || need !== null,
      at: Math.max(mentionAt ?? item.latest_event_time, need?.at ?? 0),
    };
  });
  for (const need of waiting.values()) {
    entries.push({ key: need.key, channel: need.channel, root: need.thread.root, item: null, needs: need, unread: true, attention: true, at: need.at });
  }
  return entries;
}

function groupThreads(entries: readonly InboxEntry[]) {
  const hasAttention = entries.some((entry) => entry.attention);
  return [true, false].flatMap((attention) => {
    const sorted = entries.filter((entry) => entry.attention === attention)
      .sort((a, b) => Number(b.unread) - Number(a.unread) || b.at - a.at
        || (b.item?.latest_event_id ?? "").localeCompare(a.item?.latest_event_id ?? "") || a.key.localeCompare(b.key));
    const channels = new Map<string, InboxEntry[]>();
    for (const entry of sorted) {
      const channel = channels.get(entry.channel.toLowerCase());
      if (channel) channel.push(entry);
      else channels.set(entry.channel.toLowerCase(), [entry]);
    }
    const heading = attention ? "Needs your attention" : hasAttention ? "Other threads" : "Threads by channel";
    return [...channels.values()].flatMap((channel, index) => channel.map((entry, row) => ({
      entry, startsChannel: row === 0,
      section: index === 0 && row === 0 ? heading : null,
    })));
  });
}

const describe = (error: unknown) => (error instanceof Error ? error.message : String(error));

/**
 * Opens the thread a workspace row asked for (`open-thread.ts`): its session,
 * or the thread as a session through `thread.open`. Only the newest open
 * while the screen is mounted navigates; a failure stays on the screen with
 * **Try again**.
 */
function useRequestedThread(client: PluginClientContext, navigation: PluginScreenProps["navigation"]) {
  const request = useThreadRequest();
  const [state, setState] = useState<{ request: ThreadRequest; error: string | null } | null>(null);
  const generation = useRef(0);
  // An open that finishes after the screen closed must not take the user anywhere.
  const mounted = useRef(false);
  useEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);
  const run = async (target: ThreadRequest, current = false) => {
    const id = ++generation.current;
    setState({ request: target, error: null });
    try {
      if (!navigation) throw new Error("This Paseo app cannot open sessions; update the app");
      const agentId = "child" in target ? await target.child(current) : target.agentId ?? (await client.rpc(threadOpen, {
        channel: target.channel, root: target.root, ...(target.worker && { worker: true }), ...(target.directory ? { directory: target.directory } : {}),
      })).agentId;
      if (id !== generation.current || !mounted.current) return;
      setState(null);
      navigation.openAgent({ agentId });
    } catch (error) {
      if (id === generation.current && mounted.current) setState({
        request: target,
        error: "child" in target && target.hasRoute
          ? "The worker chat may have changed. Open the current chat to check again."
          : target.worker ? "Paseo could not confirm this worker chat. Check workspace access or wait for the chat to finish switching, then try again." : describe(error),
      });
    }
  };
  useEffect(() => {
    if (request && takeThreadRequest(request)) void run(request);
  }, [request]);
  const action = state && "child" in state.request && state.request.hasRoute ? "Open current worker chat" : "Try again";
  return { state, action, retry: () => { if (state) void run(state.request, true); } };
}

/** Share mention data with the workspace and thread views. Decisions come from activity. */
export function contributeInbox(client: PluginClientContext, useActivity: () => ActivitySnapshot | null) {
  const handle = client.subscribe(inboxItems, {}, (event) => {
    snapshot = event;
    for (const listener of listeners) listener();
  }, { onClosed: ({ error }) => {
    snapshot = { status: "stale", supported: snapshot?.supported ?? null, error: error?.message ?? "Inbox connection closed", items: snapshot?.items ?? [] };
    for (const listener of listeners) listener();
  } });
  const title = (params: PluginScreenProps["params"]) => params?.view === "decisions" ? "Decisions needed" : "Ghost Kitchen mentions";
  function InboxScreen({ theme, navigation, params }: PluginScreenProps) {
    const decisions = params?.view === "decisions";
    const current = useInbox();
    const activity = useActivity();
    const feed = decisions ? activity : current;
    const channels = activity?.channels ?? [];
    const pending = useRef(new Set<string>());
    const [busy, setBusy] = useState<ReadonlySet<string>>(new Set());
    const [error, setError] = useState<string | null>(null);
    const [filter, setFilter] = useState<"all" | "unread">("all");
    const nowSecs = useNowSecs();
    const opening = useRequestedThread(client, navigation);
    const { channelNames, people, readOnly, threads } = useMemo(() => inboxDirectory(channels), [channels]);
    const { colors } = theme;
    const foreground = { color: colors.foreground };
    const muted = { color: colors.foregroundMuted };
    const items = inboxEntries(decisions ? [] : current?.items ?? [], needsYouThreads(activity, nowSecs));
    const unread = items.filter((entry) => entry.unread);
    const visible = groupThreads(!decisions && filter === "unread" ? unread : items);
    const act = async (entry: InboxEntry, action: InboxAction) => {
      const { key } = entry;
      if (pending.current.has(key)) return;
      pending.current.add(key); setBusy(new Set(pending.current)); setError(null);
      try {
        if (action === "read") { await client.rpc(inboxMarkRead, { root: entry.root }); return; }
        if (!navigation) throw new Error("This Paseo client cannot open sessions; update the app");
        const input = { channel: entry.channel, root: entry.root };
        const mention = entry.item?.owner_mention?.event_id ?? entry.item?.latest_event_id;
        if (mention) focusQuestion({ ...input, eventId: mention });
        const { agentId } = await client.rpc(action === "assist" ? inboxAssist : threadOpen, input);
        navigation.openAgent({ agentId });
        if (action === "reply") {
          // The imported agent's composer mounts after navigation.
          for (let attempt = 0; attempt < 20; attempt++) {
            const [composer] = client.composers({ agentId });
            if (composer) { await composer.focus(); return; }
            await new Promise<void>((resolve) => setTimeout(resolve, 50));
          }
          throw new Error("Session opened; the composer could not take focus. Open its tab to reply.");
        }
      } catch (cause) { setError(cause instanceof Error ? cause.message : "Inbox action failed; try again"); }
      finally { pending.current.delete(key); setBusy(new Set(pending.current)); }
    };
    return (
      <View style={styles.screen}>
        <Text accessibilityRole="header" style={[styles.title, foreground]}>{title(params)}</Text>
        {opening.state ? (
          opening.state.error === null ? (
            <Text accessibilityLiveRegion="polite" style={foreground}>Opening “{opening.state.request.title}”…</Text>
          ) : (
            <View style={styles.opening}>
              <Text accessibilityRole="alert" style={{ color: colors.statusDanger }}>
                Could not open “{opening.state.request.title}”: {opening.state.error}
              </Text>
              <Pressable accessibilityRole="button" accessibilityLabel={`${opening.action === "Try again" ? "Try again to open" : "Open current worker chat for"} ${opening.state.request.title}`}
                onPress={opening.retry} style={({ pressed }) => [styles.retry, { borderColor: colors.border, opacity: pressed ? 0.65 : 1 }]}>
                <Text accessible={false} style={[styles.label, foreground]}>{opening.action}</Text>
              </Pressable>
            </View>
          )
        ) : null}
        {!decisions && (current || items.length) ? (
          <View accessibilityRole="tablist" style={styles.filters}>
            {([ ["all", "All", items.length], ["unread", "Unread", unread.length] ] as const).map(([id, label, count]) => (
              <Pressable key={id} accessibilityRole="tab" accessibilityLabel={`${label}, ${count} ${count === 1 ? "thread" : "threads"}`}
                accessibilityState={{ selected: filter === id }} onPress={() => setFilter(id)}
                style={({ pressed }) => [styles.filter, { borderColor: filter === id ? colors.accent : colors.border,
                  backgroundColor: filter === id ? colors.surface2 : colors.surface1, opacity: pressed ? 0.65 : 1 }]}>
                <Text accessible={false} style={[styles.label, foreground]}>{label}</Text>
                <Text accessible={false} style={[styles.count, muted]}>{count}</Text>
              </Pressable>
            ))}
          </View>
        ) : null}
        {error || feed?.error ? <Text accessibilityRole="alert" style={{ color: colors.statusWarning }}>{error ?? feed?.error}</Text> : null}
        {!feed ? <Text style={muted}>Connecting to Ghost Kitchen…</Text> : null}
        {feed?.status === "stale" ? <Text style={muted}>Showing the last update.</Text> : null}
        <FlatList
          data={visible}
          keyExtractor={({ entry }) => entry.key}
          contentContainerStyle={styles.list}
          ListEmptyComponent={feed?.status === "live" && !opening.state ? (
            <Text style={[styles.empty, muted]}>
              {decisions ? "No decisions waiting." : filter === "unread" ? "No unread threads." : "No channel mentions in the last 24 hours."}
            </Text>
          ) : null}
          renderItem={({ item: { entry, startsChannel, section } }) => {
            const name = channelNames.get(entry.channel);
            const channel = name ? `#${name}` : "Shared channel";
            const { item, needs, key } = entry;
            return (
              <View style={styles.row}>
                {section ? <Text accessibilityRole="header" style={[styles.section, foreground]}>{section}</Text> : null}
                {startsChannel ? <Text accessibilityRole="header" style={[styles.channel, muted]}>{channel}</Text> : null}
                {item ? (
                  <InboxCard item={item} channel={channel} thread={threads.get(`${entry.channel}:${entry.root}`) ?? needs?.thread}
                    people={people} needs={needs} readOnly={readOnly.has(entry.channel)} nowSecs={nowSecs} colors={colors} busy={busy.has(key)} onAction={(action) => { void act(entry, action); }} />
                ) : needs ? (
                  <NeedsYouCard needs={needs} channel={channel} nowSecs={nowSecs} colors={colors} busy={busy.has(key)}
                    onOpen={() => { void act(entry, "open"); }} />
                ) : null}
              </View>
            );
          }}
        />
      </View>
    );
  }
  const cleanup = client.addScreen({ id: INBOX_SCREEN, title, Component: InboxScreen });
  return () => { handle(); cleanup(); snapshot = null; for (const listener of listeners) listener(); };
}

const styles = StyleSheet.create({
  screen: { width: "100%", maxWidth: 900, alignSelf: "center", flex: 1, paddingHorizontal: 12, paddingTop: 12, gap: 10 },
  title: { flexShrink: 1, fontSize: 23, lineHeight: 29, fontWeight: "700" },
  opening: { gap: 6, alignItems: "flex-start" },
  retry: { justifyContent: "center", borderWidth: 1, borderRadius: 8, minHeight: 44, paddingHorizontal: 10 },
  filters: { flexDirection: "row", gap: 8, flexWrap: "wrap" },
  filter: { flexDirection: "row", alignItems: "center", gap: 8, borderWidth: 1, borderRadius: 9, minHeight: 44, paddingHorizontal: 12 },
  label: { fontSize: 14, lineHeight: 18, fontWeight: "600" },
  count: { fontSize: 13, lineHeight: 18, fontVariant: ["tabular-nums"] },
  list: { paddingTop: 2, paddingBottom: 14 },
  row: { marginBottom: 8, gap: 6 },
  section: { marginTop: 8, fontSize: 17, lineHeight: 22, fontWeight: "700" },
  channel: { marginTop: 3, fontSize: 13, lineHeight: 18, fontWeight: "600" },
  empty: { paddingVertical: 24, textAlign: "center" },
});
