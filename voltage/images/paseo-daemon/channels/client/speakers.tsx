import type { PluginClientContext, PluginTimelineItemProps } from "@getpaseo/plugin/client";
import { useAgent } from "@getpaseo/plugin/client";
import { Markdown } from "@getpaseo/plugin/client/ui";
import { useEffect, useState } from "react";
import { StyleSheet, Text, View } from "react-native";
import { z } from "zod";
import { threadSpeaker } from "../shared/contracts";
import { personColor } from "../shared/colors.mjs";
import { createSpeakerCache, roleLabel, speakerItems, SPEAKER_KIND, SPEAKER_VERSION, unwrapped } from "../shared/speakers.mjs";
import { safeMarkdown } from "../shared/thread-view.mjs";
import { THREAD_KEY } from "../shared/handoffs.mjs";
import { CHANNEL_KEY, PROVIDER } from "../shared/threads.mjs";

const row = z.object({
  event: z.string().regex(/^[0-9a-f]{64}$/),
  text: z.string(),
});

type Row = z.infer<typeof row>;
type Speaker = z.infer<typeof threadSpeaker.output>;
type Lookup = { key: string; speaker: Speaker | null; error: string | null };

function speakerRow(client: PluginClientContext) {
  // Rows mount and unmount as the timeline scrolls; one lookup serves each event of a session.
  const lookups = createSpeakerCache({
    request: (agentId: string, event: string): Promise<Speaker> => client.rpc(threadSpeaker, { agentId, event }),
  });
  return function SpeakerRow({ item, agentId, theme }: PluginTimelineItemProps<Row>) {
    const { event, text } = item.data;
    const provider = useAgent(agentId, (agent) => agent.provider);
    // The session's recorded channel and thread: a row that looked up before
    // the thread link was recorded asks again when it is.
    const binding = useAgent(agentId, (agent) => `${agent.metadata?.[CHANNEL_KEY] ?? ""}|${agent.metadata?.[THREAD_KEY] ?? ""}`) ?? "";
    const threads = provider === PROVIDER;
    const key = `${agentId}/${event}/${binding}`;
    const [state, setState] = useState<Lookup>({ key: "", speaker: null, error: null });
    useEffect(() => {
      if (!threads) return;
      let live = true;
      lookups.lookup(agentId, event, binding).then(
        (speaker: Speaker) => { if (live) setState({ key, speaker, error: null }); },
        (error: unknown) => { if (live) setState({ key, speaker: null, error: error instanceof Error ? error.message : String(error) }); },
      );
      return () => { live = false; };
    }, [agentId, event, binding, key, threads]);
    const { colors } = theme;
    // A result counts only for this session's row of this event, while the
    // session is still a Ghost Kitchen thread; a reused row never shows
    // another post's speaker or body.
    const current = threads && state.key === key ? state : null;
    const speaker = current?.speaker ?? null;
    const error = current?.error ?? null;
    // Another provider's message, or a lookup still running: the post as the
    // bridge wrote it, with its own textual label.
    if (!speaker) {
      return (
        <View testID="buzz-speaker-fallback" style={styles.row}>
          {error ? (
            <Text accessibilityRole="alert" style={[styles.caption, { color: colors.statusWarning }]}>
              <Text style={styles.name}>Speaker not verified</Text>
              <Text style={{ color: colors.foregroundMuted }}> · {error}</Text>
            </Text>
          ) : null}
          <Markdown>{safeMarkdown(unwrapped(text))}</Markdown>
        </View>
      );
    }
    const name = speaker.name ?? `${speaker.author.slice(0, 8)}…`;
    const role = roleLabel(speaker.role);
    return (
      <View testID="buzz-speaker" style={styles.row}>
        {/* The role is a badge, not text after the name: a profile name that
            ends in "· Agent" cannot pass for a verified role. */}
        <View accessible accessibilityRole="header" accessibilityLabel={`${name}, ${role}`} style={styles.header}>
          <Text numberOfLines={1} style={[styles.name, { color: personColor(speaker.author, colors, colors.foreground) }]}>{name}</Text>
          <View style={[styles.badge, { backgroundColor: colors.surface2 }]}>
            <Text style={[styles.role, { color: colors.foreground }]}>{role}</Text>
          </View>
        </View>
        {/* The signed content as written: leading indentation can be a code block. */}
        <Markdown>{safeMarkdown(speaker.content)}</Markdown>
      </View>
    );
  };
}

const styles = StyleSheet.create({
  row: { gap: 4, paddingVertical: 4 },
  header: { flexDirection: "row", alignItems: "center", gap: 6 },
  name: { fontSize: 13, lineHeight: 18, fontWeight: "600", flexShrink: 1 },
  badge: { borderRadius: 4, paddingHorizontal: 6, paddingVertical: 1 },
  role: { fontSize: 11, lineHeight: 16, fontWeight: "500" },
  caption: { fontSize: 12, lineHeight: 16 },
});

/**
 * Show each Ghost Kitchen post in a shared-thread session under its verified speaker.
 * Hosts without timeline transformers keep the textual `[Name]` labels.
 */
export function contributeSpeakers(client: PluginClientContext) {
  if (typeof client.addTimelineTransformer !== "function" || typeof client.addTimelineRenderer !== "function") {
    return () => {};
  }
  const stopRenderer = client.addTimelineRenderer({
    kind: SPEAKER_KIND, version: SPEAKER_VERSION, schema: row, Component: speakerRow(client),
  });
  const stopTransformer = client.addTimelineTransformer({
    id: "buzz-speaker", query: { itemType: "assistant_message" }, transform: ({ item }) => speakerItems(item),
  });
  return () => {
    stopTransformer();
    stopRenderer();
  };
}
