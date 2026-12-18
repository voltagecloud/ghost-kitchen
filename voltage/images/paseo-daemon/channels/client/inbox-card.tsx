import type { PluginScreenProps } from "@getpaseo/plugin/client";
import { Icon } from "@getpaseo/plugin/client/ui";
import { useState } from "react";
import { Pressable, StyleSheet, Text, View } from "react-native";
import type { ChannelSummary, InboxItem, ThreadSummary } from "../shared/contracts";
import { personColor } from "../shared/colors.mjs";
import { stateWords } from "../shared/progress.mjs";
import { plainText } from "../shared/status.mjs";
import type { NeedsYou } from "./inbox";

type Colors = PluginScreenProps["theme"]["colors"];
export type InboxAction = "reply" | "open" | "assist" | "read";

const actions = [
  { id: "open", label: "Open thread", icon: "MessageSquare" },
  { id: "reply", label: "Reply", icon: "CornerUpLeft" },
  { id: "assist", label: "Hand to assistant", icon: "Bot" },
  { id: "read", label: "Mark read", icon: "Check" },
] as const;

const fullTimestamp = new Intl.DateTimeFormat(undefined, { dateStyle: "long", timeStyle: "short" });
const time = new Intl.DateTimeFormat(undefined, { hour: "numeric", minute: "2-digit" });
const day = new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric" });

/** Use names from the existing activity subscription, without another lookup per row. */
export function inboxDirectory(channels: readonly ChannelSummary[]) {
  const channelNames = new Map<string, string>();
  const threads = new Map<string, ThreadSummary>();
  const people = new Map<string, string>();
  const readOnly = new Set<string>();
  for (const channel of channels) {
    channelNames.set(channel.channel, channel.name);
    if (channel.canPost === false) readOnly.add(channel.channel);
    for (const thread of channel.threads) {
      threads.set(`${channel.channel}:${thread.root}`, thread);
      for (const person of thread.participants) {
        // Activity uses this abbreviated public key when a profile has no name.
        if (person.name !== `${person.pubkey.slice(0, 8)}…`) people.set(person.pubkey, person.name);
      }
    }
  }
  return { channelNames, people, readOnly, threads };
}

function excerpt(message: string) {
  const plain = message
    .replace(/^\s*(?:#{1,6}\s+|>\s*|[-*+]\s+)/gm, "")
    .replace(/\[([^\]\n]+)\]\(https?:\/\/[^\s)]+\)/g, "$1")
    .replace(/(?:https?|buzz):\/\/[^\s<>]+/g, "")
    .replace(/`|\*\*|__/g, "")
    .replace(/\b[0-9a-f]{20,}\b/gi, (hash) => `${hash.slice(0, 8)}…`)
    .replace(/\s+/g, " ")
    .trim();
  const characters = Array.from(plain);
  return characters.length > 220 ? `${characters.slice(0, 219).join("").trimEnd()}…` : plain;
}

/**
 * Who waits on a decision, as text with each owner's name in their color:
 * `Sam's agent Scout is waiting on a decision`. The words carry everything;
 * the color only marks the person.
 */
function NeedsLine({ needs, nowSecs, colors }: { needs: NeedsYou; nowSecs: number; colors: Colors }) {
  // Every agent here waits on a decision; `stateWords` gives the words the roster uses for it.
  const words = stateWords(needs.agents[0], nowSecs);
  return (
    <Text testID="buzz-inbox-needs-you-line" numberOfLines={2} style={[styles.meta, { color: colors.foreground }]}>
      {needs.agents.map((agent, index) => (
        <Text key={agent.pubkey}>
          {index > 0 ? (index === needs.agents.length - 1 ? " and " : ", ") : ""}
          <Text style={{ color: personColor(agent.owner?.pubkey, colors), fontWeight: "600" }}>{plainText(agent.owner?.name ?? "Unverified", 64)}</Text>
          {`'s agent ${plainText(agent.name, 64)}`}
        </Text>
      ))}
      {` ${needs.agents.length === 1 ? "is" : "are"} ${words}`}
    </Text>
  );
}

/**
 * A thread whose agents wait on a decision and that mentions no one in the
 * inbox: the thread's text, who waits, and **Open thread**. It leaves the
 * inbox once those agents report another state, so it has no Mark read.
 */
export function NeedsYouCard({ needs, channel, nowSecs = Math.floor(Date.now() / 1000), colors, busy, onOpen }: {
  needs: NeedsYou; channel: string; nowSecs?: number; colors: Colors; busy: boolean; onOpen(): void;
}) {
  const heading = excerpt(needs.thread.rootPreview || needs.thread.lastPreview || "") || "Channel thread";
  const rowLabel = `${Array.from(heading).slice(0, 85).join("")} in ${channel}`;
  const date = new Date(needs.at * 1000);
  const timestamp = (date.toDateString() === new Date().toDateString() ? time : day).format(date);
  return (
    <View testID="buzz-inbox-needs-you" style={[styles.card, { backgroundColor: colors.surface1, borderColor: colors.border, borderLeftColor: colors.accent }]}>
      <View style={styles.top}>
        <View style={styles.identity}>
          <Text accessibilityRole="header" numberOfLines={2} style={[styles.title, { color: colors.foreground }]}>{heading}</Text>
          <NeedsLine needs={needs} nowSecs={nowSecs} colors={colors} />
        </View>
        <View style={styles.status}>
          <Text accessibilityLabel={fullTimestamp.format(date)} style={[styles.meta, { color: colors.foregroundMuted }]}>{timestamp}</Text>
          <View style={styles.unread}>
            <View accessible={false} style={[styles.dot, { backgroundColor: colors.accent }]} />
            <Text style={[styles.meta, { color: colors.foreground }]}>Needs you</Text>
          </View>
        </View>
      </View>
      <View style={[styles.actions, { borderTopColor: colors.border }]}>
        <Pressable accessibilityRole="button" accessibilityLabel={`Open thread: ${rowLabel}`}
          accessibilityState={{ disabled: busy }} disabled={busy} onPress={onOpen}
          style={({ pressed }) => [styles.action, { backgroundColor: colors.accent, borderColor: colors.accent, borderWidth: 1, opacity: busy || pressed ? 0.65 : 1 }]}>
          <View accessible={false}><Icon name="MessageSquare" size={15} color={colors.accentForeground} /></View>
          <Text accessible={false} style={[styles.actionText, styles.primaryText, { color: colors.accentForeground }]}>Open thread</Text>
        </Pressable>
      </View>
    </View>
  );
}

export function InboxCard({ item, channel, thread, people, needs = null, readOnly = false, nowSecs = Math.floor(Date.now() / 1000), colors, busy, onAction }: {
  item: InboxItem;
  channel: string;
  thread?: ThreadSummary;
  people: ReadonlyMap<string, string>;
  /** The thread's agents that wait on a decision, when any do. */
  needs?: NeedsYou | null;
  /** The viewer's role cannot post here: no Reply, and the reason in words. */
  readOnly?: boolean;
  nowSecs?: number;
  colors: Colors;
  busy: boolean;
  onAction(action: InboxAction): void;
}) {
  const [expanded, setExpanded] = useState(false);
  const attention = item.owner_mention?.unread ? item.owner_mention : null;
  const shownId = attention?.event_id ?? item.latest_event_id;
  const sender = people.get(attention?.author ?? item.mentioning_author);
  const recipient = people.get(item.mentioned_key);
  const target = attention ? "you" : recipient;
  const attribution = target ? (sender ? `${sender} mentioned ${target}` : `Mentioned ${target}`) : sender ?? "Channel mention";
  const date = new Date((attention?.event_time ?? item.latest_event_time) * 1000);
  const validDate = Number.isFinite(date.getTime());
  const timestamp = validDate ? (date.toDateString() === new Date().toDateString() ? time : day).format(date) : null;
  const inboxRoot = item.latest_event_id === item.root_id ? item.preview : shownId === item.root_id ? attention?.preview : undefined;
  const rootText = excerpt(thread?.rootPreview || inboxRoot || "");
  const preview = excerpt(attention?.preview ?? item.preview);
  const heading = rootText || preview || "Channel thread";
  const rowLabel = `${Array.from(heading).slice(0, 85).join("")} in ${channel}`;
  const latest = item.latest_event_id !== shownId && item.latest_event_id !== item.root_id ? [{
    id: item.latest_event_id, at: item.latest_event_time, sender: people.get(item.mentioning_author), text: excerpt(item.preview),
  }] : [];
  const replies = [...latest, ...(thread?.recentReplies ?? [])
    .filter((reply) => reply.id !== shownId && reply.id !== item.latest_event_id)
    .map((reply) => ({ id: reply.id, at: reply.at, sender: people.get(reply.author.pubkey), text: excerpt(reply.preview) }))]
    .filter((reply) => reply.text).sort((a, b) => b.at - a.at || b.id.localeCompare(a.id)).slice(0, 3);
  const urgent = Boolean(attention || needs);
  const renderAction = ({ id, label, icon }: typeof actions[number]) => {
    const primary = id === "open" && urgent;
    return (
      <Pressable key={id} accessibilityRole="button" accessibilityLabel={`${label}: ${rowLabel}`}
        accessibilityState={{ disabled: busy }} disabled={busy}
        onPress={() => onAction(id)} style={({ pressed }) => [
          styles.action,
          primary
            ? { backgroundColor: colors.accent, borderColor: colors.accent, borderWidth: 1 }
            : id === "open" && { backgroundColor: colors.surface0, borderColor: colors.border, borderWidth: 1 },
          { opacity: busy || pressed ? 0.65 : 1 },
        ]}>
        <View accessible={false}>
          <Icon name={icon} size={15} color={primary ? colors.accentForeground : id === "open" ? colors.foreground : colors.foregroundMuted} />
        </View>
        <Text accessible={false} style={[styles.actionText, primary && styles.primaryText, { color: primary ? colors.accentForeground : colors.foreground }]}>{label}</Text>
      </Pressable>
    );
  };

  return (
    <View testID="buzz-inbox-card" style={[
      styles.card,
      { backgroundColor: colors.surface1, borderColor: colors.border },
      urgent && { borderLeftColor: colors.accent },
    ]}>
      <View style={styles.top}>
        <View style={styles.identity}>
          <Text accessibilityRole="header" numberOfLines={expanded ? undefined : 2} style={[styles.title, { color: colors.foreground }]}>{heading}</Text>
          <Text numberOfLines={1} style={[styles.meta, { color: colors.foregroundMuted }]}>
            {attribution}
          </Text>
          {needs ? <NeedsLine needs={needs} nowSecs={nowSecs} colors={colors} /> : null}
        </View>
        <View style={styles.status}>
          {timestamp ? (
            <Text accessibilityLabel={fullTimestamp.format(date)} style={[styles.meta, { color: colors.foregroundMuted }]}>
              {timestamp}
            </Text>
          ) : null}
          {item.unread ? (
            <View style={styles.unread}>
              <View accessible={false} style={[styles.dot, { backgroundColor: attention ? colors.accent : colors.foregroundMuted }]} />
              <Text style={[styles.meta, { color: colors.foreground }]}>Unread</Text>
            </View>
          ) : null}
        </View>
      </View>
      {rootText && preview && rootText !== preview ? (
        <Text numberOfLines={expanded ? undefined : 2} style={[styles.preview, { color: colors.foreground }]}>{preview}</Text>
      ) : null}
      <View style={[styles.actions, { borderTopColor: colors.border }]}>
        {actions.filter(({ id }) => id === "open" || (id === "read" && item.unread)).map(renderAction)}
        <Pressable accessibilityRole="button" accessibilityState={{ expanded }}
          accessibilityLabel={`${expanded ? "Hide" : "Show"} ${replies.length ? "recent replies" : "thread details"}: ${rowLabel}`}
          onPress={() => setExpanded((open) => !open)}
          style={({ pressed }) => [styles.action, { opacity: pressed ? 0.55 : 1 }]}>
          <Text accessible={false} style={[styles.actionText, { color: colors.foregroundMuted }]}>
            {replies.length ? "Recent replies" : "More"}
          </Text>
          <View accessible={false}>
            <Icon name={expanded ? "ChevronUp" : "ChevronDown"} size={15} color={colors.foregroundMuted} />
          </View>
        </Pressable>
      </View>
      {expanded ? (
        <View style={styles.details}>
          {replies.map((reply) => (
            <View key={reply.id} style={[styles.reply, { borderLeftColor: colors.border }]}>
              <Text style={[styles.replyAuthor, { color: colors.foregroundMuted }]}>{reply.sender ?? "Channel member"}</Text>
              <Text style={[styles.preview, { color: colors.foreground }]}>{reply.text}</Text>
            </View>
          ))}
          {readOnly ? (
            <Text testID="buzz-inbox-read-only" style={[styles.meta, { color: colors.foregroundMuted }]}>Read-only in this channel</Text>
          ) : null}
          <View style={styles.detailActions}>{actions.filter(({ id }) => (id === "reply" && !readOnly) || id === "assist").map(renderAction)}</View>
        </View>
      ) : null}
    </View>
  );
}

const styles = StyleSheet.create({
  card: { borderWidth: 1, borderLeftWidth: 3, borderRadius: 10, paddingHorizontal: 12, paddingTop: 10, paddingBottom: 6, gap: 7 },
  top: { flexDirection: "row", alignItems: "flex-start", gap: 8 },
  identity: { flex: 1, minWidth: 0, gap: 2 },
  title: { fontSize: 15, lineHeight: 20, fontWeight: "600" },
  meta: { fontSize: 12, lineHeight: 16 },
  status: { alignItems: "flex-end", gap: 3 },
  unread: { flexDirection: "row", alignItems: "center", gap: 5 },
  dot: { width: 6, height: 6, borderRadius: 3 },
  preview: { fontSize: 14, lineHeight: 20 },
  actions: { flexDirection: "row", flexWrap: "wrap", gap: 8, paddingTop: 6, borderTopWidth: 1 },
  action: { minHeight: 44, flexDirection: "row", alignItems: "center", gap: 6, paddingHorizontal: 10, borderRadius: 8 },
  actionText: { fontSize: 13, lineHeight: 18, fontWeight: "500" },
  primaryText: { fontWeight: "600" },
  details: { gap: 8, paddingTop: 4 },
  reply: { paddingLeft: 10, borderLeftWidth: 2, gap: 2 },
  replyAuthor: { fontSize: 12, lineHeight: 16, fontWeight: "600" },
  detailActions: { flexDirection: "row", flexWrap: "wrap", gap: 8 },
});
