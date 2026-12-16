import type { PluginClientContext } from "@getpaseo/plugin/client";
import { contributeActivity } from "./client/activity";
import { contributeWorkspaceRequests } from "./client/workspace-requests";
import { WorkAccounts } from "./client/work-accounts";
import { BuzzSetup } from "./client/setup";

export default function contribute(client: PluginClientContext) {
  const stopActivity = contributeActivity(client);
  const stopWorkspaceRequests = contributeWorkspaceRequests(client);
  const stopSettings = client.addSettingsScreen({
    id: "setup",
    title: "Ghost Kitchen Setup",
    icon: "Settings",
    Component: BuzzSetup,
  });
  const stopAccounts = client.addSettingsScreen({
    id: "work-accounts",
    title: "Work accounts",
    icon: "Settings",
    Component: WorkAccounts,
  });
  return () => { stopActivity(); stopWorkspaceRequests(); stopSettings(); stopAccounts(); };
}
