import { LinkedGoal, useLinkedGoals, type UseGoals } from "./linked-goals";
import type { PluginClientContext, PluginTimelineItemProps } from "@getpaseo/plugin/client";
import { openExternalUrl, usePaseo } from "@getpaseo/plugin/client";
import { Icon } from "@getpaseo/plugin/client/ui";
import { useEffect, useRef, useState } from "react";
import { Platform, Pressable, StyleSheet, Text, View } from "react-native";
import { z } from "zod";
import { HANDOFF_KIND, HANDOFF_VERSION, THREAD_KEY, summarizeHandoff } from "../shared/handoffs.mjs";
import { requestThread, type ThreadTarget } from "./open-thread";
import { workerOpen, workerChat, WORKER_CHAT } from "../shared/contracts";
import { routeOf } from "../shared/thread-view.mjs";
import { watchHandoff } from "./handoff-watch.mjs";

const handoff = z.object({
  childId: z.string().min(1).max(128),
  label: z.string().min(1).max(120),
  title: z.string().max(200),
});

type Handoff = z.infer<typeof handoff>;
type Progress = ReturnType<typeof summarizeHandoff>;

type HandoffState = { progress: Progress | null; epoch?: string; error: string | null };

function useHandoff(childId: string, parentId: string, retry: number) {
  const paseo = usePaseo();
  const [state, setState] = useState<HandoffState>({ progress: null, error: null });
  // What the current watch verified, for this child and parent only.
  const verified = useRef<{ childId: string; parentId: string; state: HandoffState } | null>(null);
  // `retry` restarts the watch: a new read, and a live slot if one is free.
  // The new watch keeps the verified progress until its own read replaces it.
  useEffect(() => {
    const kept = verified.current;
    const seed = kept?.childId === childId && kept.parentId === parentId ? kept.state : undefined;
    return watchHandoff(paseo, childId, parentId, (next: HandoffState) => {
      verified.current = { childId, parentId, state: next };
      setState(next);
    }, { seed });
  }, [paseo, childId, parentId, retry]);
  return state;
}

const fullTimestamp = new Intl.DateTimeFormat(undefined, { dateStyle: "long", timeStyle: "short" });
const time = new Intl.DateTimeFormat(undefined, { hour: "numeric", minute: "2-digit" });
const day = new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric" });

function WorkerButton({ client, target, theme }: {
  client: PluginClientContext; target: ThreadTarget; theme: PluginTimelineItemProps<Handoff>["theme"];
}) {
  const [failed, setFailed] = useState(false);
  const { colors } = theme;
  return (
    <View>
      <Pressable accessibilityRole="button" accessibilityLabel="Open worker chat"
        onPress={() => {
          setFailed(false);
          try {
            requestThread((input) => client.openScreen(input), target);
          } catch {
            setFailed(true);
          }
        }}
        style={({ pressed }) => [styles.action, styles.primary, {
          backgroundColor: colors.accent, borderColor: colors.accent, opacity: pressed ? 0.72 : 1,
        }]}>
        <View accessible={false}><Icon name="MessageSquare" size={15} color={colors.accentForeground} /></View>
        <Text accessible={false} style={[styles.actionText, styles.primaryText, { color: colors.accentForeground }]}>Open worker chat</Text>
      </Pressable>
      {failed ? <Text accessibilityRole="alert" style={{ color: colors.foregroundMuted }}>
        Could not open this chat. Reconnect or update Paseo and try again.
      </Text> : null}
    </View>
  );
}

function HandoffCard({ client, item, agentId, theme, useGoals }: PluginTimelineItemProps<Handoff> & { client: PluginClientContext; useGoals: UseGoals }) {
  const { childId, label, title } = item.data;
  const [expanded, setExpanded] = useState(false);
  const [retry, setRetry] = useState(0);
  const [failedLink, setFailedLink] = useState<string | null>(null);
  const { progress, error } = useHandoff(childId, agentId, retry);
  const goals = useGoals(agentId);
  const goal = progress ? goals.find((entry) => entry.childId === childId) : null;
  const { colors } = theme;
  const muted = { color: colors.foregroundMuted };
  const text = { color: colors.foreground };
  const date = progress?.updatedAt ? new Date(progress.updatedAt) : null;
  const status = progress?.status ?? "Delegated";
  const active = ["Starting", "Awaiting pickup", "Picked up", "Running"].includes(status);
  const needsAnswer = ["Blocked", "Waiting on an answer", "Lost contact", "Unconfirmed", "Ended"].includes(status);
  const statusColor = needsAnswer ? colors.statusWarning
    : status === "Finished" ? colors.statusSuccess : active ? colors.accent : colors.foregroundMuted;
  const taskTitle = progress?.title || title || label;
  const route = routeOf({ [THREAD_KEY]: progress?.thread });
  const child = async (current: boolean) => (await client.rpc(workerOpen, {
    parentId: agentId, childId, ...(!current && route && { expected: route }),
  })).agentId;
  const target: ThreadTarget | null = progress && !progress.archived
    ? { child, hasRoute: !!route, title: taskTitle, worker: true }
    : route && { ...route, title: taskTitle, worker: true };
  const pulls = progress?.pulls ?? [];
  const detail = progress?.detail;
  const recent = progress?.activity ?? [];
  const activity = recent[0]?.text === detail ? recent.slice(1) : recent;
  const hasActivity = Boolean(detail) || activity.length > 0;
  const showLinkError = failedLink && pulls.includes(failedLink);
  return (
    <View
      testID="buzz-handoff-card"
      style={[styles.card, { borderColor: colors.border, backgroundColor: colors.surface1 },
        (active || needsAnswer) && { borderLeftColor: statusColor }]}
    >
      <View style={styles.header}>
        <View accessible={false} style={[styles.symbol, { backgroundColor: colors.surface2 }]}>
          <Icon name="MessagesSquare" size={18} color={colors.foreground} />
        </View>
        <View style={styles.identity}>
          <Text accessibilityRole="header" style={[styles.title, text]} numberOfLines={2}>{taskTitle}</Text>
          <View style={styles.metadata}>
            {taskTitle !== label ? <Text style={[styles.secondary, muted]} numberOfLines={1}>{label}</Text> : null}
            {date && Number.isFinite(date.getTime()) ? (
              <Text accessibilityLabel={`Updated ${fullTimestamp.format(date)}`} style={[styles.secondary, muted]}>
                Updated {(date.toDateString() === new Date().toDateString() ? time : day).format(date)}
              </Text>
            ) : null}
          </View>
        </View>
        <View style={[styles.status, { backgroundColor: colors.surface0 }]}>
          <View accessible={false} style={[styles.dot, { backgroundColor: statusColor }]} />
          <Text style={[styles.statusText, { color: statusColor }]}>{status}</Text>
        </View>
      </View>
      {goal ? <LinkedGoal goal={goal} colors={colors} /> : null}
      {detail ? <Text numberOfLines={expanded ? undefined : 3} style={[styles.detail, text]}>{detail}</Text> : null}
      {error ? (
        <View style={[styles.notice, { backgroundColor: colors.surface0 }]}>
          <Text accessibilityLiveRegion="polite" style={[styles.noticeText, muted]}>{error}</Text>
          <Pressable accessibilityRole="button" accessibilityLabel="Refresh status"
            onPress={() => setRetry((count) => count + 1)}
            style={({ pressed }) => [styles.action, { opacity: pressed ? 0.65 : 1 }]}>
            <View accessible={false}><Icon name="RefreshCw" size={15} color={colors.foregroundMuted} /></View>
            <Text accessible={false} style={[styles.actionText, text]}>Refresh status</Text>
          </Pressable>
        </View>
      ) : null}
      {target || pulls.length > 0 || hasActivity ? (
        <View style={[styles.footer, { borderTopColor: colors.border }]}>
          {target ? <WorkerButton client={client} target={target} theme={theme} /> : null}
          {pulls.map((url: string) => {
            const [repository, number] = url.slice("https://github.com/".length).split("/pull/");
            const prLabel = `PR #${number} · ${repository}`;
            return (
              <Pressable key={url} accessibilityRole="link" accessibilityLabel={prLabel}
                {...Platform.select({ web: { href: url } })}
                onPress={(event) => {
                  event.preventDefault();
                  void openExternalUrl(url).catch(() => setFailedLink(url));
                }}
                style={({ pressed }) => [styles.action, styles.pull, {
                  borderColor: colors.border, opacity: pressed ? 0.65 : 1,
                }]}>
                <Text accessible={false} numberOfLines={1} style={[styles.actionText, styles.pullLabel, text]}>{prLabel}</Text>
                <View accessible={false}><Icon name="ExternalLink" size={15} color={colors.foregroundMuted} /></View>
              </Pressable>
            );
          })}
          {hasActivity ? (
            <Pressable accessibilityRole="button" accessibilityState={{ expanded }}
              accessibilityLabel={expanded ? "Hide recent activity" : "Show recent activity"}
              onPress={() => setExpanded((open) => !open)}
              style={({ pressed }) => [styles.action, { opacity: pressed ? 0.65 : 1 }]}>
              <Text accessible={false} style={[styles.actionText, muted]}>Recent activity</Text>
              <View accessible={false}>
                <Icon name={expanded ? "ChevronUp" : "ChevronDown"} size={16} color={colors.foregroundMuted} />
              </View>
            </Pressable>
          ) : null}
        </View>
      ) : null}
      {showLinkError ? (
        <Text style={[styles.secondary, muted]} selectable accessibilityLiveRegion="polite">
          Could not open the pull request. Copy its link: {failedLink}
        </Text>
      ) : null}
      {expanded && activity.length > 0 ? (
        <View style={[styles.activity, { borderLeftColor: colors.border }]}>
          {activity.map((entry, index) => (
            <Text key={`${entry.timestamp}:${index}`} style={[styles.secondary, muted]}>{entry.text}</Text>
          ))}
        </View>
      ) : null}
    </View>
  );
}

const styles = StyleSheet.create({
  card: { borderWidth: 1, borderLeftWidth: 3, borderRadius: 12, padding: 12, gap: 10 },
  header: { flexDirection: "row", alignItems: "flex-start", gap: 10 },
  symbol: { width: 34, height: 34, borderRadius: 8, alignItems: "center", justifyContent: "center" },
  identity: { flex: 1, minWidth: 0, gap: 4 },
  title: { fontSize: 16, lineHeight: 21, fontWeight: "600" },
  metadata: { flexDirection: "row", flexWrap: "wrap", columnGap: 10, rowGap: 2 },
  secondary: { fontSize: 12, lineHeight: 17 },
  status: { flexDirection: "row", alignItems: "center", gap: 6, borderRadius: 12, paddingHorizontal: 8, paddingVertical: 4 },
  dot: { width: 6, height: 6, borderRadius: 3 },
  statusText: { fontSize: 12, lineHeight: 16, fontWeight: "600" },
  detail: { fontSize: 14, lineHeight: 20 },
  notice: { flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: 4, paddingHorizontal: 8, borderRadius: 6 },
  noticeText: { fontSize: 13, lineHeight: 18, flexShrink: 1, paddingVertical: 5 },
  footer: { flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: 8, borderTopWidth: 1, paddingTop: 8 },
  action: { minHeight: 44, flexDirection: "row", alignItems: "center", gap: 6, paddingHorizontal: 10, borderRadius: 8 },
  primary: { borderWidth: 1 },
  primaryText: { fontWeight: "600" },
  pull: { borderWidth: 1, maxWidth: "100%" },
  pullLabel: { flexShrink: 1 },
  actionText: { fontSize: 13, lineHeight: 18, fontWeight: "500" },
  activity: { borderLeftWidth: 2, marginLeft: 4, paddingLeft: 12, gap: 6 },
});

export function contributeHandoffs(client: PluginClientContext, useGoals = useLinkedGoals) {
  if (typeof client.addTimelineRenderer !== "function") return () => {};
  const stopChat = client.addTimelineRenderer({
    kind: WORKER_CHAT, version: 1, schema: workerChat,
    Component: ({ item, theme }: PluginTimelineItemProps<z.infer<typeof workerChat>>) => (
      <View style={[styles.card, { borderColor: theme.colors.border }]}>
        <Text accessibilityRole="header" style={[styles.title, { color: theme.colors.foreground }]}>{item.data.title}</Text>
        <WorkerButton client={client} theme={theme} target={{ ...item.data, worker: true }} />
      </View>
    ),
  });
  const stopCard = client.addTimelineRenderer({
    kind: HANDOFF_KIND, version: HANDOFF_VERSION, schema: handoff, Component: (props: PluginTimelineItemProps<Handoff>) => (
      <HandoffCard key={JSON.stringify([props.agentId, props.item.data.childId])} {...props} client={client} useGoals={useGoals} />
    ),
  });
  return () => { stopCard(); stopChat(); };
}
