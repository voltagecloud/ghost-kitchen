import type { PluginClientContext, PluginTimelineItemProps } from "@getpaseo/plugin/client";
import { useAgent } from "@getpaseo/plugin/client";
import { Markdown } from "@getpaseo/plugin/client/ui";
import { useState } from "react";
import { Platform, Pressable, Text, View } from "react-native";
import { z } from "zod";
import { canDownload, downloadItems, FILE_KIND, fileParts, MAX_MESSAGE, saveFile } from "../shared/downloads.mjs";

const schema = z.object({ text: z.string().max(MAX_MESSAGE) });
type Props = PluginTimelineItemProps<z.infer<typeof schema>>;
type File = { name: string; ext: string; text?: string; rows?: (string | number)[][] };

function Attachment({ file, theme }: { file: File; theme: Props["theme"] }) {
  const [error, setError] = useState("");
  const { colors } = theme;
  const enabled = Platform.OS === "web" && canDownload();
  function download() {
    setError("");
    try { saveFile(file); }
    catch { setError("Unable to start this download. Try a smaller file or open the chat on web."); }
  }
  return (
    <View style={{ padding: 12, gap: 8, backgroundColor: colors.surface2, borderRadius: 10 }}>
      <View style={{ flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: 12 }}>
        <Text style={{ flexShrink: 1, color: colors.foreground, fontWeight: "600" }}>{file.name}</Text>
        {enabled ? (
          <Pressable accessibilityRole="button" accessibilityLabel={`Download ${file.name}`} onPress={download}
            style={{ marginLeft: "auto", minHeight: 44, justifyContent: "center", paddingHorizontal: 14,
              borderRadius: 8, borderWidth: 1, borderColor: colors.accent }}>
            <Text style={{ color: colors.accent, fontWeight: "600" }}>Download</Text>
          </Pressable>
        ) : <Text style={{ color: colors.foregroundMuted }}>Open this chat in Paseo web or desktop to download.</Text>}
      </View>
      {error ? <Text accessibilityRole="alert" style={{ color: colors.statusWarning }}>{error}</Text> : null}
    </View>
  );
}

function Files({ agentId, item, theme }: Props) {
  const provider = useAgent(agentId, agent => agent.provider);
  const { text } = item.data;
  const personal = provider === "claude" || provider === "codex" || /^wa-[a-z2-7]{26}$/.test(provider ?? "");
  const parts = personal ? fileParts(text) : null;
  if (!parts) return <Markdown>{text}</Markdown>;
  // Keep reference links and their definitions in the same Markdown document.
  const markdown = parts.map(part => part.markdown?.replace(/\r\n?/g, "\n") ?? "\n").join("");
  return <View style={{ gap: 8 }}>
    {markdown.trim() ? <Markdown>{markdown}</Markdown> : null}
    {parts.map((part, i) => {
      if ("markdown" in part) return null;
      if (!part.file) return <Text key={i} style={{ color: theme.colors.statusWarning }}>
        Invalid or oversized attachment. Ask the assistant to regenerate it as a smaller supported file.
      </Text>;
      return <Attachment key={agentId + ":" + i + ":" + part.file.name} file={part.file} theme={theme}/>;
    })}
  </View>;
}

export function contributeDownloads(client: PluginClientContext) {
  if (typeof client.addTimelineTransformer !== "function" || typeof client.addTimelineRenderer !== "function") {
    return () => {};
  }
  const renderer = client.addTimelineRenderer({ kind: FILE_KIND, version: 1, schema, Component: Files });
  const transformer = client.addTimelineTransformer({
    id: FILE_KIND, query: { itemType: "assistant_message" },
    transform: ({ item, phase }) => downloadItems(item, phase),
  });
  return () => { transformer(); renderer(); };
}
