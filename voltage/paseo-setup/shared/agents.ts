import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
import { channelId, publicKey } from "./contracts";
import starter from "./starter.team.json";

// Your agents: add one agent on its own, and archive or unarchive an agent
// you own. The CLI is the authority; these rules let Ghost Kitchen Setup refuse bad
// input before anything is written, and say what each action really does.

/** The CLI's limits on a new agent's name (characters) and instructions (UTF-8 bytes). */
export const maxAgentNameChars = 64;
export const maxInstructionsBytes = 16_384;

/** The starter team's roles, offered for one new agent. */
export const starterRoles = starter.members.map(({ definition }) => ({
  id: definition.name,
  instructions: definition.systemPrompt,
}));
export const blankRole = "blank";

export const harnesses = [
  { id: "codex", label: "Codex" },
  { id: "claude", label: "Claude" },
] as const;
export type Harness = (typeof harnesses)[number]["id"];

const text = (max: number) => z.string().max(max).refine((value) => !value.includes("\0"));

export const agentPlan = z.object({
  name: text(1024),
  /** A starter role's name, or "blank" for the owner's own instructions. */
  role: text(64),
  /** Used only by the blank role. */
  instructions: text(65_536),
  harness: z.enum(["codex", "claude"]),
  channel_id: channelId,
  firstChannelOnly: z.boolean().optional(),
  /** Share the agent in the channels it joins. */
  share: z.boolean().default(false),
});
export type AgentPlan = z.infer<typeof agentPlan>;

/** One agent the owner lists and whose profile names the owner; null fields are unknown. */
export const agentRecord = z.object({
  pubkey: publicKey,
  name: z.string().max(256),
  channels: z.number().int().nonnegative(),
  archived: z.boolean().nullable(),
  registered: z.boolean().nullable(),
});
export type AgentRecord = z.infer<typeof agentRecord>;

export const agentList = z.object({
  owner: publicKey,
  agents: z.array(agentRecord).max(2000),
  warnings: z.array(z.string().max(512)).max(4096),
});
export type AgentList = z.infer<typeof agentList>;

/** The instructions a plan gives the agent, or null for an unknown role. */
export function planInstructions(plan: Pick<AgentPlan, "role" | "instructions">): string | null {
  if (plan.role === blankRole) return plan.instructions.trim();
  return starterRoles.find(({ id }) => id === plan.role)?.instructions ?? null;
}

const sameName = (a: string, b: string) => a.trim().toLowerCase() === b.trim().toLowerCase();

/** Unarchived agents of yours that already use this name, ignoring case. */
export function namesakes(name: string, agents: readonly AgentRecord[]) {
  return agents.filter((agent) => agent.archived !== true && sameName(agent.name, name));
}

/** Archived agents of yours with this name; a new agent may reuse it. */
export function archivedNamesakes(name: string, agents: readonly AgentRecord[]) {
  return agents.filter((agent) => agent.archived === true && sameName(agent.name, name));
}

/** A name with a short key, so agents that share a name stay distinguishable. */
export const keyedName = (agent: { name: string; pubkey: string }) => `${agent.name || "Agent"} (${agent.pubkey.slice(0, 8)})`;

/**
 * Why this plan cannot be applied, or null. `agents` is null when your
 * agents could not be read; `channels` are the channels you can choose.
 */
export function planRefusal(
  plan: AgentPlan,
  agents: readonly AgentRecord[] | null,
  channels: readonly { channel_id: string }[],
): string | null {
  const name = plan.name.trim();
  if (!name) return "Enter a name for the agent.";
  if ([...name].length > maxAgentNameChars) return `Use a name of at most ${maxAgentNameChars} characters.`;
  if (/\p{Cc}/u.test(name)) return "Use a name without line breaks or control characters.";
  const instructions = planInstructions(plan);
  if (instructions === null) return "Choose a starter role or a blank role.";
  if (plan.role === blankRole && !instructions) return "Enter the agent's instructions for a blank role.";
  if (new TextEncoder().encode(instructions).length > maxInstructionsBytes)
    return `Use instructions of at most ${maxInstructionsBytes} bytes.`;
  if (!channels.some(({ channel_id }) => channel_id === plan.channel_id)) return "Choose a channel you post in for the agent's first start.";
  if (agents === null) return "Your agents could not be read, so the name cannot be checked. Refresh, then review again.";
  const taken = namesakes(name, agents);
  if (taken.length)
    return `${keyedName(taken[0])} already uses this name. Choose another name, or archive that agent first.`;
  return null;
}

/** What an add does, said before it runs. */
export function addSteps(name: string, channel: string, share: boolean, firstChannelOnly = false) {
  const sharing = share
    ? ` In each channel it joins, members can invoke ${name} and its configured tools, and other agents can hand it work.`
    : ` Only you can invoke it until you share it, and your other agents cannot hand it work there.`;
  return `Ghost Kitchen Setup creates a new key for ${name} on this host, publishes its profile and your listing, adds it to ${channel}, posts a welcome there that mentions it, and starts it once in that thread with your Sandbox manager.${firstChannelOnly ? "" : " It also joins your other active stream and forum channels where you can post."}${sharing}`;
}

/** How long a new agent takes to appear, from the manager and daemon code. */
export const pickupWait =
  "Its first start runs in a Sandbox and can take a few minutes. Once it runs, your hosted daemon lists it as a provider and in Agent Profiles within about two minutes, with no restart; the profile's When to use note follows about 30 seconds later.";

/** What archiving changes, and what it does not. */
export function archiveEffects(name: string) {
  return `Archiving hides ${name} from pickers that read the relay's archive list, such as Ghost Kitchen Desktop's mention and member pickers and Agents in channels here. It does not stop ${name}: it can still post, mentions still start it in a Sandbox, its Sandbox manager registration and its provider and Agent Profile on your hosted daemon stay, and its channel memberships and sharing do not change. To stop it replying in a channel, remove it there in Agents in channels before you archive it; that section does not list archived agents.`;
}

export function unarchiveEffects(name: string) {
  return `Unarchiving shows ${name} in those pickers again. Nothing else changes: it kept its channels, sharing and registration while archived.`;
}

/** An add saved on this host from before its first write until it is confirmed. */
export const pendingAdd = z.object({
  /** Chosen before the first write and reused by every retry. */
  id: z.uuid(),
  plan: agentPlan,
  /** An attempt was sent whose outcome is not known to be a refusal before any write. */
  sent: z.boolean(),
  /** The agent key an attempt reported, once known. */
  agent: publicKey.nullable(),
  /** Fixed words for the last failure. */
  error: z.string().max(1024).nullable(),
});
export type PendingAdd = z.infer<typeof pendingAdd>;

export const addedAgent = z.object({
  name: z.string().max(256),
  pubkey: publicKey,
  harness: z.string().max(64),
  channel_id: channelId,
  /** Confirmed shared in its channel by the re-read. */
  shared: z.boolean().default(false),
});
export type AddedAgent = z.infer<typeof addedAgent>;

const target = z.object({ targetRevision: z.string() });

export const agentsRead = defineRpc({
  name: "setup.agents.read",
  input: target,
  output: z.object({
    /** Null when the read failed: every agent's state is then unknown. */
    list: agentList.nullable(),
    pending: pendingAdd.nullable(),
    /** A saved add exists on this host but cannot be read; only Discard recovers. */
    unreadable: z.boolean().default(false),
    /** The last confirmed add on this target. */
    added: addedAgent.nullable(),
  }),
});

export const agentsAdd = defineRpc({
  name: "setup.agents.add",
  input: target.extend({ plan: agentPlan }),
  output: z.object({ accepted: z.literal(true) }),
});

export const agentsDiscard = defineRpc({
  name: "setup.agents.discard",
  input: target,
  output: z.object({ message: z.string().max(1024) }),
});

export const agentsArchive = defineRpc({
  name: "setup.agents.archive",
  input: target.extend({ agent: publicKey, archived: z.boolean() }),
  output: z.object({ accepted: z.literal(true) }),
});
