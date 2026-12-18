import { useRpc, useWorkspaces, type PluginScreenProps } from "@getpaseo/plugin/client";
import { SettingsCard, SettingsAction, SettingsRow } from "@getpaseo/plugin/client/ui";
import { useEffect, useRef, useState } from "react";
import { ScrollView } from "react-native";
import { discoverWorkspaces, workspaceViewerRole } from "../shared/contracts";
import { WorkspaceRequestForm } from "./workspace-request";

type Entry = { channel: string; name: string; directory: string; guest: boolean };

function Destination({ entry, host, navigation, open }: Pick<PluginScreenProps, "host" | "navigation"> & {
  entry: Entry; open(entry: Entry, go: () => void): void;
}) {
  const [ref] = useWorkspaces({ where: w => w.hostId === host.id && !w.background && !w.archivingAt &&
    w.directory.replace(/\/+$/, "") === entry.directory });
  return <SettingsAction label={entry.name} actionLabel="Open" disabled={!ref || !navigation}
    hint={!navigation ? "Update Paseo to open here." : !ref ? "Waiting for hosted sync. Check again shortly." :
      entry.guest ? "Guest · read only" : entry.directory.endsWith("/@" + entry.channel) ?
      "Open now. For pending team approval, use Workspace requests → Invited workspaces on your personal host." : "Open without changing membership."}
    onPress={() => ref && navigation && open(entry, () => navigation.openWorkspace({ workspaceId: ref.id, serverId: host.id }))} />;
}

/** Discovery and returning opens never submit a membership change. */
export function WorkspaceScreen({ host, navigation }: PluginScreenProps) {
  const list = useRpc(discoverWorkspaces);
  const role = useRpc(workspaceViewerRole);
  const generation = useRef(0);
  const [entries, setEntries] = useState<Entry[]>([]);
  const [status, setStatus] = useState<"busy" | "ready" | "failed" | "skipped">("busy");
  async function refresh(entry?: Entry, go?: () => void) {
    const current = ++generation.current;
    setStatus("busy");
    try {
      const rows = await list({});
      if (current !== generation.current) return;
      if (entry && (!rows.some(row => row.channel === entry.channel && row.directory === entry.directory) ||
          !(await role({ channel: entry.channel })).role)) throw new Error();
      if (current !== generation.current) return;
      setEntries(rows);
      setStatus("ready");
      go?.();
    } catch {
      if (current !== generation.current) return;
      setEntries([]);
      setStatus("failed");
    }
  }
  useEffect(() => {
    setEntries([]);
    void refresh();
    return () => { generation.current++; };
  }, [host.id]);
  return <ScrollView contentContainerStyle={{ padding: 12, gap: 12 }}>
    <SettingsCard>
      {status === "busy" && <SettingsRow label="Checking workspace access…" />}
      {status === "failed" && <SettingsRow label="Workspace access could not be confirmed." />}
      {status === "ready" && !entries.length && <SettingsRow label="No workspaces yet" hint="Ask a teammate to invite you from People or create a workspace." />}
      {status === "ready" && entries.map(entry => <Destination key={entry.directory} {...{ entry, host, navigation }} open={refresh} />)}
      <SettingsAction label="Refresh workspace access" disabled={status === "busy"}
        actionLabel={status === "failed" ? "Retry" : "Check again"} onPress={() => void refresh()} />
      {status === "ready" && !entries.length && <SettingsAction label="Continue without a workspace" actionLabel="Skip for now" onPress={() => setStatus("skipped")} />}
    </SettingsCard>
    <WorkspaceRequestForm key={host.id} title="Create workspace" />
  </ScrollView>;
}
