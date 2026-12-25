import { createHash, randomUUID } from "node:crypto";
import { constants } from "node:fs";
import { lstat, mkdir, open, rename, rm } from "node:fs/promises";
import { homedir } from "node:os";
import { join } from "node:path";
import type { PluginServerContext } from "@getpaseo/plugin/server";
import { z } from "zod";
import { channelAgentsSetReport, channelAgentsSnapshot } from "../shared/channel-agents";
import { channelInviteReport, channelMembersSnapshot } from "../shared/channel-members";
import { requestedChannelId, reviewRequestChannel } from "./workspace-request-plan";
import { channelId, publicKey } from "../shared/contracts";
import {
  canonicalChannelName,
  channelEditable,
  newWorkspaceApply,
  newWorkspaceCheck,
  newWorkspaceDiscard,
  newWorkspaceRead,
  pendingWorkspace,
  planRefusal,
  workspaceRequestInbox,
  workspaceRequests,
  workspaceRequestReview,
  workspaceRequestApprove,
  type NewWorkspacePlan,
  type PendingWorkspace,
  type StepName,
} from "../shared/new-workspace";
import { deriveSlug, type WorkspaceRecord } from "../shared/workspaces";
import { channelAgentsFailure } from "./channel-agents";
import { createWorkspace, readWorkspaces } from "./workspaces";

type Job = Readonly<{ phase: "running" | "done" | "error"; message: string }>;
type Result = { code: number | null; stdout: string; stderr: string };
type Run = (args: string[], input?: string, timeout?: number) => Promise<Result>;

/** What the setup server shares with the New workspace section. */
export type NewWorkspaceHost = {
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
  /** The owner key and relay of the current target, which key the saved plan. */
  identity(): Promise<{ owner: string; relay: string }>;
  /** Fixed words for a CLI failure no section-specific rule names. */
  failure(stderr: string): string;
  /** A confirmed workspace list, so First workspace offers the new workspace. */
  listed(revision: string, workspaces: WorkspaceRecord[]): void;
  /** Channels changed: refresh the channel names other sections show. Runs inside the job. */
  channelsChanged(): Promise<void>;
};

const unexpected = "The Ghost Kitchen CLI returned an unexpected result. Check that it supports this plugin.";
const step = 25_000;

const channelMessages = {
  membership_required: "Ask the Ghost Kitchen operator to admit your owner public key, then check access again. Nothing was created.",
  name_taken: "An open channel with this name already exists in this Ghost Kitchen community. Choose another name, or make the channel private. Nothing was created.",
  policy: "The invited person's channel-add settings refused the invitation. Ask them to allow it, then retry.",
  not_allowed: "The relay does not let your owner key create channels. Ask the Ghost Kitchen operator, or use an existing channel. Nothing was created.",
  id_taken: "This plan's channel ID belongs to a channel you do not own. Discard this new workspace and start again.",
  differs: "An earlier attempt already created this channel with other settings than these, and nothing more was written. Discard this new workspace to keep that channel as it is, or change it in Ghost Kitchen to match these settings, then retry.",
  owner_key_required: "Creating a channel needs this host's owner identity, not a delegated key.",
  incompatible: "This Ghost Kitchen Setup bundle's CLI cannot create channels. Install the matching bundle.",
  unconfirmed: "Ghost Kitchen did not confirm the channel. Retry: it uses the same channel ID, so it never creates a second channel.",
};
type ChannelReason = keyof typeof channelMessages;
const refusalCode = z.enum(["name_taken", "membership_required", "owner_key_required", "not_allowed", "policy"]);
const channelOutcome = z.discriminatedUnion("outcome", [
  z.object({ outcome: z.literal("refused"), code: refusalCode }).strict(),
  z.object({ outcome: z.literal("id_taken") }).strict(),
  z.object({ outcome: z.literal("differs") }).strict(),
  z.object({ outcome: z.literal("unconfirmed") }).strict(),
]);
const cliError = z.object({
  error: z.string(), message: z.string(), retryable: z.boolean().optional(), channel_create: z.unknown().optional(),
});

function finalError(stderr: string) {
  const text = stderr.trimEnd();
  try {
    const record = cliError.safeParse(JSON.parse(text.slice(text.lastIndexOf("\n") + 1)));
    return record.success ? record.data : undefined;
  } catch { return undefined; }
}

// Older CLIs put the operation marker first. Detail can contain arbitrary
// channel names and relay text, including another operation's marker.
function legacyChannelReason(message: string): ChannelReason {
  const detail = message.replace(/^conflict: /u, "");
  if (detail.startsWith("channel_differs: ")) return "differs";
  if (detail.startsWith("channel_id_taken: ")) return "id_taken";
  if (detail.startsWith("channel_name_taken: an open channel named ")) return "name_taken";
  const prefix = "channel_create_refused: the relay refused to create the channel: ";
  if (message.startsWith(prefix)) {
    const body = message.slice(prefix.length);
    if (/^(?:restricted: )?relay_membership_required(?: |$)/u.test(body)) return "membership_required";
    return body.startsWith("policy:") ? "policy" : "not_allowed";
  }
  if (/^(?:auth error: )?Paseo pairing and setup require the owner's direct signing key\b/u.test(message)) return "owner_key_required";
  if (/^(?:relay error 403: )?relay_membership_required$/u.test(message)) return "membership_required";
  if (/^error: (?:unrecognized subcommand|unexpected argument) /u.test(message)) return "incompatible";
  return "unconfirmed";
}

/** Fixed guidance for the read-only name check. */
export function channelRefusal(stderr: string): string {
  return channelMessages[legacyChannelReason(finalError(stderr)?.message ?? stderr)];
}

function createFailure({ code, stdout, stderr }: Result): ChannelReason {
  if (!code || stdout.trim()) return "unconfirmed";
  const record = finalError(stderr);
  if (!record) {
    return code === 2 && legacyChannelReason(stderr) === "incompatible" && /^Usage: buzz paseo(?: channel(?: create)?)? /mu.test(stderr)
      ? "incompatible" : "unconfirmed";
  }
  let reason: ChannelReason;
  if ("channel_create" in record) {
    const result = channelOutcome.safeParse(record.channel_create);
    if (!result.success || record.retryable !== false) return "unconfirmed";
    reason = result.data.outcome === "refused" ? result.data.code : result.data.outcome;
  } else {
    if (record.retryable) return "unconfirmed";
    reason = legacyChannelReason(record.message);
    // Older CLIs can retry a POST after losing its reply. Even a name
    // conflict can come from that second POST. Only local checks prove
    // this invocation never sent the create.
    if (reason !== "owner_key_required" && refusalCode.safeParse(reason).success) return "unconfirmed";
  }
  const matches = (exit: number, category: string) => code === exit && record.error === category;
  switch (reason) {
    case "name_taken": case "id_taken": case "differs":
      return matches(5, "conflict") ? reason : "unconfirmed";
    case "owner_key_required": return matches(3, "auth_error") ? reason : "unconfirmed";
    case "membership_required": return matches(3, "auth_error") || matches(4, "error") ? reason : "unconfirmed";
    case "not_allowed": case "policy": return matches(4, "error") ? reason : "unconfirmed";
    case "incompatible": return matches(1, "user_error") ? reason : "unconfirmed";
    case "unconfirmed": return reason;
  }
}

const channelReport = z.object({
  channel_id: channelId,
  name: z.string().max(1024),
  visibility: z.enum(["private", "open"]),
  archived: z.boolean(),
  created: z.boolean(),
  owner: z.literal(true),
});

// Version 2 marks a journal whose approval names its agents. Older Ghost Kitchen Setup
// accepts only version 1, so after a rollback it offers to discard such a
// journal instead of dropping the list and retrying as "every agent".
const journalFile = z.object({
  version: z.union([z.literal(1), z.literal(2)]),
  owner: publicKey,
  relay: z.string().max(4096),
  pending: pendingWorkspace,
});

/**
 * The saved plan of each owner and relay, private to the host user. It is
 * written before the first relay write and removed only when every step is
 * confirmed, or when the owner discards it.
 */
export function planStore(directory = join(homedir(), ".config", "buzz-paseo-setup")) {
  const path = (key: { owner: string; relay: string }) =>
    join(directory, `new-workspace-${createHash("sha256").update(`${key.relay}\n${key.owner}`).digest("hex").slice(0, 32)}.json`);
  const privateDirectory = async () => {
    await mkdir(directory, { recursive: true, mode: 0o700 });
    const info = await lstat(directory);
    if (!info.isDirectory() || info.uid !== process.getuid?.() || (info.mode & 0o077) !== 0)
      throw new Error("The Ghost Kitchen Setup directory on this host must be private to the Paseo host user.");
  };
  return {
    async load(key: { owner: string; relay: string }): Promise<PendingWorkspace | null> {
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
    async save(key: { owner: string; relay: string }, pending: PendingWorkspace) {
      const temporary = `${path(key)}.${randomUUID()}.tmp`;
      try {
        await privateDirectory();
        const file = await open(temporary, constants.O_WRONLY | constants.O_CREAT | constants.O_EXCL | constants.O_NOFOLLOW, 0o600);
        try {
          const version = Array.isArray(pending.plan.approval?.agents) ? 2 : 1;
          await file.writeFile(JSON.stringify({ version, ...key, pending }));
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
        throw new Error(unsaved);
      }
    },
  };
}

const unreadable =
  "The saved progress of a new workspace on this host could not be read. Discard it to start again; anything it created stays.";
const unsaved = "This host could not save the progress of the new workspace in its private Ghost Kitchen Setup directory.";

const sameChannel = (a: NewWorkspacePlan["channel"], b: NewWorkspacePlan["channel"]) => JSON.stringify(a) === JSON.stringify(b);
const sameWorkspace = (a: NewWorkspacePlan["workspace"], b: NewWorkspacePlan["workspace"]) =>
  a.name.trim() === b.name.trim() && JSON.stringify([...new Set(a.sources)].sort()) === JSON.stringify([...new Set(b.sources)].sort());

const ordinarySteps: StepName[] = ["channel", "workspace", "agents"];
const approvedSteps: StepName[] = ["workspace"];

/** What a finished apply created, in one sentence. */
export function createdSummary(pending: PendingWorkspace) {
  const channel = pending.created.channel;
  const name = channel ? `#${channel.name}` : "the channel";
  const parts = [
    pending.plan.channel.mode === "existing" || !channel
      ? "used your existing channel"
      : channel.created === false
        ? `confirmed the ${channel.visibility} channel ${name} that an earlier attempt created, which you own`
        : `created the ${channel.visibility} channel ${name}, which you own`,
    `created the workspace ${pending.created.slug} with your hosted daemon's gateway in ${name}`,
  ];
  if (pending.plan.approval?.person) parts.push("confirmed the invited person in the private channel");
  const approved = pending.plan.approval?.agents;
  if (approved) {
    const roster = pending.created.roster;
    const keys = (list: readonly string[]) => list.map((key) => `${key.slice(0, 8)}…`).join(", ");
    if (!approved.length) parts.push("added no agents, as approved");
    else if (!roster) parts.push(`could not read whether the approved ${approved.length === 1 ? "agent" : "agents"} (${keys(approved)}) joined; Agents in channels shows the membership`);
    else {
      parts.push(`confirmed ${roster.joined.length} of ${approved.length} approved ${approved.length === 1 ? "agent" : "agents"} in the channel`);
      if (roster.not_joined.length) parts.push(`the relay roster does not list ${keys(roster.not_joined)}`);
    }
  }
  const shared = pending.plan.agents.filter(({ state }) => state === "shared").length;
  const added = pending.plan.agents.length;
  if (added)
    parts.push(`set ${added === 1 ? "1 agent" : `${added} agents`} there (${added - shared} private, ${shared} shared)`);
  return `Ghost Kitchen Setup ${parts.join(", ")}. Each step was confirmed by re-reading the relay.`;
}

/** Whether two approved agent lists are the same choice (null is "every eligible agent"). */
function sameAgents(a: readonly string[] | null, b: readonly string[] | null) {
  if (a === null || b === null) return a === b;
  return a.length === b.length && a.every((agent) => b.includes(agent));
}

export function registerNewWorkspace(server: PluginServerContext, host: NewWorkspaceHost, store = planStore()) {
  // The last fully confirmed result, kept for the target that produced it.
  let completed: { revision: string; pending: PendingWorkspace } | null = null;

  const check = async (revision: string, read = false) => {
    await host.sync(read);
    if (revision !== host.revision()) throw new Error("Ghost Kitchen connection changed. Refresh before creating a workspace.");
    if (!host.ready()) throw new Error("Check your owner identity and Ghost Kitchen access before creating a workspace.");
  };
  const claim = async (revision: string, read = false) => {
    await check(revision, read);
    if (host.running()) throw new Error("A Ghost Kitchen request is already running.");
    host.setBusy(true);
  };

  server.handle(newWorkspaceRead, async ({ targetRevision }) => {
    // Reads only the saved plan, so it also shows progress while an apply runs.
    await check(targetRevision, true);
    const pending = await store.load(await host.identity());
    const done = completed;
    return { pending, completed: !pending && done && done.revision === targetRevision ? done.pending : null };
  });

  server.handle(newWorkspaceCheck, async ({ targetRevision, plan }) => {
    await claim(targetRevision, true);
    try {
      const pending = await store.load(await host.identity());
      const channel = pending?.channel_id ?? (plan.channel.mode === "existing" ? plan.channel.channel_id : "");
      if (pending?.steps.workspace !== "done") {
        const { workspaces } = await readWorkspaces(host.run);
        const refusal = planRefusal(plan, workspaces, channel);
        if (refusal) return { refusal };
      }
      // A channel whose create may have landed would find its own name taken.
      if (plan.channel.mode === "new" && channelEditable(pending)) {
        const { code, stdout, stderr } = await host.run(
          ["paseo", "channel", "create", "--check", "--name=" + plan.channel.name, "--visibility=" + plan.channel.visibility],
          "",
          step,
        );
        if (code !== 0) throw new Error(channelRefusal(stderr));
        let taken;
        try { taken = z.object({ taken: z.boolean().nullable() }).parse(JSON.parse(stdout)).taken; }
        catch { throw new Error(unexpected); }
        if (taken) return { refusal: channelMessages.name_taken.replace(" Nothing was created.", "") };
      }
      return { refusal: null };
    } finally {
      host.setBusy(false);
    }
  });

  async function readMembers() {
    const { code, stdout } = await host.run(["paseo", "channel-members", "show"], "", step);
    if (code !== 0) throw new Error("Ghost Kitchen could not confirm channel privacy and membership. Retry.");
    return channelMembersSnapshot.parse(JSON.parse(stdout));
  }

  async function readRequests(gateway: string, id?: string) {
    const { code, stdout, stderr } = await host.run(
      ["paseo", "workspace-request", "list", "--gateway=" + gateway, ...(id ? ["--id=" + id] : [])],
      "", step,
    );
    if (code !== 0) throw requestReadFailure(stderr);
    return workspaceRequestInbox.parse(JSON.parse(stdout));
  }

  function requestReadFailure(stderr: string) {
    return new Error(stderr.includes("gateway has no active delegation")
      ? "The hosted gateway no longer has an active grant. Check Ghost Kitchen access before continuing."
      : "Ghost Kitchen could not verify workspace requests. Check the connection and retry.");
  }

  async function confirmLiveGateway(gateway: string) {
    const { code, stderr } = await host.run(["paseo", "workspace-request", "check", "--gateway=" + gateway], "", step);
    if (code !== 0) throw requestReadFailure(stderr);
  }

  function currentGateway() {
    const gateway = host.gateway();
    if (!gateway) throw new Error("Complete daemon setup and gateway admission first.");
    return gateway;
  }

  server.handle(workspaceRequests, async ({ targetRevision }) => {
    await claim(targetRevision, true);
    try {
      const pending = await store.load(await host.identity());
      if (pending?.plan.approval) return { requests: [], truncated: false, pending };
      const [{ requests, truncated }, { workspaces }] = await Promise.all([
        readRequests(currentGateway()), readWorkspaces(host.run),
      ]);
      const seen = new Set(workspaces.map(({ slug }) => slug));
      const available = requests.filter(({ name }) => {
        const slug = deriveSlug(name);
        if (!slug || seen.has(slug)) return false;
        seen.add(slug);
        return true;
      });
      return { requests: available, truncated, pending: null };
    } finally { host.setBusy(false); }
  });

  async function readOwnAgents() {
    const { code, stdout } = await host.run(["paseo", "channel-agents", "show"], "", step);
    if (code !== 0) throw new Error("Ghost Kitchen could not read your agents. Retry.");
    return channelAgentsSnapshot.parse(JSON.parse(stdout)).agents;
  }

  async function review(id: string, gateway: string) {
    const [{ requests }, members] = await Promise.all([readRequests(gateway, id), readMembers()]);
    const request = requests.find((item) => item.id === id);
    if (!request) throw new Error("This workspace request expired or came from an earlier hosted daemon.");
    const checked = reviewRequestChannel(members, request.name, gateway);
    const chosen = request.agents ?? null;
    // An older request names no agents; its approval enrolls every eligible one.
    const own = chosen === null ? [] : await readOwnAgents();
    const requested = chosen?.map((pubkey) => {
      const agent = own.find((entry) => entry.pubkey === pubkey);
      return { pubkey, name: agent?.name ?? `Agent ${pubkey.slice(0, 8)}`, yours: !!agent };
    }) ?? null;
    const notRequested = chosen === null ? [] : own.filter(({ pubkey }) => !chosen.includes(pubkey)).map(({ name }) => name);
    return { ...checked, requested, notRequested };
  }

  server.handle(workspaceRequestReview, async ({ targetRevision, id }) => {
    await claim(targetRevision, true);
    try {
      if (await store.load(await host.identity())) throw new Error("Finish the saved workspace creation before reviewing another request.");
      return await review(id, currentGateway());
    } finally { host.setBusy(false); }
  });

  server.handle(workspaceRequestApprove, async ({ targetRevision, id, channel, person, agents = null }) => {
    await claim(targetRevision);
    try {
      const saved = await store.load(await host.identity());
      const gateway = currentGateway();
      if (saved) {
        if (saved.plan.approval?.id !== id || saved.plan.approval.person !== person
            || !sameAgents(saved.plan.approval.agents ?? null, agents))
          throw new Error("Finish the other saved workspace creation first.");
        if (saved.plan.approval.gateway !== gateway)
          throw new Error("The hosted daemon enrollment changed. Discard this request and send a new one.");
        return await apply(targetRevision, saved.plan, gateway);
      }
      const checked = await review(id, gateway);
      const permitted = person === null ? checked.allowNoTeammate : checked.people.some(({ pubkey }) => pubkey === person);
      if (channel !== checked.channel || !permitted)
        throw new Error("The channel or its eligible people changed. Review the request again.");
      // Only a subset of the hosted choice, and only your agents, may join.
      const approvable = checked.requested?.filter(({ yours }) => yours).map(({ pubkey }) => pubkey) ?? null;
      if ((approvable === null) !== (agents === null) || agents?.some((agent) => !approvable?.includes(agent)))
        throw new Error("The requested agents changed. Review the request again.");
      return await apply(targetRevision, {
        channel: channel ? { mode: "existing", channel_id: channel }
          : { mode: "new", name: checked.channelName, visibility: "private", description: "" },
        workspace: { name: checked.name, sources: [] },
        agents: [],
        approval: { id, person, gateway, agents },
      }, gateway);
    } finally { host.setBusy(false); }
  });

  server.handle(newWorkspaceApply, async ({ targetRevision, plan }) => {
    if (plan.approval) throw new Error("Approve this request from Workspace requests.");
    await claim(targetRevision);
    try { return await apply(targetRevision, plan, currentGateway()); }
    finally { host.setBusy(false); }
  });

  async function apply(targetRevision: string, plan: NewWorkspacePlan, gateway: string) {
    const key = await host.identity();
    const saved = await store.load(key);
    if (plan.approval) await confirmLiveGateway(gateway);
    // Steps confirmed done never change; the rest may be edited before a retry.
    if (saved) {
      if (saved.plan.approval?.id !== plan.approval?.id)
        throw new Error("Finish the saved workspace creation before starting another.");
      if (saved.plan.channel.mode !== plan.channel.mode || ((saved.steps.channel === "done" || saved.channel_sent) && !sameChannel(saved.plan.channel, plan.channel)))
        throw new Error("The channel of this new workspace cannot change now: it was created, or an earlier create may have landed. Retry it as it is, or discard it.");
      if (saved.steps.workspace === "done" && !sameWorkspace(saved.plan.workspace, plan.workspace))
        throw new Error("The workspace of this new workspace is already created and cannot change here.");
    }
    // A new channel's ID is chosen once, before anything is written.
    const channel = saved?.channel_id ?? (plan.channel.mode === "existing" ? plan.channel.channel_id
      : plan.approval ? requestedChannelId(key.owner, plan.workspace.name) : randomUUID());
    if (saved?.steps.workspace !== "done") {
      const { workspaces } = await readWorkspaces(host.run);
      if (plan.approval && !saved && workspaces.some(({ slug }) => slug === deriveSlug(plan.workspace.name)))
        throw new Error("This workspace already exists. Manage its members in People in channels.");
      const refusal = planRefusal(plan, workspaces, channel);
      if (refusal) throw new Error(refusal);
    }
    // An older journal may already have created a channel before losing its
    // reply. Only treat it as reused through the relay's strict roster check.
    const legacyChannel = saved?.approval_legacy_channel ?? (!!plan.approval
      && !!saved && !saved.approval_created_at && (saved.steps.channel === "done"
        || (saved.channel_sent && (await readMembers()).channels.some(({ channel_id }) => channel_id === channel))));
    const done = (name: StepName) => saved?.steps[name] === "done";
    const pending: PendingWorkspace = {
      channel_id: channel,
      plan,
      steps: {
        channel: plan.channel.mode === "existing" || done("channel") ? "done" : "pending",
        ...(plan.approval ? { person: done("person") ? "done" : "pending" } : {}),
        workspace: done("workspace") ? "done" : "pending",
        agents: "pending",
      },
      channel_sent: saved?.channel_sent ?? false,
      ...(plan.approval ? {
        approval_created_at: saved?.approval_created_at ?? Math.floor(Date.now() / 1000),
        approval_legacy_channel: legacyChannel,
      } : {}),
      errors: { channel: null, workspace: null, agents: null },
      created: saved?.created ?? { channel: null, slug: null },
      agent_results: saved?.agent_results?.filter(result => result.ok && result.channel_id === channel &&
        plan.agents.some(choice => choice.agent === result.agent && choice.state === result.requested)) ?? null,
    };
    await store.save(key, pending);
    completed = null;
    host.setJob({ phase: "running", message: "Creating your new workspace…" });

    void (async () => {
      let current: StepName = plan.approval ? "workspace" : "channel";
      const steps = plan.approval ? approvedSteps : ordinarySteps;
      const stepLabel = () => `Step ${steps.indexOf(current) + 1} of ${steps.length}`;
      const save = () => store.save(key, pending);
      const progress = (name: StepName, message: string) => {
        current = name;
        host.setJob({ phase: "running", message: `Step ${steps.indexOf(name) + 1} of ${steps.length}: ${message}` });
      };
      try {
        const channel = pending.channel_id;
        if (!plan.approval && pending.steps.channel !== "done" && plan.channel.mode === "new") {
          const description = plan.channel.description.trim();
          progress("channel", `creating #${canonicalChannelName(plan.channel.name)}…`);
          // From here until a refusal says otherwise, the create may land.
          const wasSent = pending.channel_sent;
          pending.channel_sent = true;
          await save();
          const { code, stdout, stderr } = await host.run(
            [
              "paseo", "channel", "create",
              "--id=" + channel,
              "--name=" + plan.channel.name,
              "--visibility=" + plan.channel.visibility,
              ...(description ? ["--description=" + description] : []),
            ],
            "",
            step,
          );
          if (code !== 0) {
            const reason = createFailure({ code, stdout, stderr });
            // A refusal only describes this invocation. Never unlock an earlier
            // send or claim it wrote nothing until the relay confirms its ID.
            if (reason === "incompatible" || refusalCode.safeParse(reason).success) {
              pending.channel_sent = wasSent;
              if (wasSent) throw new Error(channelMessages.unconfirmed);
            }
            throw new Error(channelMessages[reason]);
          }
          let report;
          try { report = channelReport.parse(JSON.parse(stdout)); }
          catch { throw new Error(unexpected); }
          if (report.channel_id !== channel) throw new Error(unexpected);
          if (report.archived) throw new Error(`#${report.name} is archived, so it cannot hold a workspace. Unarchive it in People in channels, Channel settings, then retry.`);
          pending.steps.channel = "done";
          pending.created.channel = { name: report.name, visibility: report.visibility, created: report.created };
          await save();
        }
        if (pending.steps.workspace !== "done") {
          const slug = deriveSlug(plan.workspace.name.trim()) ?? "";
          const approvedAgents = plan.approval?.agents ?? null;
          progress("workspace", plan.approval
            ? `creating the workspace ${slug} and adding your gateway and ${approvedAgents === null ? "eligible agents" : approvedAgents.length === 1 ? "the approved agent" : `the ${approvedAgents.length} approved agents`}…`
            : `creating the workspace ${slug} and adding your hosted daemon's gateway…`);
          if (plan.approval) {
            const createsChannel = plan.channel.mode === "new" && !legacyChannel;
            const description = plan.channel.mode === "new" ? plan.channel.description.trim() : "";
            pending.channel_sent = pending.channel_sent || createsChannel;
            await save();
            const { code, stdout, stderr } = await host.run([
              "paseo", "workspace", "approve", "--name=" + plan.workspace.name.trim(),
              "--channel=" + channel, "--gateway=" + gateway,
              ...(plan.approval.person ? ["--teammate=" + plan.approval.person] : []),
              // The relay enrolls exactly this list; an empty one enrolls no agent.
              ...(approvedAgents === null ? [] : [approvedAgents.length ? "--agents=" + approvedAgents.join(",") : "--agents"]),
              "--created-at=" + pending.approval_created_at,
              ...(createsChannel && plan.channel.mode === "new" ? ["--new-channel=" + plan.channel.name,
                ...(description ? ["--description=" + description] : [])] : []),
              ...(legacyChannel ? ["--reconcile-legacy"] : []),
            ], "", step);
            if (code !== 0) {
              if (stderr.includes("requested workspace slug already exists"))
                throw new Error("This workspace name is already used by a Ghost Kitchen project. Discard this request and choose a different name.");
              if (stderr.includes("gateway has no active delegation")) throw requestReadFailure(stderr);
              if (stderr.includes("private channel must match the approved human roster"))
                throw new Error("This private channel no longer has the approved roster. Check People in channels.");
              if (stderr.includes("not one of the owner's agents"))
                throw new Error("An approved agent is no longer one of your agents. Discard this approval and review the request again.");
              if (stderr.includes("malformed hosted workspace approval"))
                throw new Error("Your Ghost Kitchen relay cannot approve only the chosen agents yet, so nothing was created. Ask the relay operator to update the relay, then retry.");
              throw new Error(host.failure(stderr));
            }
            if (approvedAgents !== null) {
              // The approval committed: unreadable output only makes the roster unknown.
              let output: unknown = null;
              try { output = JSON.parse(stdout); } catch { output = null; }
              const report = z.object({ agents: z.object({ joined: z.array(publicKey), not_joined: z.array(publicKey) }).nullable() })
                .safeParse(output);
              pending.created.roster = report.success ? report.data.agents : null;
            }
            if (plan.approval.person) {
              // The approval added the person; the invite adds their live, bound gateways.
              progress("workspace", "adding your teammate's gateways…");
              const invite = await host.run(
                ["paseo", "channel-members", "add", "--channel=" + channel, "--pubkey=" + plan.approval.person],
                "",
                step,
              );
              let invited;
              try { invited = channelInviteReport.parse(JSON.parse(invite.stdout)); }
              catch { throw new Error(invite.stdout ? unexpected : host.failure(invite.stderr)); }
              if (!invited.ok)
                throw new Error("Your teammate's gateways could not all be added or confirmed. Retry: it adds only what is missing.");
            }
            pending.steps.channel = "done";
            pending.steps.person = "done";
            if (createsChannel && plan.channel.mode === "new") {
              pending.created.channel = { name: plan.channel.name, visibility: "private", created: true };
            }
          } else {
            await createWorkspace(host.run, { name: plan.workspace.name, sources: plan.workspace.sources, channel, gateway }, host.failure);
          }
          // Confirm by a re-read, which First workspace and Workspaces then offer.
          const { workspaces } = await readWorkspaces(host.run);
          if (!workspaces.some((workspace) => workspace.slug === slug && workspace.channel === channel))
            throw new Error("Ghost Kitchen did not confirm the workspace. Retry: it reuses the same channel.");
          host.listed(targetRevision, workspaces);
          pending.steps.workspace = "done";
          pending.created.slug = slug;
          await save();
        }
        // A confirmed addition belongs to the earlier attempt. A later
        // removal must survive retrying another agent's failure.
        const remaining = plan.agents.filter(choice => !pending.agent_results?.some(result => result.agent === choice.agent));
        if (remaining.length) {
          const count = plan.agents.length === 1 ? "1 agent" : `${plan.agents.length} agents`;
          progress("agents", `setting ${count} in the channel…`);
          const { stdout, stderr } = await host.run(
            ["paseo", "channel-agents", "set"],
            JSON.stringify({ changes: remaining.map(({ agent, state }) => ({ channel_id: channel, agent, state })) }),
            5 * 60_000,
          );
          // A partial failure exits nonzero with its report on stdout.
          if (!stdout) throw new Error(channelAgentsFailure(stderr));
          let report;
          try { report = channelAgentsSetReport.parse(JSON.parse(stdout)); }
          catch { throw new Error(unexpected); }
          if (report.results.length !== remaining.length || !remaining.every(choice => report.results.some(result =>
            result.channel_id === channel && result.agent === choice.agent && result.requested === choice.state))) throw new Error(unexpected);
          pending.agent_results = [...(pending.agent_results ?? []), ...report.results];
          const failed = report.results.filter(({ ok }) => !ok).length;
          if (failed) throw new Error(`${failed} of ${count} did not reach the chosen state. New workspace lists what the relay confirmed for each.`);
        }
        pending.steps.agents = "done";
        current = plan.approval ? "workspace" : "agents";
        await store.remove(key);
        completed = { revision: targetRevision, pending };
        await host.channelsChanged().catch(() => undefined);
        host.setJob({ phase: "done", message: createdSummary(pending) });
      } catch (error) {
        const message =
          error instanceof Error && !(error instanceof SyntaxError || error instanceof z.ZodError) ? error.message : unexpected;
        pending.steps[current] = "failed";
        pending.errors[current] = message.slice(0, 1024);
        let saved = true;
        await save().catch(() => { saved = false; });
        if (pending.steps.channel === "done") await host.channelsChanged().catch(() => undefined);
        host.setJob({
          phase: "error",
          message: `${stepLabel()} did not complete: ${message} Steps already done stay done; retry continues with the same channel.${saved ? "" : " This host could not save the progress, so retry repeats the earlier steps, which change nothing."}`,
        });
      }
    })();
    return { accepted: true as const };
  }

  server.handle(newWorkspaceDiscard, async ({ targetRevision }) => {
    await claim(targetRevision);
    try {
      const key = await host.identity();
      // A saved plan that cannot be read can still be discarded.
      let unknown = false;
      const pending = await store.load(key).catch(() => { unknown = true; return null; });
      let message = unknown
        ? "Ghost Kitchen Setup forgot the saved progress, which could not be read, so what it created is unknown. Anything it created stays; Agents in channels and Workspaces list your channels and workspaces."
        : "Ghost Kitchen Setup forgot this new workspace. Nothing was created.";
      if (pending) {
        const name = pending.created.channel ? `#${pending.created.channel.name}` : null;
        let exists: boolean | null = pending.steps.channel === "done" ? true : null;
        let listed = name;
        if (exists === null) {
          // An unconfirmed create may have landed: ask the relay.
          const { code, stdout } = await host.run(["paseo", "channel-agents", "show"], "", step).catch(() => ({ code: 1, stdout: "" }));
          try {
            if (code !== 0) throw new Error();
            const found = channelAgentsSnapshot.parse(JSON.parse(stdout)).channels.find(({ channel_id }) => channel_id === pending.channel_id);
            exists = !!found;
            if (found) listed = `#${found.name}`;
          } catch { exists = null; }
        }
        let slug = pending.created.slug;
        if (!slug && exists) {
          // A workspace create whose reply was lost may have landed too.
          const wanted = deriveSlug(pending.plan.workspace.name.trim());
          const listed = await readWorkspaces(host.run).catch(() => null);
          slug = listed?.workspaces.find((w) => w.slug === wanted && w.channel === pending.channel_id)?.slug ?? null;
        }
        const workspace = slug ? ` and the workspace ${slug}` : "";
        message =
          pending.plan.channel.mode === "existing"
            ? `Ghost Kitchen Setup forgot this new workspace. Nothing is deleted: your channel keeps its members${workspace ? `, and${workspace} stays` : ""}.`
            : exists === false
            ? "Ghost Kitchen Setup forgot this new workspace. Nothing was created."
            : exists === null
              ? "Ghost Kitchen Setup forgot this new workspace. Whether its channel was created could not be read; Agents in channels lists your channels."
              : `Ghost Kitchen Setup forgot this new workspace. What it created stays: ${listed ?? "the channel"}${workspace}. Choose ${listed ?? "it"} as an existing channel to continue.`;
      }
      await store.remove(key);
      completed = null;
      return { message };
    } finally {
      host.setBusy(false);
    }
  });
}
