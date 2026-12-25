import { createHash, randomUUID } from "node:crypto";
import { constants } from "node:fs";
import { lstat, mkdir, open, rename, rm } from "node:fs/promises";
import { homedir } from "node:os";
import { join } from "node:path";
import type { PluginServerContext } from "@getpaseo/plugin/server";
import { z } from "zod";
import {
  agentList,
  agentsAdd,
  agentsArchive,
  agentsDiscard,
  agentsRead,
  keyedName,
  pendingAdd,
  pickupWait,
  planInstructions,
  planRefusal,
  type AddedAgent,
  type AgentPlan,
  type PendingAdd,
} from "../shared/agents";
import { channelId, channelJoinReport, pendingJoins, publicKey } from "../shared/contracts";

type Job = Readonly<{ phase: "running" | "done" | "error"; message: string }>;
type Result = { code: number | null; stdout: string; stderr: string };
type Run = (args: string[], input?: string, timeout?: number) => Promise<Result>;

/** What the setup server shares with the Your agents section. */
export type AgentsHost = {
  /** Apply saved host settings between operations. A read first waits, bounded, for another short request. */
  sync(read?: boolean): Promise<void>;
  revision(): string;
  /** A configured target whose owner admission is confirmed. */
  ready(): boolean;
  /** The admitted gateway from daemon setup, or null. */
  gateway(): string | null;
  running(): boolean;
  setBusy(busy: boolean): void;
  setJob(job: Job): void;
  run: Run;
  /** The owner key and relay of the current target, which key the saved add. */
  identity(): Promise<{ owner: string; relay: string }>;
  /** The channels the owner can choose, from the last access check. */
  channels(): { channel_id: string; name: string }[];
  /** Fixed words for a CLI failure no section-specific rule names. */
  failure(stderr: string): string;
  /** A confirmed add: refresh the agent catalog other sections show. Runs inside the job. */
  agentsChanged(): Promise<void>;
};

const unexpected = "The Ghost Kitchen CLI returned an unexpected result. Check that it supports this plugin.";
/** The CLI waits up to 10 minutes for the manager to start the agent. */
const addTimeout = 15 * 60_000;
const step = 25_000;

const unconfirmed = "Ghost Kitchen did not confirm the add. Retry: it reuses the same agent key, welcome thread and start request, so it never creates a second agent.";
const differs = "This host already holds this add's agent with another name or channel. Discard this add to start again.";
const readFailed = "Your channel or agents could not be read to check this add, so this attempt wrote nothing. Retry.";
const refusals = new Map<string, { exit: number; message: string }>([
  ["agent_channel_limit", { exit: 1, message: "A worker can receive mentions in up to 64 channels. Discard this add and turn off Add to all my channels." }],
  ["agent_name_taken", { exit: 1, message: "Another of your unarchived agents already has this name. Discard this add and choose another name, or archive that agent first, then retry." }],
  ["agent_channel_ineligible", { exit: 1, message: "The chosen channel is not an active stream or forum channel you can post in. Discard this add and choose another channel." }],
  ["agent_channel_unknown", { exit: 4, message: readFailed }],
  ["agent_names_unknown", { exit: 4, message: readFailed }],
  ["agent_add_differs", { exit: 1, message: differs }],
  ["invalid_agent_plan", { exit: 1, message: "The Ghost Kitchen CLI refused the name, instructions or harness. Discard this add and check them." }],
  ["owner_key_required", { exit: 3, message: "Paseo setup requires the owner's direct signing key." }],
  ["invalid_manager", { exit: 1, message: "Check the Sandbox manager public key and WSS relay before retrying." }],
]);
const addError = z.object({
  error: z.string(),
  message: z.string(),
  retryable: z.literal(false),
  agent_add: z.unknown().optional(),
});
const addOutcome = z.discriminatedUnion("outcome", [
  z.object({ outcome: z.literal("before_write"), code: z.string().min(1) }).strict(),
  z.object({ outcome: z.literal("unconfirmed") }).strict(),
]);
const uncertain = { beforeWrite: false, message: unconfirmed };

// Old CLIs put the code first. The same agent_add_differs prefix was also
// emitted after profile publication, so only the two early forms qualify.
function legacyRefusal(message: string): string | undefined {
  if (message === "auth error: Paseo pairing and setup require the owner's direct signing key") return "owner_key_required";
  if (message.startsWith("pairing requires a WSS relay, but the relay is ")) return "invalid_manager";
  if (message === "agent_add_differs: this add ID already belongs to an agent with another name or channel" ||
      message === "agent_add_differs: this add already created an agent with another name") return "agent_add_differs";
  return /^(invalid_agent_plan|agent_name_taken|agent_names_unknown|agent_channel_ineligible|agent_channel_unknown|agent_channel_limit): .+$/u.exec(message)?.[1];
}

// Only the final error can speak for this invocation. A structured outcome
// takes precedence over human text, even when the outcome is unfamiliar.
function addFailure({ code, stderr }: Result, fallback: AgentsHost["failure"]) {
  if (!code) return uncertain;
  const text = stderr.trimEnd();
  const line = text.slice(text.lastIndexOf("\n") + 1).trimStart();
  let message = line;
  let refusal: string | undefined;
  if (line.startsWith("{")) {
    let record: unknown;
    try { record = JSON.parse(line); } catch { return uncertain; }
    const parsed = addError.safeParse(record);
    if (!parsed.success) return uncertain;
    const error = parsed.data;
    message = error.message;
    if ("agent_add" in error) {
      const detail = addOutcome.safeParse(error.agent_add);
      if (!detail.success) return uncertain;
      if (detail.data.outcome === "before_write") refusal = detail.data.code;
    } else {
      refusal = legacyRefusal(message);
    }
    if (refusal && error.error !== (code === 1 ? "user_error" : code === 3 ? "auth_error" : "error")) return uncertain;
  } else {
    if (/^error: (unrecognized subcommand|unexpected argument) /u.test(text)) {
      const usage = /^Usage: buzz paseo(?: agent(?: add)?)? /mu.test(text);
      return { beforeWrite: code === 2 && usage, message: "This Ghost Kitchen Setup bundle's CLI cannot add agents. Install the matching bundle." };
    }
    if (line !== text || /[{"\[]/u.test(line)) return uncertain;
    refusal = legacyRefusal(line);
  }
  if (refusal) {
    const known = refusals.get(refusal);
    return known?.exit === code ? { beforeWrite: true, message: known.message } : uncertain;
  }
  // Guidance alone must never change the saved sent state.
  if (message === "agent_add_differs: this add already uses another channel")
    return { beforeWrite: false, message: differs };
  if (message.includes("journal") || message.includes("another import"))
    return { beforeWrite: false, message: "The local agent journal on this host is unavailable or busy. Keep it and retry from this host." };
  if (message.includes("agent_channel_limit")) return uncertain; // Shared guidance here is for team import.
  const shared = fallback(message);
  return shared.startsWith("Ghost Kitchen did not complete") ? uncertain : { beforeWrite: false, message: shared };
}

/** Fixed words for a failed archive or unarchive. */
export function archiveFailure(stderr: string, fallback: (stderr: string) => string): string {
  if (stderr.includes("agent_is_owner")) return "Your own key cannot be archived here.";
  if (stderr.includes("agent_is_gateway")) return "A gateway key cannot be archived here.";
  if (stderr.includes("agent_not_owned"))
    return "This key is not one of your agents: you do not list it, or its profile does not name you as its owner. Nothing was changed.";
  if (stderr.includes("archive_state_unknown"))
    return "The relay's list of archived agents could not be read, so nothing was changed. Retry.";
  if (stderr.includes("archive_unconfirmed"))
    return "The relay accepted the request, but its archive list does not show the change yet. Refresh Your agents later to see whether it holds.";
  if (stderr.includes("unrecognized subcommand") || stderr.includes("unexpected argument"))
    return "This Ghost Kitchen Setup bundle's CLI cannot archive agents. Install the matching bundle.";
  const shared = fallback(stderr);
  return shared.startsWith("Ghost Kitchen did not complete")
    ? "Ghost Kitchen did not confirm the change. Refresh Your agents to see the current state."
    : shared;
}

const addReport = channelJoinReport.extend({
  channel_id: channelId,
  agents: z.array(z.object({ name: z.string().max(256), pubkey: publicKey, deployed: z.boolean(), harness: z.string().max(64), shared: z.boolean().default(false) })).length(1),
  failed: z.array(z.unknown()),
  warnings: z.array(z.unknown()),
});
const archiveReport = z.object({ agent: publicKey, name: z.string().max(256), archived: z.boolean(), changed: z.boolean() });

const journalFile = z.object({ version: z.literal(1), owner: publicKey, relay: z.string().max(4096), pending: pendingAdd });

const unreadable =
  "The saved add on this host could not be read. Discard it to start again; an agent it created stays and is listed in Your agents.";
const unsaved = "This host could not save the add in its private Ghost Kitchen Setup directory, so nothing was sent.";

/**
 * The saved add of each owner and relay, private to the host user. It is
 * written before the first CLI call and removed only when the agent is
 * confirmed started, or when the owner discards it.
 */
export function addStore(directory = join(homedir(), ".config", "buzz-paseo-setup")) {
  const path = (key: { owner: string; relay: string }) =>
    join(directory, `add-agent-${createHash("sha256").update(`${key.relay}\n${key.owner}`).digest("hex").slice(0, 32)}.json`);
  return {
    async load(key: { owner: string; relay: string }): Promise<PendingAdd | null> {
      let file;
      try {
        file = await open(path(key), constants.O_RDONLY | constants.O_NOFOLLOW);
      } catch (error) {
        if ((error as NodeJS.ErrnoException).code === "ENOENT") return null;
        throw new Error(unreadable);
      }
      try {
        const info = await file.stat();
        if (!info.isFile() || info.uid !== process.getuid?.() || (info.mode & 0o077) !== 0 || info.size > 256 * 1024)
          throw new Error(unreadable);
        const saved = journalFile.parse(JSON.parse(await file.readFile("utf8")));
        if (saved.owner !== key.owner || saved.relay !== key.relay) throw new Error(unreadable);
        return saved.pending;
      } catch {
        throw new Error(unreadable);
      } finally {
        await file.close();
      }
    },
    /** Write atomically. Throws fixed words; no host path reaches the client. */
    async save(key: { owner: string; relay: string }, pending: PendingAdd) {
      const temporary = `${path(key)}.${randomUUID()}.tmp`;
      try {
        await mkdir(directory, { recursive: true, mode: 0o700 });
        const info = await lstat(directory);
        if (!info.isDirectory() || info.uid !== process.getuid?.() || (info.mode & 0o077) !== 0) throw new Error();
        const file = await open(temporary, constants.O_WRONLY | constants.O_CREAT | constants.O_EXCL | constants.O_NOFOLLOW, 0o600);
        try {
          await file.writeFile(JSON.stringify({ version: 1, ...key, pending }));
          await file.sync();
        } finally {
          await file.close();
        }
        await rename(temporary, path(key));
      } catch {
        await rm(temporary, { force: true }).catch(() => undefined);
        throw new Error(unsaved);
      }
    },
    async remove(key: { owner: string; relay: string }) {
      try {
        await rm(path(key), { force: true });
      } catch {
        throw new Error("This host could not remove the saved add. Retry.");
      }
    },
  };
}

const samePlan = (a: AgentPlan, b: AgentPlan) =>
  a.name.trim() === b.name.trim() && a.role === b.role && planInstructions(a) === planInstructions(b) && a.harness === b.harness && a.channel_id === b.channel_id && !!a.share === !!b.share && !!a.firstChannelOnly === !!b.firstChannelOnly;

export function registerAgents(server: PluginServerContext, host: AgentsHost, store = addStore()) {
  // The last confirmed add, kept for the target that produced it.
  let added: { revision: string; agent: AddedAgent } | null = null;

  const claim = async (revision: string, read = false) => {
    await host.sync(read);
    if (revision !== host.revision()) throw new Error("Ghost Kitchen connection changed. Refresh before changing your agents.");
    if (!host.ready()) throw new Error("Check your owner identity and Ghost Kitchen access before changing your agents.");
    if (host.running()) throw new Error("A Ghost Kitchen request is already running.");
    host.setBusy(true);
  };
  const readList = async () => {
    const { code, stdout } = await host.run(["paseo", "agent", "list"], "", step);
    if (code !== 0) return null;
    try { return agentList.parse(JSON.parse(stdout)); } catch { return null; }
  };
  const channelName = (id: string) => {
    const channel = host.channels().find(({ channel_id }) => channel_id === id);
    return channel?.name ? `#${channel.name}` : "the chosen channel";
  };

  server.handle(agentsRead, async ({ targetRevision }) => {
    await claim(targetRevision, true);
    try {
      // An unreadable saved add must not hide the agents or the way to discard it.
      let unreadable = false;
      const pending = await store.load(await host.identity()).catch(() => { unreadable = true; return null; });
      const list = await readList();
      return { list, pending, unreadable, added: !pending && !unreadable && added?.revision === targetRevision ? added.agent : null };
    } finally {
      host.setBusy(false);
    }
  });

  server.handle(agentsAdd, async ({ targetRevision, plan }) => {
    await claim(targetRevision);
    let pending: PendingAdd;
    let key: { owner: string; relay: string };
    try {
      if (!host.gateway()) throw new Error("Complete daemon setup and gateway admission first.");
      key = await host.identity();
      const saved = await store.load(key);
      if (saved && !samePlan(saved.plan, plan))
        throw new Error(`An add of ${saved.plan.name.trim()} is saved on this host. Retry it as it is, or discard it.`);
      // A saved starter role this bundle no longer offers has no instructions to send.
      if (planInstructions(plan) === null)
        throw new Error("This add's role is not offered by this Ghost Kitchen Setup bundle. Discard it and choose a role again.");
      if (!saved) {
        // A first attempt checks the name against a fresh read; the CLI checks again.
        const refusal = planRefusal(plan, (await readList())?.agents ?? null, host.channels());
        if (refusal) throw new Error(refusal);
      }
      pending = saved ?? { id: randomUUID(), plan, sent: false, agent: null, error: null };
      // From here until a refusal before any write says otherwise, the add may land.
      const wasSent = pending.sent;
      pending = { ...pending, sent: true, error: null };
      await store.save(key, pending);
      pending = { ...pending, sent: wasSent };
      added = null;
      host.setJob({ phase: "running", message: `Adding ${plan.name.trim()}… Its first start in a Sandbox can take a few minutes.` });
    } finally {
      host.setBusy(false);
    }

    void (async () => {
      const name = plan.name.trim();
      let sent = true;
      try {
        let result;
        try {
          result = await host.run(
            ["paseo", "agent", "add", "--id=" + pending.id],
            JSON.stringify({ name, instructions: planInstructions(plan) ?? "", harness: plan.harness, channel_id: plan.channel_id, ...(plan.firstChannelOnly ? { first_channel_only: true } : {}), ...(!plan.share ? { keep_private: true } : {}) }),
            addTimeout,
          );
        } catch {
          // A timeout or lost process: the add may have landed.
          throw new Error(unconfirmed);
        }
        const { code, stdout } = result;
        if (!stdout) {
          const failure = addFailure(result, host.failure);
          if (failure.beforeWrite) sent = pending.sent;
          throw new Error(failure.message);
        }
        let report;
        try { report = addReport.parse(JSON.parse(stdout)); }
        catch { throw new Error(unexpected); }
        const [agent] = report.agents;
        pending = { ...pending, agent: agent.pubkey };
        if ((!report.pending_channel_count && code !== 0) || report.failed.length || !agent.deployed)
          throw new Error(`${keyedName(agent)} was created, but your Sandbox manager did not confirm its first start. Retry: it reuses the same agent.`);
        if (report.pending_channel_count)
          throw new Error(`${keyedName(agent)} started.${pendingJoins(report)}`);
        await store.remove(key);
        const shared = agent.shared;
        added = { revision: targetRevision, agent: { name: agent.name, pubkey: agent.pubkey, harness: agent.harness, channel_id: report.channel_id, shared } };
        await host.agentsChanged().catch(() => undefined);
        const sync = report.warnings.length
          ? " Your hosted daemon's provider list could not be updated; run setup with credential updates enabled to refresh it."
          : "";
        host.setJob({
          phase: "done",
          message: `Added ${keyedName(agent)}. It joined ${channelName(report.channel_id)}${shared ? ", is shared there for teammate access," : " as a private member"} and started there. ${pickupWait}${sync}`,
        });
      } catch (error) {
        const message = error instanceof Error && !(error instanceof SyntaxError || error instanceof z.ZodError) ? error.message : unexpected;
        pending = { ...pending, sent, error: message.slice(0, 1024) };
        let saved = true;
        await store.save(key, pending).catch(() => { saved = false; });
        host.setJob({
          phase: "error",
          message: `${message}${saved ? "" : " This host could not update the saved add; its earlier copy keeps the same agent key for a retry."}`,
        });
      }
    })();
    return { accepted: true as const };
  });

  server.handle(agentsDiscard, async ({ targetRevision }) => {
    await claim(targetRevision);
    try {
      const key = await host.identity();
      let unknown = false;
      const pending = await store.load(key).catch(() => { unknown = true; return null; });
      const name = pending?.plan.name.trim();
      const message = unknown
        ? "Ghost Kitchen Setup forgot the saved add, which could not be read. An agent it created stays and is listed in Your agents, where you can archive it."
        : !pending
          ? "There was no saved add to discard."
          : pending.agent
            ? `Ghost Kitchen Setup forgot this add. ${keyedName({ name: name!, pubkey: pending.agent })} stays: its key on this host, its profile and listing, and anything an attempt completed. It is listed in Your agents, where you can archive it.`
            : pending.sent
              ? `Ghost Kitchen Setup forgot this add. An attempt may have created ${name}; if it did, it is listed in Your agents, where you can archive it.`
              : "Ghost Kitchen Setup forgot this add. Nothing was created.";
      await store.remove(key);
      return { message };
    } finally {
      host.setBusy(false);
    }
  });

  server.handle(agentsArchive, async ({ targetRevision, agent, archived }) => {
    await claim(targetRevision);
    host.setJob({ phase: "running", message: archived ? "Archiving the agent…" : "Unarchiving the agent…" });
    host.setBusy(false);
    void (async () => {
      try {
        const { code, stdout, stderr } = await host.run(["paseo", "agent", archived ? "archive" : "unarchive", "--agent=" + agent], "", step);
        if (code !== 0) throw new Error(archiveFailure(stderr, host.failure));
        let report;
        try { report = archiveReport.parse(JSON.parse(stdout)); }
        catch { throw new Error(unexpected); }
        if (report.agent !== agent || report.archived !== archived) throw new Error(unexpected);
        const label = keyedName({ name: report.name, pubkey: report.agent });
        host.setJob({
          phase: "done",
          message: archived
            ? `${report.changed ? "Archived" : "Already archived:"} ${label}. Pickers that read the relay's archive hide it; it keeps running, posting, its channels, sharing and registration.`
            : `${report.changed ? "Unarchived" : "Not archived:"} ${label}. Pickers show it again.`,
        });
      } catch (error) {
        host.setJob({
          phase: "error",
          message: error instanceof Error && !(error instanceof SyntaxError || error instanceof z.ZodError) ? error.message : unexpected,
        });
      }
    })();
    return { accepted: true as const };
  });
}
