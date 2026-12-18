import { useEffect, useState } from "react";
import { Pressable, Text, View } from "react-native";
import { ScrollView } from "@getpaseo/plugin/client/ui";
import { useAgent, useSubscription, useTabState, type PluginAgentPanelProps, type PluginClientContext } from "@getpaseo/plugin/client";
import { z } from "zod";
import { threadActivity, type Activity } from "../shared/activity";

const settings = z.object({ compact: z.boolean() });
const LABELS: Record<string, string> = {
  "needs-you": "Needs you", working: "Working", waiting: "Waiting", blocked: "Blocked", stopped: "Stopped", paused: "Paused", unknown: "Unknown",
};
const ago = (seconds: number) => {
  const delta = Math.max(0, Math.floor(Date.now() / 1000) - seconds);
  return delta < 60 ? "just now" : delta < 3600 ? `${Math.floor(delta / 60)}m ago` : `${Math.floor(delta / 3600)}h ago`;
};
const threadOf = (data: Activity) => `buzz://message?channel=${data.workItem.channel}&id=${data.workItem.id}`;
export function contributeActivity(client: PluginClientContext) {
  function ActivityPanel({ params, theme, workspaceId, tab }: PluginAgentPanelProps) {
    const threadLink = useAgent(params.agentId, agent => typeof agent.metadata?.["buzz-channels.thread"] === "string" ? agent.metadata["buzz-channels.thread"] : "") ?? "";
    const [snapshot, setSnapshot] = useState<{ data: Activity; at: number } | null>(null);
    const [clock, setClock] = useState(Date.now());
    const [state, setState] = useTabState(tab, settings, { compact: false });
    const subscription = useSubscription(threadActivity, { agentId: params.agentId, threadLink }, data => {
      // Paseo may deliver an existing subscription through the newest callback
      // before passive cleanup. The payload must prove its own scope.
      if (threadOf(data) !== threadLink) return;
      setSnapshot({ data, at: Date.now() });
    });
    useEffect(() => { const timer = setInterval(() => setClock(Date.now()), 1000); return () => clearInterval(timer); }, []);
    const current = snapshot && threadOf(snapshot.data) === threadLink ? snapshot : null;
    const unverified = subscription.status !== "live" || !current || clock - current.at > 5000;
    const rows = current?.data.workItem.stations.flatMap(station => station.agents) ?? [];
    return <ScrollView style={{ flex: 1, padding: 12 }}>
      <View style={{ flexDirection: "row", flexWrap: "wrap", alignItems: "center", justifyContent: "space-between", gap: 8, marginBottom: 4 }}>
        <Text accessibilityRole="header" style={{ color: theme.colors.foreground, fontSize: 15, fontWeight: "600" }}>Agents in this thread</Text>
        <Pressable
          accessibilityRole="button"
          accessibilityState={{ expanded: !state.compact }}
          accessibilityLabel={state.compact ? "Show activity headlines" : "Hide activity headlines"}
          onPress={() => setState({ compact: !state.compact })}
          style={({ pressed }) => ({
            minHeight: 44,
            minWidth: 44,
            justifyContent: "center",
            paddingHorizontal: 10,
            borderRadius: 8,
            borderWidth: 1,
            borderColor: theme.colors.border,
            opacity: pressed ? 0.72 : 1,
          })}
        >
          <Text accessible={false} style={{ color: theme.colors.foregroundMuted, fontSize: 12, fontWeight: "600" }}>
            {state.compact ? "Show headlines" : "Hide headlines"}
          </Text>
        </Pressable>
      </View>
      {unverified ? <Text accessibilityRole="alert" style={{ color: theme.colors.foregroundMuted }}>Activity unknown — subscription lost or freshness unverified.{subscription.status === "error" ? ` ${subscription.error.message}` : ""}</Text> : null}
      {current?.data.notice ? <Text accessibilityLiveRegion="polite" style={{ color: theme.colors.foregroundMuted }}>{current.data.notice}</Text> : null}
      {!rows.length ? <Text style={{ color: theme.colors.foregroundMuted }}>{unverified ? "Waiting for the thread’s agent roster…" : "No agent participants discovered in this thread."}</Text> : null}
      {rows.map(row => {
        const status = unverified ? "unknown" : row.state;
        const reason = unverified ? "Activity unknown — subscription lost or freshness unverified." : row.reason;
        const color = status === "needs-you" ? theme.colors.statusWarning : status === "working" ? theme.colors.statusSuccess : theme.colors.foregroundMuted;
        const label = LABELS[status] ?? "Unknown";
        // Where the state comes from: the daemon's own telemetry, or a public owner's summary and its age.
        const source = unverified ? "" : row.source === "live" ? " · live" : row.source === "summary" && row.at ? ` · summary · ${ago(row.at)}` : "";
        return <Pressable key={row.pubkey} accessibilityRole="button" accessibilityLabel={`${row.name}: ${label}${source}. ${reason}. Open thread`}
          onPress={() => client.workspaceLayout(workspaceId).open({ panelId: "paseo/agent", params: { agentId: params.agentId } })}
          style={({ pressed }) => ({ minHeight: 44, justifyContent: "center", paddingVertical: 12, borderBottomWidth: 1, borderColor: theme.colors.border, opacity: pressed ? 0.72 : 1 })}>
          <View style={{ flexDirection: "row", gap: 8 }}><Text style={{ color }}>{status === "unknown" ? "◇" : status === "stopped" ? "○" : "●"}</Text><Text style={{ color: theme.colors.foreground }}>{row.name} · {label}{source}</Text></View>
          {reason ? <Text style={{ color: status === "needs-you" ? color : theme.colors.foregroundMuted }}>{reason}</Text> : null}
          {!state.compact && row.headline && status !== "unknown" ? <Text style={{ color: theme.colors.foregroundMuted }}>{row.headline}</Text> : null}
        </Pressable>;
      })}
    </ScrollView>;
  }
  const cleanups = [
    client.addAgentPanel({ id: "thread-activity", title: "Thread agents", icon: "Users", Component: ActivityPanel }),
    client.addCommandCenterItem({ id: "thread-agents", title: "Show thread agents", icon: "Columns2", context: "agent", onSelect({ workspaceLayout, agent }) {
      const chat = workspaceLayout.open({ panelId: "paseo/agent", params: { agentId: agent.id } });
      workspaceLayout.open({ panelId: "thread-activity", params: { agentId: agent.id } }, { placement: chat.paneId ? { type: "split", paneId: chat.paneId, side: "right", size: 0.35 } : undefined });
    } }),
  ];
  return () => { for (const cleanup of cleanups) cleanup(); };
}
