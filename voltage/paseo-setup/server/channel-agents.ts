import type { PluginServerContext } from "@getpaseo/plugin/server";
import { z } from "zod";
import {
  channelAgentsApply,
  channelAgentsPeople,
  channelAgentsPeopleReport,
  channelAgentsRead,
  channelAgentsSetReport,
  channelAgentsSnapshot,
  maxChannelAgentChanges,
  type ChannelAgentResult,
} from "../shared/channel-agents";

type Job = Readonly<{ phase: "running" | "done" | "error"; message: string }>;
type Result = { code: number | null; stdout: string; stderr: string };

/** What the setup server shares with this section. */
export type ChannelAgentsHost = {
  /** Apply saved host settings between operations. A read first waits, bounded, for another short request. */
  sync(read?: boolean): Promise<void>;
  revision(): string;
  /** A configured target whose owner admission is confirmed. */
  ready(): boolean;
  running(): boolean;
  setBusy(busy: boolean): void;
  setJob(job: Job): void;
  run(args: string[], input?: string, timeout?: number): Promise<Result>;
};

/** Whole-command failures. Each message is fixed; stderr never reaches the client. */
export function channelAgentsFailure(stderr: string): string {
  if (stderr.includes("relay_membership_required"))
    return "Ask the Ghost Kitchen operator to admit your owner public key, then check access again.";
  if (stderr.includes("owner's direct signing key"))
    return "Agents in channels needs this host's owner identity, not a delegated key.";
  if (stderr.includes("unrecognized subcommand"))
    return "This Ghost Kitchen Setup bundle's CLI does not support Agents in channels. Install the matching bundle.";
  if (stderr.includes("exceeded the exhaustive"))
    return "You have too many channels, agents or grants to read completely, so nothing is shown as confirmed.";
  return "Could not read your channels and agents from the relay. Their state is unknown; retry.";
}

const unexpected = "The Ghost Kitchen CLI returned an unexpected result. Check that it supports this plugin.";

export function registerChannelAgents(server: PluginServerContext, host: ChannelAgentsHost) {
  // Outcomes of the last apply, kept only for the target that produced them.
  let results: { revision: string; items: ChannelAgentResult[] } | null = null;

  const claim = async (revision: string, read = false) => {
    await host.sync(read);
    if (revision !== host.revision()) throw new Error("Ghost Kitchen connection changed. Refresh before changing agents in channels.");
    if (!host.ready()) throw new Error("Check your owner identity and Ghost Kitchen access before changing agents in channels.");
    if (host.running()) throw new Error("A Ghost Kitchen request is already running.");
    host.setBusy(true);
  };

  server.handle(channelAgentsRead, async ({ targetRevision }) => {
    await claim(targetRevision, true);
    try {
      const { code, stdout, stderr } = await host.run(["paseo", "channel-agents", "show"]);
      if (code !== 0) throw new Error(channelAgentsFailure(stderr));
      let snapshot;
      try { snapshot = channelAgentsSnapshot.parse(JSON.parse(stdout)); }
      catch { throw new Error(unexpected); }
      return { snapshot, results: results?.revision === targetRevision ? results.items : null };
    } finally {
      host.setBusy(false);
    }
  });

  server.handle(channelAgentsApply, async ({ targetRevision, changes }) => {
    await claim(targetRevision);
    results = null;
    const count = changes.length === 1 ? "1 channel change" : `${changes.length} channel changes`;
    host.setJob({ phase: "running", message: `Applying ${count}…` });
    host.setBusy(false);
    void (async () => {
      try {
        const { stdout, stderr } = await host.run(
          ["paseo", "channel-agents", "set"],
          JSON.stringify({ changes }),
          5 * 60_000,
        );
        // A partial failure exits nonzero with its report on stdout.
        if (!stdout) throw new Error(channelAgentsFailure(stderr));
        let report;
        try { report = channelAgentsSetReport.parse(JSON.parse(stdout)); }
        catch { throw new Error(unexpected); }
        if (report.results.length !== changes.length) throw new Error(unexpected);
        results = { revision: targetRevision, items: report.results };
        const failed = report.results.filter(({ ok }) => !ok).length;
        host.setJob(
          failed
            ? { phase: "error", message: `${failed} of ${count} did not complete. Agents in channels shows what the relay confirmed.` }
            : { phase: "done", message: `Applied ${count}. Agents in channels shows the state re-read from the relay.` },
        );
      } catch (error) {
        host.setJob({
          phase: "error",
          message:
            error instanceof Error && !(error instanceof SyntaxError || error instanceof z.ZodError)
              ? `${error.message} Refresh Agents in channels to see what holds.`
              : unexpected,
        });
      }
    })();
    return { accepted: true as const };
  });

  // One allowlist edit at a time. The CLI reads the relay's features itself and
  // writes nothing without grant-v2, so a stale view cannot write by accident.
  server.handle(channelAgentsPeople, async ({ targetRevision, channel_id, agent, action, people }) => {
    await claim(targetRevision);
    try {
      const { stdout, stderr } = await host.run(
        ["paseo", "channel-agents", "people"],
        JSON.stringify({ channel_id, agent, action, people }),
        60_000,
      );
      // A refusal exits nonzero with its report on stdout.
      if (!stdout) throw new Error(channelAgentsFailure(stderr));
      try { return channelAgentsPeopleReport.parse(JSON.parse(stdout)); }
      catch { throw new Error(unexpected); }
    } finally {
      host.setBusy(false);
    }
  });
}
