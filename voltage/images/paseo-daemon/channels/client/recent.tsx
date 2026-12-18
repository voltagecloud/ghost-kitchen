import type { PluginClientContext, PluginSidebarViewProps, WorkspaceRef } from "@getpaseo/plugin/client";
import { useAgents, useWorkspace, useWorkspaces } from "@getpaseo/plugin/client";
import { Icon } from "@getpaseo/plugin/client/ui";
import { useEffect, useMemo, useState } from "react";
import { Pressable, ScrollView, StyleSheet, Text, View } from "react-native";
import { recentWorkspaceSection, workspaceActivity, workspaceIndicator } from "../shared/recent.mjs";

type ViewProps = PluginSidebarViewProps;

function WorkspaceRow({ reference, lastAgentActivity, theme, active, layout, onOpen }: Pick<ViewProps, "theme" | "layout"> & {
  reference: WorkspaceRef;
  lastAgentActivity?: number;
  active: boolean;
  onOpen(): void;
}) {
  const workspace = useWorkspace(reference);
  if (!workspace) return null;
  const { colors } = theme;
  const activityAt = workspaceActivity(workspace, lastAgentActivity);
  const title = workspace.title || workspace.name;
  const project = workspace.projectDisplayName === title ? null : workspace.projectDisplayName;
  const indicator = workspaceIndicator(workspace);
  const status = indicator === "needs_input" ? "Needs input" : indicator === "failed" ? "Failed"
    : indicator === "running" ? "Running" : indicator === "attention" ? "Ready to review" : null;
  const hours = Math.max(0, Math.floor((Date.now() - activityAt) / 3_600_000));
  const age = activityAt ? (hours === 0 ? "<1h" : hours < 24 ? `${hours}h` : `${Math.floor(hours / 24)}d`) : null;
  const icon = indicator === "failed" ? "OctagonAlert" : indicator === "needs_input" ? "CircleAlert"
    : indicator === "running" ? "CirclePlay" : workspace.pinnedAt ? "Pin" : "MessageSquare";
  const iconColor = indicator === "failed" ? colors.statusDanger
    : indicator === "needs_input" ? colors.statusWarning : colors.foregroundMuted;
  return (
    <Pressable accessibilityRole="button" accessibilityState={{ selected: active }}
      accessibilityLabel={[title, project, status, age ? `Last active ${age} ago` : null].filter(Boolean).join(", ")}
      testID="buzz-recent-workspace" onPress={onOpen}
      style={({ pressed }) => [styles.row, { minHeight: layout.compact ? 44 : 36,
        backgroundColor: active || pressed ? colors.surface2 : "transparent" }]}>
      <View accessible={false}><Icon name={icon} size={14} color={iconColor} /></View>
      <View style={styles.text}>
        <Text accessible={false} numberOfLines={1} style={{ color: colors.foreground, fontSize: 14 }}>{title}</Text>
        {status || project ? (
          <Text accessible={false} numberOfLines={1} style={{ color: colors.foregroundMuted, fontSize: 11 }}>
            {[status, project].filter(Boolean).join(" · ")}
          </Text>
        ) : null}
      </View>
      {age ? <Text accessible={false} style={[styles.age, { color: colors.foregroundMuted }]}>{age}</Text> : null}
    </Pressable>
  );
}

function RecentSidebar({ active, theme, layout, navigation, dismiss }: ViewProps) {
  const [now, setNow] = useState(Date.now);
  const [olderOpen, setOlderOpen] = useState(false);
  useEffect(() => {
    const timer = setInterval(() => setNow(Date.now()), 60_000);
    return () => clearInterval(timer);
  }, []);

  const agents = useAgents({
    where: (agent) => !agent.background && agent.status !== "closed",
    groupBy: (agent) => JSON.stringify([agent.workspace.key, Date.parse(agent.lastActivityAt) || 0]),
  });
  const activity = useMemo(() => {
    const byWorkspace = new Map<string, number>();
    for (const group of agents) {
      const [key, at] = JSON.parse(group.key) as [string, number];
      byWorkspace.set(key, Math.max(at, byWorkspace.get(key) ?? 0));
    }
    return byWorkspace;
  }, [agents]);
  const groups = useWorkspaces({
    where: (workspace) => !workspace.background && !workspace.archivingAt,
    orderBy: (a, b) => workspaceActivity(b, activity.get(b.ref.key)) - workspaceActivity(a, activity.get(a.ref.key)),
    groupBy: (workspace) => recentWorkspaceSection(workspace, workspaceActivity(workspace, activity.get(workspace.ref.key)),
      now, active.workspace?.key),
  });
  const rows = (key: string) => groups.find((group) => group.key === key)?.items ?? [];
  const attention = rows("attention");
  const recent = rows("recent");
  const older = rows("older");
  const heading = { color: theme.colors.foregroundMuted };
  const renderRow = (reference: WorkspaceRef) => (
    <WorkspaceRow key={reference.key} reference={reference} theme={theme} layout={layout}
      lastAgentActivity={activity.get(reference.key)} active={reference.key === active.workspace?.key}
      onOpen={() => { navigation.openWorkspace(reference); dismiss(); }} />
  );

  return (
    <ScrollView testID="buzz-recent-sidebar" contentContainerStyle={styles.list}>
      {attention.length ? <>
        <Text accessibilityRole="header" style={[styles.heading, heading]}>Needs attention</Text>
        {attention.map(renderRow)}
      </> : null}
      {recent.length ? <>
        <Text accessibilityRole="header" style={[styles.heading, heading]}>Recently active</Text>
        {recent.map(renderRow)}
      </> : null}
      {older.length ? <>
        <Pressable accessibilityRole="button" accessibilityState={{ expanded: olderOpen }}
          accessibilityLabel={`${olderOpen ? "Hide" : "Show"} ${older.length} older ${older.length === 1 ? "workspace" : "workspaces"}`}
          onPress={() => setOlderOpen((open) => !open)}
          style={({ pressed }) => [styles.older, { borderRadius: 7, backgroundColor: pressed ? theme.colors.surface2 : "transparent" }]}>
          <View accessible={false}><Icon name={olderOpen ? "ChevronDown" : "ChevronRight"} size={15} color={theme.colors.foregroundMuted} /></View>
          <Text accessible={false} style={[styles.heading, heading]}>Older ({older.length})</Text>
        </Pressable>
        {olderOpen ? older.map(renderRow) : null}
      </> : null}
      {groups.length === 0 ? <Text style={[styles.heading, heading]}>No workspaces</Text> : null}
    </ScrollView>
  );
}

/** Offer an opt-in view on Paseo clients that support replacing the sidebar content. */
export function contributeRecentSidebar(client: PluginClientContext) {
  if (typeof client.addSidebarView !== "function") return () => {};
  return client.addSidebarView({ id: "recent-workspaces", title: "Recently active", Component: RecentSidebar });
}

const styles = StyleSheet.create({
  list: { padding: 8, gap: 2 },
  heading: { paddingHorizontal: 8, paddingVertical: 7, fontSize: 12, fontWeight: "600" },
  row: { flexDirection: "row", alignItems: "center", gap: 8, paddingHorizontal: 8, borderRadius: 7 },
  text: { flex: 1, minWidth: 0 },
  age: { fontSize: 11, fontVariant: ["tabular-nums"] },
  older: { flexDirection: "row", alignItems: "center", minHeight: 44, paddingHorizontal: 8 },
});
