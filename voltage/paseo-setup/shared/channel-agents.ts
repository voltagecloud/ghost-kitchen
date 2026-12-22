import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
import { channelId, publicKey } from "./contracts";

// Which of the owner's agents are in which of the owner's channels, and
// whether each is shared there. The CLI reads and writes with the owner key;
// these contracts carry only its validated JSON and fixed reason codes.

export const channelAgentStates = [
  { id: "absent", label: "Not in channel" },
  { id: "private", label: "In channel, private" },
  { id: "shared", label: "Shared with channel" },
] as const;
export type ChannelAgentState = (typeof channelAgentStates)[number]["id"];
const state = z.enum(["absent", "private", "shared"]);

/** Most pairs one apply sends; the CLI enforces the same bound. */
export const maxChannelAgentChanges = 128;

export const channelAgentsSnapshot = z.object({
  owner: publicKey,
  channels: z
    .array(
      z.object({
        channel_id: channelId,
        name: z.string().max(1024),
        type: z.string(),
        private: z.boolean(),
        /** Private, with only you, your agents and your gateways in it; null when unknown. */
        solo: z.boolean().nullable().default(null),
      }),
    )
    .max(2000),
  agents: z
    .array(
      z.object({
        pubkey: publicKey,
        name: z.string().max(256),
        channels: z.number().int().nonnegative(),
        // Whether the Sandbox manager has a registration for this agent;
        // null when that could not be read completely.
        registered: z.boolean().nullable().default(null),
      }),
    )
    .max(2000),
  // Every pair that is listed, shared or unknown. Any other pair of a listed
  // channel and agent is known absent and unshared.
  pairs: z
    .array(
      z.object({
        channel_id: channelId,
        agent: publicKey,
        member: z.boolean().nullable(),
        listed: z.boolean().nullable(),
        shared: z.boolean().nullable(),
        state: state.nullable(),
        // The person allowlist; null when the grant has none (everyone who can post).
        people: z.array(publicKey).max(64).nullable().default(null),
      }),
    )
    .max(20_000),
  // What the relay advertises. Everything defaults off: an older CLI or relay
  // shows no allowlist controls and writes nothing.
  features: z
    .object({
      grant_v2: z.boolean().default(false),
      grant_create_only: z.boolean().default(false),
      sharing_choice: z.boolean().default(false),
    })
    .default({ grant_v2: false, grant_create_only: false, sharing_choice: false }),
  warnings: z.array(z.string().max(512)).max(4096),
  // Archived channels the owner posts in. They are named, never changed.
  archived_channels: z
    .array(z.object({ channel_id: channelId, name: z.string().max(1024) }))
    .max(2000)
    .default([]),
  // Owned agents the relay has archived. They are not offered for changes.
  excluded_agents: z
    .array(
      z.object({
        pubkey: publicKey,
        reason: z.string().max(64),
        name: z.string().max(256).optional(),
        channels: z.number().int().nonnegative().optional(),
      }),
    )
    .max(2000)
    .default([]),
});
export type ChannelAgentsSnapshot = z.infer<typeof channelAgentsSnapshot>;

/**
 * Registered agents first, then the agents the Sandbox manager has no
 * registration for. An agent whose registration is unknown stays first:
 * nothing is placed in the second group without the manager saying so.
 */
export function agentGroups(snapshot: ChannelAgentsSnapshot) {
  return {
    registered: snapshot.agents.filter(({ registered }) => registered !== false),
    unregistered: snapshot.agents.filter(({ registered }) => registered === false),
  };
}

/** Archived agents, which this section lists by name but never changes. */
export function archivedAgents(snapshot: ChannelAgentsSnapshot) {
  return snapshot.excluded_agents.filter(({ reason }) => reason === "archived");
}

/** Sharing controls teammate access. */
export const privateMeaning = "Private: only you can invoke it directly. Your private agents here can hand it your work.";

/** What shared means where teammates are. */
export const sharedMeaning = "Shared: the channel's members can invoke it and its configured tools, subject to access restrictions. Sharing can make the agent ineligible for automatic subscription routing. Check Routing & personas before starting a new thread.";

/**
 * Private agents in the selected channel. Unknown
 * pairs are left out of bulk sharing.
 */
export function privateAgentsForShareAll(snapshot: ChannelAgentsSnapshot, selectedChannel = "") {
  return snapshot.channels
    .filter(({ channel_id }) => channel_id === selectedChannel)
    .map(({ channel_id }) => ({
      channel_id,
      agents: snapshot.agents
        .filter(({ pubkey }) => pairView(snapshot, channel_id, pubkey).state === "private")
        .map(({ pubkey }) => pubkey),
    }))
    .filter(({ agents }) => agents.length > 0);
}

export const channelAgentReasons = [
  "state_unknown",
  "ineligible_channel",
  "ineligible_agent",
  "not_channel_admin",
  "owner_cannot_add",
  "agent_refuses_additions",
  "last_owner",
  "channel_archived",
  "grant_needs_membership",
  "feature_unavailable",
  "not_shared",
  "invalid_people",
  "relay_refused",
  "unavailable",
  "unconfirmed",
] as const;
export type ChannelAgentReason = (typeof channelAgentReasons)[number];

/** Owner-facing wording for each reason code. Relay text never reaches the client. */
export function channelAgentReasonMessage(reason: ChannelAgentReason, agent: string, channel: string): string {
  switch (reason) {
    case "not_channel_admin":
      return `The relay refused to remove ${agent}: it has not linked ${agent} to you yet, which it does when the agent first connects, so only an owner or admin of ${channel} can remove it. Ask a channel admin to remove ${agent}, then apply again.`;
    case "last_owner":
      return `${agent} is the only owner of ${channel}, so the relay keeps it there and nothing was removed. Make another member an owner of ${channel}, then apply again.`;
    case "owner_cannot_add":
      return `The relay refused to add ${agent}: you need posting access in ${channel}. Ask a channel admin, then apply again.`;
    case "agent_refuses_additions":
      return `${agent}'s channel addition policy refuses this add.`;
    case "channel_archived":
      return `${channel} is archived, so its members cannot change.`;
    case "grant_needs_membership":
      return `Sharing needs both you and ${agent} to be members of ${channel}. Refresh, then apply again.`;
    case "ineligible_channel":
      return `${channel} is no longer one of your active stream or forum channels.`;
    case "ineligible_agent":
      return `${agent}'s profile no longer names you as its owner, so this host will not change it.`;
    case "state_unknown":
      return `The current state of ${agent} in ${channel} could not be read, so nothing was changed. Refresh and try again.`;
    case "unavailable":
      return `The relay could not be reached while changing ${agent} in ${channel}. Refresh to see what holds, then retry.`;
    case "unconfirmed":
      return `The change to ${agent} in ${channel} was not confirmed by the re-read. Refresh to see the current state.`;
    case "feature_unavailable":
      return `This relay does not support person allowlists yet, so nothing was changed for ${agent} in ${channel}.`;
    case "not_shared":
      return `Share ${agent} in ${channel} before restricting who can invoke it.`;
    case "invalid_people":
      return `${agent}'s allowlist in ${channel} was not valid (it cannot list you or the agent, or more than 64 people). Nothing was changed.`;
    case "relay_refused":
      return `The relay refused the change to ${agent} in ${channel}. Refresh and try again.`;
  }
}

export const channelAgentResult = z.object({
  channel_id: channelId,
  agent: publicKey,
  requested: state,
  confirmed: state.nullable(),
  ok: z.boolean(),
  reason: z.enum(channelAgentReasons).nullable(),
});
export type ChannelAgentResult = z.infer<typeof channelAgentResult>;

export const channelAgentsSetReport = z.object({
  results: z.array(channelAgentResult).max(maxChannelAgentChanges),
  snapshot: channelAgentsSnapshot.nullable(),
});

export const channelAgentChange = z.object({ channel_id: channelId, agent: publicKey, state });
export type ChannelAgentChange = z.infer<typeof channelAgentChange>;

export const channelAgentsRead = defineRpc({
  name: "setup.channel-agents.read",
  input: z.object({ targetRevision: z.string() }),
  output: z.object({
    snapshot: channelAgentsSnapshot,
    /** Per-pair outcomes of the last apply on this target, or null. */
    results: z.array(channelAgentResult).nullable(),
  }),
});

export const channelAgentsApply = defineRpc({
  name: "setup.channel-agents.apply",
  input: z.object({
    targetRevision: z.string(),
    changes: z
      .array(channelAgentChange)
      .min(1)
      .max(maxChannelAgentChanges)
      .refine(
        (changes) => new Set(changes.map(({ channel_id, agent }) => `${channel_id}:${agent}`)).size === changes.length,
        "Each channel and agent pair may appear once.",
      ),
  }),
  output: z.object({ accepted: z.literal(true) }),
});

export type PairView = {
  /** Null when the pair could not be read. */
  state: ChannelAgentState | null;
  /** Null when unknown. True when the roster lists the agent in any role. */
  listed: boolean | null;
  /** Null when unknown. */
  shared: boolean | null;
};

/** The confirmed state of one pair in a snapshot. */
export function pairView(snapshot: ChannelAgentsSnapshot, channel: string, agent: string): PairView {
  const pair = snapshot.pairs.find((entry) => entry.channel_id === channel && entry.agent === agent);
  if (pair) return { state: pair.state, listed: pair.listed, shared: pair.shared };
  const known =
    snapshot.channels.some(({ channel_id }) => channel_id === channel) &&
    snapshot.agents.some(({ pubkey }) => pubkey === agent);
  return known ? { state: "absent", listed: false, shared: false } : { state: null, listed: null, shared: null };
}

/**
 * Whether choosing `desired` changes anything. Choosing "Not in channel" for
 * an absent agent still disables a sharing grant left enabled, so a later add
 * does not re-share it.
 */
export function pairNeedsChange(view: PairView, desired: ChannelAgentState) {
  if (view.state === null) return false;
  if (desired !== view.state) return true;
  return desired === "absent" && (view.shared !== false || view.listed !== false);
}

/** Why allowlist controls are absent, in the owner's words. */
export const allowlistUnavailable =
  "Person allowlists need relay support (grant-v2) that this relay has not turned on, so who can invoke a shared agent cannot be restricted here yet. Every channel member who can post can invoke it.";

/** The allowlist of one pair; null when unrestricted or unknown. */
export function pairPeople(snapshot: ChannelAgentsSnapshot, channel: string, agent: string): string[] | null {
  return snapshot.pairs.find((entry) => entry.channel_id === channel && entry.agent === agent)?.people ?? null;
}

/** One line on who can invoke a shared agent. */
export function allowlistSummary(people: string[] | null, label: (key: string) => string): string {
  if (people === null) return "Who can invoke it: every channel member who can post.";
  if (!people.length) return "Who can invoke it: only you.";
  return `Who can invoke it: you and ${people.map(label).join(", ")}.`;
}

export const allowlistActions = ["set", "add", "remove", "clear"] as const;
export type AllowlistAction = (typeof allowlistActions)[number];

export const channelAgentsPeople = defineRpc({
  name: "setup.channel-agents.people",
  input: z.object({
    targetRevision: z.string(),
    channel_id: channelId,
    agent: publicKey,
    action: z.enum(allowlistActions),
    people: z.array(publicKey).max(64).default([]),
  }),
  output: z.object({
    ok: z.boolean(),
    reason: z.enum(channelAgentReasons).nullable(),
    people: z.array(publicKey).max(64).nullable(),
  }),
});

export const channelAgentsPeopleReport = z.object({
  ok: z.boolean(),
  reason: z.enum(channelAgentReasons).nullable(),
  people: z.array(publicKey).max(64).nullable(),
});
