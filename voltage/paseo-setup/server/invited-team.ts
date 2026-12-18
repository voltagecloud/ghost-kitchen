import type { PluginServerContext } from "@getpaseo/plugin/server";
import { createHash, randomUUID } from "node:crypto";
import { readFile, rename, rm, writeFile } from "node:fs/promises";
import { homedir } from "node:os";
import path from "node:path";
import { z } from "zod";
import { channelAgentsSnapshot, pairView } from "../shared/channel-agents";
import { channelId, publicKey } from "../shared/contracts";
import { approveTeam, invitedTeams, type Proposal } from "../shared/invited-team";
import type { ChannelAgentsHost } from "./channel-agents";
import { privateConfigDirectory } from "./shared-workspaces";

const digest = (value: unknown) => createHash("sha256").update(JSON.stringify(value)).digest("hex");
const journal = z.object({ remaining: z.array(publicKey).max(128), uncertain: z.boolean() });
const listing = z.object({
  shared: z.array(z.object({ channel: channelId, can_post: z.boolean() })).max(32),
  workspaces: z.array(z.object({ channel: channelId })),
});

export function registerInvitedTeams(server: PluginServerContext, host: ChannelAgentsHost,
  relay: () => string, directory = path.join(homedir(), ".config", "buzz-paseo-setup")) {
  async function withOwner<T>(revision: string, read: boolean, task: () => Promise<T>) {
    await host.sync(read);
    if (!host.ready() || host.running() || host.revision() !== revision || !relay())
      throw new Error("Refresh Ghost Kitchen access before checking your team.");
    host.setBusy(true);
    try { return await task(); }
    catch { throw new Error("Could not confirm your team. Check access and retry."); }
    finally { host.setBusy(false); }
  }

  async function run(args: string[], input?: string) {
    const result = await host.run(["paseo", ...args], input, 120_000);
    if (result.code !== 0) throw new Error("Unconfirmed");
    return JSON.parse(result.stdout);
  }

  async function proposals() {
    const { shared, workspaces } = listing.parse(await run(["workspace", "list", "--with-shared"]));
    const ids = new Set(shared.filter(row => row.can_post).map(row => row.channel));
    for (const own of workspaces) ids.delete(own.channel);
    const entries: { file: string; proposal: Proposal }[] = [];
    if (!ids.size) return entries;
    const snapshot = channelAgentsSnapshot.parse(await run(["channel-agents", "show"]));
    for (const { channel_id: channel, name } of snapshot.channels) {
      if (!ids.has(channel)) continue;
      const file = path.join(directory, "join-" + digest([relay(), snapshot.owner, channel]) + ".json");
      let saved;
      try { saved = journal.parse(JSON.parse(await readFile(file, "utf8"))); }
      catch (error) { if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error; }
      if (saved && !saved.remaining.length && !saved.uncertain) continue;
      const remaining = saved && new Set(saved.remaining);
      const agents = snapshot.agents.filter(({ pubkey }) => {
        if (remaining && !remaining.has(pubkey)) return false;
        const pair = pairView(snapshot, channel, pubkey);
        return pair.state === "absent" && pair.listed === false && pair.shared === false;
      }).map(({ pubkey, name }) => ({ pubkey, name }));
      const revision = digest([file, name, saved, agents]);
      entries.push({ file, proposal: { channel, name, agents, revision, retry: !!saved, uncertain: !!saved?.uncertain } });
    }
    return entries;
  }

  server.handle(invitedTeams, ({ targetRevision }) => withOwner(targetRevision, true,
    async () => (await proposals()).map(entry => entry.proposal)));

  server.handle(approveTeam, input => withOwner(input.targetRevision, false, async () => {
    const entry = (await proposals()).find(({ proposal }) =>
      proposal.channel === input.channel && proposal.revision === input.revision);
    const selected = new Set(input.agents);
    if (!entry || entry.proposal.uncertain || selected.size !== input.agents.length ||
        entry.proposal.agents.filter(agent => selected.has(agent.pubkey)).length !== selected.size)
      throw new Error("Team changed");
    const save = async (remaining: string[], uncertain: boolean) => {
      await privateConfigDirectory(directory);
      const temp = entry.file + "." + randomUUID();
      try {
        await writeFile(temp, JSON.stringify({ remaining, uncertain }), { flag: "wx", mode: 0o600, flush: true });
        await rename(temp, entry.file);
      } finally { await rm(temp, { force: true }); }
    };
    // Never replay an ambiguous write. A successful add followed by removal
    // is indistinguishable from a lost response after a daemon restart.
    await save([], !!selected.size);
    if (!selected.size) return { confirmed: 0, remaining: 0, uncertain: false };
    const changes = input.agents.map(agent => ({ channel_id: input.channel, agent, state: "private" }));
    const report = z.object({ retry: z.array(publicKey), confirmed: z.number().int().nonnegative() })
      .parse(await run(["channel-agents", "join-private"], JSON.stringify({ changes })));
    if (report.retry.some(key => !selected.has(key))) throw new Error("Invalid result");
    const uncertain = report.retry.length + report.confirmed !== selected.size;
    await save(report.retry, uncertain && !report.retry.length);
    return { confirmed: report.confirmed, remaining: report.retry.length, uncertain };
  }));
}
