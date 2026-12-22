// The one next step shown at the top of an enrolled personal host. It reads
// only confirmed state: enrollment alone never counts as ready for a chat,
// and an unavailable read is reported as unknown, not as missing.
export type FirstChatInput = {
  approved: boolean;
  enrolled: boolean;
  gatewayState: "ready" | "pending" | "unavailable" | "unknown" | string;
  gatewayAdmitted: boolean;
  catalogError: boolean;
  channelCount: number;
  agentCount: number;
  // A workspace exists on a channel this owner can still see.
  hasWorkspaceOnVisibleChannel: boolean;
  // The prepared workspace was confirmed against the current channels and workspaces.
  workspaceReady: boolean;
};

export type FirstChatStep = {
  label: string;
  hint?: string;
  // Which existing tool section the button opens; absent when the step has no button.
  action?: { label: string; open: "workspaces" | "people" | "access" };
};

const chatPath = "Path to your first chat: a channel, an agent in it, a prepared workspace, then open the workspace in Paseo and choose the agent.";

export function firstChatStep(s: FirstChatInput): FirstChatStep | null {
  if (!s.approved || !s.enrolled) return null;
  if (s.catalogError || s.gatewayState === "unavailable")
    return {
      label: "Ghost Kitchen status is unavailable right now. Your setup is unchanged.",
      hint: "Refresh access and channels to check again.",
      action: { label: "Refresh status", open: "access" },
    };
  if (s.gatewayState !== "ready" || !s.gatewayAdmitted) return null;
  if (s.workspaceReady)
    return { label: "Ready: open your workspace on the hosted daemon, then start a chat with an agent.", hint: "Workspaces and agents stay under Manage workspaces and Manage channels and agents." };
  if (s.channelCount === 0)
    return {
      label: "Next: get a channel. Deploy a starter team or ask to join one.",
      hint: chatPath,
      action: { label: "Open channels and agents", open: "people" },
    };
  return {
    label: s.hasWorkspaceOnVisibleChannel ? "Next: prepare a workspace to check access for this hosted daemon." : "Next: prepare a workspace on a channel.",
    hint: s.agentCount === 0
      ? `${chatPath} No agent is listed yet: use an existing channel provider if it can post there, or add or import an agent under Manage channels and agents.`
      : chatPath,
    action: { label: "Prepare a workspace", open: "workspaces" },
  };
}
