const DAY_MS = 24 * 60 * 60 * 1000;

/** Latest foreground activity, with creation time as a fallback for new workspaces. */
export function workspaceActivity(workspace, lastAgentActivity = 0) {
  return Math.max(lastAgentActivity, Date.parse(workspace.lastPromptAt ?? "") || 0,
    Date.parse(workspace.createdAt ?? "") || 0);
}

/** Paseo's indicator includes child session activity that the raw workspace status can miss. */
export function workspaceIndicator(workspace) {
  return workspace.indicator ?? workspace.status;
}

/** Keep unresolved input, failures, running work, pins, and the open workspace visible. */
export function recentWorkspaceSection(workspace, activityAt, now, openKey) {
  const indicator = workspaceIndicator(workspace);
  if (indicator === "needs_input" || indicator === "failed") return "attention";
  if (workspace.pinnedAt || indicator === "running" || workspace.ref.key === openKey
    || activityAt >= now - 7 * DAY_MS) return "recent";
  return "older";
}
