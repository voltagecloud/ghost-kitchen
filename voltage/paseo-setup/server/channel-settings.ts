import type { PluginServerContext } from "@getpaseo/plugin/server";
import { z } from "zod";
import {
  channelSettings,
  channelSettingsApply,
  channelSettingsChanges,
  channelSettingsCheck,
  channelSettingsMessage,
  channelSettingsRead,
  channelSettingsReason,
  channelSettingsRefusal,
  type ChannelSettingsChanges,
  type ChannelSettingsRequest,
  type ChannelSettingsResult,
} from "../shared/channel-settings";
import { canonicalChannelName } from "../shared/new-workspace";
import type { ChannelAgentsHost } from "./channel-agents";

/** The host Agents in channels uses, plus a refresh of the channel names other sections show. */
export type ChannelSettingsHost = ChannelAgentsHost & { channelsChanged(): Promise<void> };

const unexpected = "The Ghost Kitchen CLI returned an unexpected result. Check that it supports this plugin.";
// Each read or check fits in Paseo's 60 s RPC limit.
const step = 25_000;

/** The CLI's input: only the fields the owner asked to change. */
const input = (request: ChannelSettingsRequest) => JSON.stringify(request);

function failure(stderr: string, channel: string) {
  return new Error(channelSettingsMessage(channelSettingsReason(stderr), channel));
}

/**
 * The job's final words name what changed, so sections that re-read when the
 * job's message changes see consecutive applies as different jobs.
 */
export function appliedMessage(changes: ChannelSettingsChanges, name: string) {
  const done: string[] = [];
  if (changes.archived === false) done.push("unarchived");
  if (changes.name !== null) done.push("renamed");
  if (changes.description !== null) done.push(changes.description ? "changed the description of" : "cleared the description of");
  if (changes.archived === true) done.push("archived");
  const verbs = done.length > 1 ? `${done.slice(0, -1).join(", ")} and ${done[done.length - 1]}` : done.join("");
  return `${verbs.charAt(0).toUpperCase()}${verbs.slice(1)} ${name}`;
}

export function registerChannelSettings(server: PluginServerContext, host: ChannelSettingsHost) {
  // The last apply's outcome, kept only for the target that produced it.
  let last: { revision: string; result: ChannelSettingsResult } | null = null;

  const claim = async (revision: string, read = false) => {
    await host.sync(read);
    if (revision !== host.revision()) throw new Error("Ghost Kitchen connection changed. Refresh before changing channel settings.");
    if (!host.ready()) throw new Error("Check your owner identity and Ghost Kitchen access before changing channel settings.");
    if (host.running()) throw new Error("A Ghost Kitchen request is already running.");
    host.setBusy(true);
  };

  const show = async (channel: string) => {
    const { code, stdout, stderr } = await host.run(["paseo", "channel", "show", "--id=" + channel], "", step);
    if (code !== 0) throw failure(stderr, "this channel");
    try { return channelSettings.parse(JSON.parse(stdout)); }
    catch { throw new Error(unexpected); }
  };

  server.handle(channelSettingsRead, async ({ targetRevision, channel }) => {
    await claim(targetRevision, true);
    try {
      const settings = await show(channel);
      const result = last?.revision === targetRevision && last.result.channel_id === channel ? last.result : null;
      return { settings, result };
    } finally {
      host.setBusy(false);
    }
  });

  server.handle(channelSettingsCheck, async ({ targetRevision, channel, request }) => {
    const refusal = channelSettingsRefusal(request);
    if (refusal) throw new Error(refusal);
    await claim(targetRevision);
    try {
      const { code, stdout, stderr } = await host.run(["paseo", "channel", "update", "--id=" + channel, "--check"], input(request), step);
      if (code !== 0) throw failure(stderr, "this channel");
      try {
        return z.object({ channel: channelSettings, changes: channelSettingsChanges, taken: z.boolean().nullable() })
          .transform(({ channel: settings, changes, taken }) => ({ settings, changes, taken }))
          .parse(JSON.parse(stdout));
      } catch {
        throw new Error(unexpected);
      }
    } finally {
      host.setBusy(false);
    }
  });

  server.handle(channelSettingsApply, async ({ targetRevision, channel, request }) => {
    const refusal = channelSettingsRefusal(request);
    if (refusal) throw new Error(refusal);
    await claim(targetRevision);
    last = null;
    host.setJob({ phase: "running", message: "Applying channel settings…" });
    host.setBusy(false);
    void (async () => {
      // What was asked, canonical as the CLI sends it.
      const changes: ChannelSettingsChanges = {
        name: request.name === undefined ? null : canonicalChannelName(request.name),
        description: request.description === undefined ? null : request.description.trim(),
        archived: request.archived ?? null,
      };
      const settle = (ok: boolean, reason: ChannelSettingsResult["reason"], message: string) => {
        last = { revision: targetRevision, result: { channel_id: channel, ok, reason, changes } };
        host.setJob({ phase: ok ? "done" : "error", message });
      };
      try {
        const { code, stdout, stderr } = await host.run(["paseo", "channel", "update", "--id=" + channel], input(request), 2 * step);
        if (code !== 0) {
          const reason = channelSettingsReason(stderr);
          settle(false, reason, `${channelSettingsMessage(reason, "this channel")} Channel settings shows what the relay holds.`);
          return;
        }
        let report;
        try { report = z.object({ channel: channelSettings, changed: z.boolean() }).parse(JSON.parse(stdout)); }
        catch { settle(false, "unavailable", unexpected); return; }
        const name = `#${report.channel.name}`;
        if (report.changed && (changes.name !== null || changes.archived !== null)) {
          // Other sections show channel names and the channels a workspace may use.
          await host.channelsChanged().catch(() => undefined);
        }
        settle(true, null, report.changed ? `${appliedMessage(changes, name)}, confirmed by re-reading the relay.` : `${name} already had these settings; nothing was changed.`);
      } catch (error) {
        settle(false, "unavailable", error instanceof Error && error.message ? `${error.message} Refresh Channel settings to see what holds.` : unexpected);
      }
    })();
    return { accepted: true as const };
  });
}
