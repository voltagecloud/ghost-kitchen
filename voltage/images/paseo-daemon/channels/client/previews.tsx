import type { PluginClientContext, PluginTimelineItemProps } from "@getpaseo/plugin/client";
import { useEffect, useState } from "react";
import { Image, Pressable, Text, View } from "react-native";
import { z } from "zod";
import { preview } from "../shared/contracts";
import { PREVIEW, previewItems } from "../shared/previews.mjs";

const schema = z.object({
  text: z.string(), run_id: z.string(), item_id: z.string(), attempt: z.number(), revision: z.number(),
});
type Props = PluginTimelineItemProps<z.infer<typeof schema>>;

export function contributePreviews(client: PluginClientContext) {
  if (typeof client.addTimelineTransformer !== "function" || typeof client.addTimelineRenderer !== "function") {
    return () => {};
  }
  const load = (agentId: string, { text, ...key }: Props["item"]["data"]) => client.rpc(preview, { agentId, ...key });

  function Card({ agentId, item, theme: { colors } }: Props) {
    const { run_id, attempt, item_id, revision, text } = item.data;
    const [generation, refresh] = useState(0);
    const [result, set] = useState<Awaited<ReturnType<typeof load>> | null>();
    useEffect(() => {
      let live = true;
      let timer: ReturnType<typeof setTimeout>;
      set(undefined);
      load(agentId, item.data).then(value => {
        if (!live) return;
        const ttl = value.expires - Date.now();
        if (ttl <= 0) return set(null);
        set(value);
        timer = setTimeout(() => set(null), Math.min(ttl, 60000));
      }, () => { if (live) set(null); });
      return () => { live = false; clearTimeout(timer); };
    }, [agentId, run_id, attempt, item_id, revision, generation]);

    // Only replace an exact caption/question block with the verified fields.
    // Preserve any surrounding context, including warnings from the lead.
    const block = result ? result.caption + "\n" + result.question : "";
    const context = !result ? text : text === block ? "" :
      text.endsWith("\n" + block) ? text.slice(0, -block.length - 1) : text;
    return <View style={{ gap: 8, maxWidth: 360, padding: 12, borderRadius: 10, backgroundColor: colors.surface2 }}>
      {context ? <Text selectable style={{ color: colors.foreground }}>{context}</Text> : null}
      <Text selectable style={{ color: colors.foregroundMuted }}>Run {run_id} · Attempt {attempt} · {item_id} v{revision}</Text>
      {result ? <>
        <Text style={{ color: colors.foregroundMuted }}>By {result.author}</Text>
        <Text style={{ color: colors.foreground }}>{result.caption}</Text>
        {result.kind === "report" ? <Text selectable style={{ color: colors.foreground }}>{result.content[0]}</Text>
          : result.content.map((uri, i) => {
            const label = i ? "After" : "Before";
            return <View key={label}>
              <Text style={{ color: colors.foregroundMuted }}>{label}</Text>
              <Image accessible accessibilityLabel={label + " · " + result.caption} source={{ uri }} resizeMode="contain"
                style={{ width: "100%", height: 200 }} onError={() => set(null)} />
            </View>;
          })}
        <Text selectable style={{ color: colors.foreground }}>{result.question}</Text>
        <Text style={{ color: colors.foregroundMuted }}>{result.answered ? "Feedback recorded" : "Reply in chat with the item and version."}</Text>
      </> : result === null ? <Pressable accessibilityRole="button" style={{ minHeight: 44, justifyContent: "center" }}
          onPress={() => refresh(n => n + 1)}>
          <Text style={{ color: colors.accent }}>Preview unavailable · Try again</Text>
        </Pressable> : <Text style={{ color: colors.foregroundMuted }}>Loading preview…</Text>}
    </View>;
  }
  const renderer = client.addTimelineRenderer({ kind: PREVIEW, version: 1, schema,
    Component: (props: Props) => <Card key={JSON.stringify([props.agentId, props.item.data])} {...props} /> });
  const transformer = client.addTimelineTransformer({
    id: PREVIEW, query: { itemType: "assistant_message" },
    transform: ({ item, phase }) => previewItems(item, phase),
  });
  return () => { transformer(); renderer(); };
}
