import type { PluginServerContext } from "@getpaseo/plugin/server";
import { z } from "zod";
import {
  channelMembersApply,
  channelMembersRead,
  channelMembersSetReport,
  channelMembersSnapshot,
  type ChannelMemberResult,
  type ChannelMembersUnavailable,
} from "../shared/channel-members";
import { delegationSummary } from "../shared/hosted-accounts";
import type { ChannelAgentsHost } from "./channel-agents";

/** The relay's refusal text for a grant problem. Expired and missing grants share it, so it never says which. */
const grantRefused = (stderr: string) =>
  stderr.includes("does not include Manage channel members") || stderr.includes("no active delegation");

/** Whole-command failures. Each message is fixed; stderr never reaches the client. */
export function channelMembersFailure(stderr: string): string {
  if (grantRefused(stderr))
    return "The relay refused this hosted daemon's grant for your owner. On your enrolled personal host, open Ghost Kitchen Setup. If the grant expired, choose Hosted daemon → Edit enrollment and credentials → Run setup. If it is active, choose Credentials & API keys → Edit enrollment and credentials → Hosted channel permissions to check them.";
  if (stderr.includes("relay_membership_required"))
    return "Ask the Ghost Kitchen operator to admit your owner public key, then check access again.";
  if (stderr.includes("owner's direct signing key"))
    return "People in channels needs this host's owner identity, not a delegated key.";
  if (stderr.includes("unrecognized subcommand"))
    return "This Ghost Kitchen Setup bundle's CLI does not support People in channels. Install the matching bundle.";
  if (stderr.includes("exceeded the exhaustive"))
    return "Your channels have too many members to read completely, so nothing is shown as confirmed.";
  return "Could not read your channels and their members from the relay. Who is in them is unknown; retry.";
}

/**
 * Whether a refused read is a grant problem the owner can fix. The CLI's
 * stderr is the same for an expired and a missing grant, so it only says a
 * grant was refused; the delegation summary decides which. Anything
 * inconclusive returns null, which stays the generic retry.
 */
export async function channelMembersUnavailable(
  stderr: string,
  summary: () => Promise<{ code: number; stdout: string }>,
): Promise<ChannelMembersUnavailable | null> {
  if (!grantRefused(stderr)) return null;
  let delegation;
  try {
    const { code, stdout } = await summary();
    if (code !== 0) return null;
    delegation = delegationSummary.safeParse(JSON.parse(stdout));
  } catch { return null; }
  if (!delegation.success) return null;
  if (!delegation.data.active) return "delegation_inactive";
  return delegation.data.permissions.includes("channel-members") ? null : "permission_missing";
}

const unexpected = "The Ghost Kitchen CLI returned an unexpected result. Check that it supports this plugin.";

/**
 * The same host surface Agents in channels uses: one setup job, one busy
 * flag. With `owner`, the hosted daemon's gateway key acts for that owner
 * under the owner's grant permissions.
 */
export function registerChannelMembers(server: PluginServerContext, host: ChannelAgentsHost & { owner?: string }) {
  const acting = host.owner ? [`--owner=${host.owner}`] : [];
  // Outcomes of the last apply, kept only for the target that produced them.
  let results: { revision: string; items: ChannelMemberResult[] } | null = null;

  const claim = async (revision: string, read = false) => {
    await host.sync(read);
    if (revision !== host.revision()) throw new Error("Ghost Kitchen connection changed. Refresh before changing people in channels.");
    if (!host.ready()) throw new Error("Check your owner identity and Ghost Kitchen access before changing people in channels.");
    if (host.running()) throw new Error("A Ghost Kitchen request is already running.");
    host.setBusy(true);
  };

  server.handle(channelMembersRead, async ({ targetRevision }) => {
    await claim(targetRevision, true);
    try {
      // Retry gateway changes an earlier removal or invite left pending. A
      // failure here never hides the roster the read returns.
      await host.run(["paseo", "channel-members", "converge", ...acting], "", 2 * 60_000).catch(() => undefined);
      const { code, stdout, stderr } = await host.run(["paseo", "channel-members", "show", ...acting]);
      if (code !== 0) {
        const unavailable = host.owner
          ? await channelMembersUnavailable(stderr, () => host.run(["paseo", "delegation", `--owner=${host.owner}`]))
          : null;
        if (unavailable) return { unavailable };
        // A refused grant that the summary cannot confirm is no more than a failed read.
        throw new Error(channelMembersFailure(grantRefused(stderr) ? "" : stderr));
      }
      let snapshot;
      try { snapshot = channelMembersSnapshot.parse(JSON.parse(stdout)); }
      catch { throw new Error(unexpected); }
      return { snapshot, results: results?.revision === targetRevision ? results.items : null };
    } finally {
      host.setBusy(false);
    }
  });

  server.handle(channelMembersApply, async ({ targetRevision, changes }) => {
    await claim(targetRevision);
    results = null;
    const count = changes.length === 1 ? "1 member change" : `${changes.length} member changes`;
    host.setJob({ phase: "running", message: `Applying ${count}…` });
    host.setBusy(false);
    void (async () => {
      try {
        const { stdout, stderr } = await host.run(
          ["paseo", "channel-members", "set", ...acting],
          JSON.stringify({ changes }),
          5 * 60_000,
        );
        // A partial failure exits nonzero with its report on stdout.
        if (!stdout) throw new Error(channelMembersFailure(stderr));
        let report;
        try { report = channelMembersSetReport.parse(JSON.parse(stdout)); }
        catch { throw new Error(unexpected); }
        if (report.results.length !== changes.length) throw new Error(unexpected);
        results = { revision: targetRevision, items: report.results };
        const failed = report.results.filter(({ ok }) => !ok).length;
        host.setJob(
          failed
            ? { phase: "error", message: `${failed} of ${count} did not complete. People in channels shows what the relay confirmed.` }
            : { phase: "done", message: `Applied ${count}. People in channels shows the members re-read from the relay.` },
        );
      } catch (error) {
        host.setJob({
          phase: "error",
          message:
            error instanceof Error && !(error instanceof SyntaxError || error instanceof z.ZodError)
              ? `${error.message} Refresh People in channels to see what holds.`
              : unexpected,
        });
      }
    })();
    return { accepted: true as const };
  });
}
