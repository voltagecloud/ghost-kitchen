import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
import { channelId, gatewayPermission, publicKey } from "./contracts";

// Who is in the owner's channels, and the people the owner adds, promotes,
// demotes or removes there. The CLI reads and writes with the owner key, or
// on the hosted daemon with its gateway key under the owner's grant; these
// contracts carry only its validated JSON and fixed reason codes.

const role = z.enum(["owner", "admin", "member", "guest", "bot"]);
export type MemberRole = z.infer<typeof role>;
/** The roles a person can be given here. "absent" removes them. Guests are read-only; only the owner's own key assigns that role. */
const desired = z.enum(["absent", "member", "admin", "guest"]);
export type DesiredRole = z.infer<typeof desired>;

export const identityClasses = ["self", "person", "own_agent", "own_gateway", "agent", "gateway"] as const;
export type IdentityClass = (typeof identityClasses)[number];

/** Most changes one apply sends; the CLI enforces the same bound. */
export const maxChannelMemberChanges = 64;

const identity = z.object({
  pubkey: publicKey,
  class: z.enum(identityClasses),
  name: z.string().max(256).optional(),
  // The attested owner of an agent, or the delegating owner of a gateway.
  owner: publicKey.optional(),
  // On the relay's signed community member list.
  community: z.literal(true).optional(),
});
export type Identity = z.infer<typeof identity>;

export const channelMembersSnapshot = z.object({
  owner: publicKey,
  /** "gateway" when the hosted daemon acts for the owner under its grant. */
  acting_as: z.enum(["owner", "gateway"]).default("owner"),
  /** The grant's hosted channel permissions when acting as the gateway. */
  permissions: z.array(gatewayPermission).max(3).default([]),
  channels: z
    .array(
      z.object({
        channel_id: channelId,
        name: z.string().max(1024),
        type: z.string(),
        private: z.boolean(),
        /** Archived channels are listed read-only; nothing changes there. */
        archived: z.boolean().default(false),
        /** The owner's own role there. */
        role,
        /** Null when the roster could not be read. */
        members: z.array(z.object({ pubkey: publicKey, role })).max(5000).nullable(),
        /** Agents a member can invoke there, from their owners' grants; null when unknown. */
        shared_agents: z.array(publicKey).max(5000).nullable().default(null),
        // Shared agents restricted to a person allowlist; null when unknown.
        agent_allowlists: z
          .array(z.object({ agent: publicKey, people: z.array(publicKey).max(64) }))
          .max(5000)
          .nullable()
          .default(null),
      }),
    )
    .max(2000),
  identities: z.array(identity).max(5000),
  /** False when the relay publishes no community member list this host trusts. */
  community_known: z.boolean(),
  /** True only when the relay enforces that a gateway's owner may post; guests are assigned only then. Missing from an older CLI means false. */
  guest_assignment: z.boolean().default(false),
  warnings: z.array(z.string().max(512)).max(4096),
});
export type ChannelMembersSnapshot = z.infer<typeof channelMembersSnapshot>;
export type ChannelView = ChannelMembersSnapshot["channels"][number];

export const channelMemberReasons = [
  "state_unknown",
  "ineligible_channel",
  "channel_archived",
  "own_key",
  "not_a_person",
  "owner_role",
  "last_owner",
  "community_unknown",
  "not_community_member",
  "add_as_member",
  "guest_from_setup",
  "guest_needs_relay_support",
  "not_allowed",
  "person_refuses_additions",
  "permission_missing",
  "demote_first",
  "no_delegation",
  "relay_refused",
  "unavailable",
  "unconfirmed",
] as const;
export type ChannelMemberReason = (typeof channelMemberReasons)[number];

/** Owner-facing wording for each reason code. Relay text never reaches the client. */
export function channelMemberReasonMessage(reason: ChannelMemberReason, person: string, channel: string): string {
  switch (reason) {
    case "not_allowed":
      return `The relay refused: you are not allowed to make this change in ${channel}. Owners and admins can remove people and change roles; ask one of them.`;
    case "person_refuses_additions":
      return `${person}'s own channel-add setting refuses additions by other people, so they were not added to ${channel}. Ask them to change that setting first.`;
    case "permission_missing":
      return `Your owner's grant to this hosted daemon does not include the permission this change to ${person} in ${channel} needs. Choose it in Ghost Kitchen Setup on your personal Paseo host and run setup again.`;
    case "demote_first":
      return `${person} is an admin of ${channel}. Make them a member first, then remove them.`;
    case "no_delegation":
      return `Your owner's grant to this hosted daemon is not active, so ${person} was not changed in ${channel}. Run setup again on your personal Paseo host to renew it.`;
    case "channel_archived":
      return `${channel} is archived, so its members cannot change.`;
    case "not_community_member":
      return `${person} is not a member of this Ghost Kitchen community, so they were not added to ${channel}. Ask the relay operator to admit them first.`;
    case "add_as_member":
      return `${person} was not added to ${channel}: people join as members. Add them, then promote them to admin.`;
    case "guest_from_setup":
      return `${person} was not made a guest of ${channel}. Assign guests from Ghost Kitchen Setup on your personal Paseo host; this hosted daemon cannot.`;
    case "guest_needs_relay_support":
      return `${person} was not made a guest of ${channel}. Guest roles need a relay update; nothing was changed.`;
    case "community_unknown":
      return `The relay's community member list could not be read, so ${person} was not added to ${channel}. Refresh and try again.`;
    case "last_owner":
      return `${person} is the only owner of ${channel}, so they cannot be removed.`;
    case "owner_role":
      return `${person} is an owner of ${channel}. Ownership does not change here.`;
    case "own_key":
      return "You cannot remove, promote or demote yourself here.";
    case "not_a_person":
      return `${person} is an agent, a gateway or a bot, so People in channels does not change it. Manage your own agents in Agents in channels.`;
    case "ineligible_channel":
      return `${channel} is no longer an active channel you can post in, so nothing was changed.`;
    case "state_unknown":
      return `The members of ${channel} could not be read, so nothing was changed for ${person}. Refresh and try again.`;
    case "unavailable":
      return `The relay could not be reached while changing ${person} in ${channel}. Refresh to see what holds, then retry.`;
    case "unconfirmed":
      return `The change to ${person} in ${channel} was not confirmed by the re-read. Refresh to see the current state.`;
    case "relay_refused":
      return `The relay refused the change to ${person} in ${channel}. Refresh and try again.`;
  }
}

/** The statuses a gateway of an invited person can end in. */
export const gatewayStatuses = [
  "added", "already_member", "no_live_grant", "unbound", "expired", "revoked", "policy", "unavailable", "unconfirmed",
  // Removal and follow outcomes: the gateway is gone, or at this role.
  "removed", "member", "guest",
] as const;

/** One gateway of a person: what an invite, removal or role change did to it. */
export const gatewayOutcome = z.object({
  /** Null for the note that the person has no live grant at all. */
  pubkey: publicKey.nullable(),
  /** A status above, or a refusal reason code from the CLI. */
  status: z.string().max(64),
  ok: z.boolean(),
});
export type GatewayOutcome = z.infer<typeof gatewayOutcome>;

/** One sentence on the gateways a change touched, or "" when none failed or skipped. */
export function gatewayNote(gateways: readonly GatewayOutcome[] | undefined, person: string): string {
  if (!gateways?.length) return "";
  const words: Record<string, string> = {
    no_live_grant: "has no live gateway grant",
    unbound: "named a gateway that does not name them back, so it was skipped",
    expired: "has a gateway whose grant expired, so it was skipped",
    revoked: "has a gateway whose grant was revoked, so it was skipped",
    policy: "has a gateway the channel's rules refuse, so it was skipped",
    unavailable: "has a gateway that could not be changed now",
    unconfirmed: "has a gateway whose change was not confirmed",
  };
  const notes = [...new Set(gateways.map(({ status }) => words[status]).filter(Boolean))];
  const failed = gateways.some(({ ok }) => !ok);
  if (!notes.length && !failed) return "";
  const detail = notes.length ? notes.join("; ") : "a gateway did not reach the chosen state";
  return `${person} ${detail}.${failed ? " Retry to finish: it changes only what is missing." : ""}`;
}

export const channelMemberResult = z.object({
  channel_id: channelId,
  pubkey: publicKey,
  requested: desired,
  /** The re-read role, "absent", or null when unknown. */
  confirmed: z.union([role, z.literal("absent")]).nullable(),
  ok: z.boolean(),
  reason: z.enum(channelMemberReasons).nullable(),
  /** The person's gateways this change touched; empty for people without any. */
  gateways: z.array(gatewayOutcome).max(64).default([]),
});
export type ChannelMemberResult = z.infer<typeof channelMemberResult>;

/** What `channel-members add` prints for one invite. */
export const channelInviteReport = z.object({
  channel_id: channelId,
  person: z.object({ pubkey: publicKey, status: z.string().max(64), ok: z.boolean() }),
  gateways: z.array(gatewayOutcome).max(64),
  no_live_grant: z.boolean(),
  ok: z.boolean(),
});

export const channelMembersSetReport = z.object({
  results: z.array(channelMemberResult).max(maxChannelMemberChanges),
});

export const channelMemberChange = z.object({ channel_id: channelId, pubkey: publicKey, role: desired });
export type ChannelMemberChange = z.infer<typeof channelMemberChange>;

/**
 * Why a hosted daemon cannot read the roster, as a closed set the client
 * renders itself. Raw CLI or relay errors never cross this boundary.
 */
export const channelMembersUnavailable = z.enum(["permission_missing", "delegation_inactive"]);
export type ChannelMembersUnavailable = z.infer<typeof channelMembersUnavailable>;

export const channelMembersRead = defineRpc({
  name: "setup.channel-members.read",
  input: z.object({ targetRevision: z.string() }),
  output: z.union([
    z.object({
      snapshot: channelMembersSnapshot,
      /** Per-change outcomes of the last apply on this target, or null. */
      results: z.array(channelMemberResult).nullable(),
    }),
    // A read the relay refused for a reason the owner can fix. The roster stays unknown.
    z.object({ unavailable: channelMembersUnavailable }),
  ]),
});

export const channelMembersApply = defineRpc({
  name: "setup.channel-members.apply",
  input: z.object({
    targetRevision: z.string(),
    changes: z
      .array(channelMemberChange)
      .min(1)
      .max(maxChannelMemberChanges)
      .refine(
        (changes) => new Set(changes.map(({ channel_id, pubkey }) => `${channel_id}:${pubkey}`)).size === changes.length,
        "Each channel and person may appear once.",
      ),
  }),
  output: z.object({ accepted: z.literal(true) }),
});

export function identityOf(snapshot: ChannelMembersSnapshot, pubkey: string): Identity | undefined {
  return snapshot.identities.find((entry) => entry.pubkey === pubkey);
}

/** A person's name and short key; names are not unique, keys are. */
export function personLabel(snapshot: ChannelMembersSnapshot, pubkey: string) {
  const name = identityOf(snapshot, pubkey)?.name;
  return `${name || "Unnamed"} (${pubkey.slice(0, 8)})`;
}

/** The person's role in the channel, "absent", or null when unknown. */
export function roleIn(snapshot: ChannelMembersSnapshot, channel: string, pubkey: string): MemberRole | "absent" | null {
  const view = snapshot.channels.find(({ channel_id }) => channel_id === channel);
  if (!view?.members) return null;
  return view.members.find((member) => member.pubkey === pubkey)?.role ?? "absent";
}

/** Which agents a person added to `channel` can invoke there, by name and short key. */
export function sharedAgentsNote(snapshot: ChannelMembersSnapshot, channel: string, name: string) {
  const shared = snapshot.channels.find(({ channel_id }) => channel_id === channel)?.shared_agents;
  if (!shared) return `Which agents are shared with ${name} could not be read; a person there can invoke every agent shared with it.`;
  if (!shared.length) return `No agent is shared with ${name} now.`;
  return `They can invoke the ${shared.length === 1 ? "agent" : `${shared.length} agents`} shared with ${name}: ${shared.map((key) => personLabel(snapshot, key)).join(", ")}.` + allowlistNote(snapshot, channel);
}

/** Whether the hosted daemon acts for the owner here, and with which permissions. */
export function delegated(snapshot: ChannelMembersSnapshot) {
  return snapshot.acting_as === "gateway";
}

/** Whether `snapshot` may make a change that needs `permission`; the owner always may. */
export function permits(snapshot: ChannelMembersSnapshot, permission: "channel-members" | "channel-admins") {
  return !delegated(snapshot) || snapshot.permissions.includes(permission);
}

/**
 * Whether the hosted daemon may move a person from `from` to `to` in
 * `channel`: the four transitions its grant names, each within the owner's
 * current role there, as the relay decides them. An admin is made a member
 * before removal.
 */
export function delegatedTransition(snapshot: ChannelMembersSnapshot, channel: string, from: MemberRole | "absent", to: DesiredRole) {
  const mine = snapshot.channels.find(({ channel_id }) => channel_id === channel)?.role;
  const elevated = mine === "owner" || mine === "admin";
  if (to === "guest") return false;
  if (from === "absent") return to === "member" && permits(snapshot, "channel-members");
  if (from === "member" && to === "absent") return elevated && permits(snapshot, "channel-members");
  if ((from === "member" && to === "admin") || (from === "admin" && to === "member")) return elevated && permits(snapshot, "channel-admins");
  return false;
}

/** Shown in place of the guest options while the relay cannot hold a guest's gateways read-only. */
export const guestRolesNeedRelayUpdate = "Guest roles need a relay update";

/** The text shown where a delegated owner would assign a guest. */
export const assignGuestsFromSetup = "Assign guests from Ghost Kitchen Setup";

/** Whether this section may change `pubkey`: a person, never an agent, gateway, bot or the owner. */
export function isPerson(snapshot: ChannelMembersSnapshot, channel: string, pubkey: string) {
  return identityOf(snapshot, pubkey)?.class === "person" && roleIn(snapshot, channel, pubkey) !== "bot";
}

/** An archived channel: its members are shown, never changed. */
export function isArchived(snapshot: ChannelMembersSnapshot, channel: string) {
  return !!snapshot.channels.find(({ channel_id }) => channel_id === channel)?.archived;
}

export type MemberEntry = { pubkey: string; role: MemberRole; identity: Identity | undefined };

/**
 * A channel's members in four groups. Anything that is not clearly a person
 * is listed read-only, with the agents and gateways of other owners.
 */
export function memberGroups(snapshot: ChannelMembersSnapshot, channel: string) {
  const view = snapshot.channels.find(({ channel_id }) => channel_id === channel);
  const groups = { self: null as MemberEntry | null, people: [] as MemberEntry[], yours: [] as MemberEntry[], others: [] as MemberEntry[] };
  for (const member of view?.members ?? []) {
    const entry = { ...member, identity: identityOf(snapshot, member.pubkey) };
    const kind = entry.identity?.class;
    if (kind === "self") groups.self = entry;
    else if (kind === "person" && member.role !== "bot") groups.people.push(entry);
    else if (kind === "own_agent" || kind === "own_gateway") groups.yours.push(entry);
    else groups.others.push(entry);
  }
  const order = (a: MemberEntry, b: MemberEntry) =>
    (a.identity?.name ?? "").localeCompare(b.identity?.name ?? "") || a.pubkey.localeCompare(b.pubkey);
  groups.people.sort(order);
  groups.yours.sort(order);
  groups.others.sort(order);
  return groups;
}

/** The owner's channels that list `pubkey`, by name. */
export function channelsWith(snapshot: ChannelMembersSnapshot, pubkey: string) {
  return snapshot.channels.filter(({ members }) => members?.some((member) => member.pubkey === pubkey));
}

/** Community members who are people and are not in the channel yet, named people first. */
export function candidates(snapshot: ChannelMembersSnapshot, channel: string) {
  if (!snapshot.community_known || roleIn(snapshot, channel, snapshot.owner) === null || isArchived(snapshot, channel) || !permits(snapshot, "channel-members")) return [];
  return snapshot.identities
    .filter((entry) => entry.community && entry.class === "person" && roleIn(snapshot, channel, entry.pubkey) === "absent")
    .sort((a, b) => Number(!a.name) - Number(!b.name) || (a.name ?? "").localeCompare(b.name ?? "") || a.pubkey.localeCompare(b.pubkey));
}

const CHARSET = "qpzry9x8gf2tvdw0s3jn54khce6mua7l";
const GENERATOR = [0x3b6a57b2, 0x26508e6d, 0x1ea119fa, 0x3d4233dd, 0x2a1462b3];

function polymod(values: number[]) {
  let check = 1;
  for (const value of values) {
    const top = check >>> 25;
    check = ((check & 0x1ffffff) << 5) ^ value;
    for (let bit = 0; bit < 5; bit++) if ((top >>> bit) & 1) check ^= GENERATOR[bit];
  }
  return check;
}

const hrpValues = (hrp: string) => [...[...hrp].map((c) => c.charCodeAt(0) >> 5), 0, ...[...hrp].map((c) => c.charCodeAt(0) & 31)];

function convertBits(data: number[], from: number, to: number, pad: boolean): number[] | null {
  let acc = 0;
  let bits = 0;
  const out: number[] = [];
  const max = (1 << to) - 1;
  const maxAcc = (1 << (from + to - 1)) - 1;
  for (const value of data) {
    if (value < 0 || value >> from) return null;
    acc = ((acc << from) | value) & maxAcc;
    bits += from;
    while (bits >= to) {
      bits -= to;
      out.push((acc >> bits) & max);
    }
  }
  if (pad) {
    if (bits) out.push((acc << (to - bits)) & max);
  } else if (bits >= from || ((acc << (to - bits)) & max)) {
    return null;
  }
  return out;
}

/** A pasted npub (NIP-19, checksum verified) or 64-character hex key, as lowercase hex; null otherwise. */
export function parsePublicKey(text: string): string | null {
  const value = text.trim().replace(/^nostr:/i, "");
  if (/^[0-9a-fA-F]{64}$/.test(value)) return value.toLowerCase();
  const lower = value.toLowerCase();
  if ((value !== lower && value !== value.toUpperCase()) || lower.length !== 63 || !lower.startsWith("npub1")) return null;
  const data = [...lower.slice(5)].map((c) => CHARSET.indexOf(c));
  if (data.some((d) => d < 0) || polymod([...hrpValues("npub"), ...data]) !== 1) return null;
  const bytes = convertBits(data.slice(0, -6), 5, 8, false);
  if (!bytes || bytes.length !== 32) return null;
  return bytes.map((b) => b.toString(16).padStart(2, "0")).join("");
}

/** The NIP-19 npub of a hex key. */
export function npub(hex: string) {
  const bytes = (hex.match(/../g) ?? []).map((pair) => parseInt(pair, 16));
  const data = convertBits(bytes, 8, 5, true) ?? [];
  const mod = polymod([...hrpValues("npub"), ...data, 0, 0, 0, 0, 0, 0]) ^ 1;
  const checksum = [0, 1, 2, 3, 4, 5].map((i) => (mod >> (5 * (5 - i))) & 31);
  return `npub1${[...data, ...checksum].map((d) => CHARSET[d]).join("")}`;
}

/**
 * Read-only: which shared agents in a channel only listed people can invoke.
 * Editing is in Ghost Kitchen Setup, by the agent's owner.
 */
export function allowlistNote(snapshot: ChannelMembersSnapshot, channel: string) {
  const lists = snapshot.channels.find(({ channel_id }) => channel_id === channel)?.agent_allowlists;
  if (!lists?.length) return "";
  return ` ${lists.length === 1 ? "One shared agent is" : `${lists.length} shared agents are`} restricted to listed people: ${lists
    .map(({ agent, people }) => `${personLabel(snapshot, agent)} (the owner and ${people.length} ${people.length === 1 ? "person" : "people"})`)
    .join(", ")}. The agent's owner changes this in Ghost Kitchen Setup.`;
}
