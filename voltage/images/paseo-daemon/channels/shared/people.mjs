// The workspace People panel's model: one channel's roster from the CLI's
// `channel-members show`, each person's gateways under them, and the fixed
// wording for every reason the CLI reports. Pure, so node tests cover it.

const HEX = /^[0-9a-f]{64}$/;
const ELEVATED = new Set(["owner", "admin"]);
/** Roles the panel offers, in menu order. */
export const ROLES = ["member", "admin", "guest"];

/** The reason shown when a hosted daemon is asked to assign guest. */
export const GUEST_FROM_SETUP = "Assign guests from Ghost Kitchen Setup";

const REASONS = {
  state_unknown: "The channel's members could not be read. Refresh and retry.",
  ineligible_channel: "This channel is not available to this daemon.",
  channel_archived: "The channel is archived, so its members cannot change.",
  own_key: "You cannot remove, promote or demote yourself here.",
  not_a_person: "Only people can be changed here, not agents, gateways or bots.",
  owner_role: "Ownership does not change here.",
  last_owner: "The channel's only owner cannot be removed.",
  community_unknown: "The community's member list could not be read, so nobody can be added now.",
  not_community_member: "They are not a member of this Buzz community. Ask the relay operator to admit them.",
  add_as_member: "A new person joins as a member. Promote them after they join.",
  not_allowed: "The relay does not let you make this change.",
  permission_missing: "Your owner's grant does not include this permission. Change it on your personal host in Ghost Kitchen Setup.",
  demote_first: "Demote this admin to member first, then remove them.",
  no_delegation: "Your owner's grant to this daemon is not active. Renew it on your personal host.",
  guest_from_setup: GUEST_FROM_SETUP,
  person_refuses_additions: "Their own channel-add setting refuses additions by other people.",
  relay_refused: "The relay refused this change.",
  unavailable: "Buzz could not reach the relay. Retry.",
  unconfirmed: "Buzz could not confirm this change. Retry: what already changed stays changed.",
  // Gateway statuses from an invite.
  no_live_grant: "No live gateway grant.",
  unbound: "The gateway's own profile does not name this person.",
  expired: "The gateway grant expired.",
  revoked: "The gateway grant was revoked.",
  policy: "Channel policy refused the gateway.",
};

/** Fixed wording for a reason code; unknown codes never show relay text. */
export function reasonText(reason) {
  return REASONS[reason] ?? "Buzz could not apply this change.";
}

const shortKey = (pubkey) => `${pubkey.slice(0, 8)}…`;
const label = (name, pubkey) => (typeof name === "string" && name.trim() ? name.trim().slice(0, 128) : shortKey(pubkey));

/**
 * The roster of `channel` from a parsed `channel-members show`, or null when
 * the owner cannot see it. `canEdit` is true for an owner or admin of an
 * unarchived channel; `canGuest` only when the acting key is the owner's own
 * (a delegated gateway has no guest path) and the relay advertises
 * `buzz-gateway-owner-role` (`guest_assignment`).
 */
export function peopleView(snapshot, channel) {
  const entry = Array.isArray(snapshot?.channels)
    ? snapshot.channels.find((item) => String(item?.channel_id).toLowerCase() === String(channel).toLowerCase())
    : undefined;
  if (!entry || !Array.isArray(entry.members)) return null;
  const identities = new Map((Array.isArray(snapshot.identities) ? snapshot.identities : []).map((item) => [item?.pubkey, item]));
  const rows = entry.members.filter((member) => HEX.test(member?.pubkey) && typeof member.role === "string");
  const rosterRole = new Map(rows.map((member) => [member.pubkey, member.role]));
  const canEdit = ELEVATED.has(entry.role) && entry.archived !== true;
  // Guest needs the owner's own key and a relay that enforces the owner's role
  // on gateway posts (`guest_assignment`); otherwise a guest's gateway could post.
  const canGuest = snapshot.acting_as === "owner" && snapshot.guest_assignment === true;
  const gatewaysOf = new Map();
  const others = [];
  const strays = [];
  const people = [];
  for (const member of rows) {
    const identity = identities.get(member.pubkey) ?? {};
    const gateway = identity.class === "gateway" || identity.class === "own_gateway";
    if (gateway) {
      const person = identity.owner;
      const personRole = person ? rosterRole.get(person) : undefined;
      // Gone: its person is not in the channel. Restricted: its person is a
      // guest, but the gateway still posts.
      const flag = !personRole ? "person_gone" : personRole === "guest" && member.role !== "guest" ? "person_restricted" : null;
      const row = { pubkey: member.pubkey, name: label(identity.name, member.pubkey), role: member.role,
        live: identity.live === true, bound: identity.bound === true, flag };
      if (personRole) {
        gatewaysOf.set(person, [...(gatewaysOf.get(person) ?? []), row]);
      } else {
        strays.push(row);
      }
      continue;
    }
    if (identity.class === "person" || identity.class === "owner" || (!identity.class && member.role !== "bot")) {
      people.push({ pubkey: member.pubkey, name: label(identity.name, member.pubkey), role: member.role,
        self: member.pubkey === snapshot.owner || identity.class === "owner" });
    } else {
      others.push({ pubkey: member.pubkey, name: label(identity.name, member.pubkey), role: member.role });
    }
  }
  const order = { owner: 0, admin: 1, member: 2, guest: 3 };
  people.sort((a, b) => (order[a.role] ?? 4) - (order[b.role] ?? 4) || a.name.localeCompare(b.name) || a.pubkey.localeCompare(b.pubkey));
  const community = Array.isArray(snapshot.identities) && snapshot.community_known === true
    ? snapshot.identities
      .filter((item) => item?.class === "person" && item.community === true && HEX.test(item.pubkey) && !rosterRole.has(item.pubkey))
      .slice(0, 5000).map((item) => ({ pubkey: item.pubkey, name: label(item.name, item.pubkey) }))
      .sort((a, b) => a.name.localeCompare(b.name) || a.pubkey.localeCompare(b.pubkey))
    : null;
  return {
    channel: { id: entry.channel_id, name: entry.name, archived: entry.archived === true, private: entry.private === true },
    role: entry.role, canEdit, canGuest,
    people: people.map((person) => {
      const mine = gatewaysOf.get(person.pubkey) ?? [];
      return { ...person, gateways: mine,
        // Nobody changes themselves, an owner, or a non-person here.
        editable: canEdit && !person.self && person.role !== "owner" && person.role !== "bot" };
    }),
    others, strays, community,
    warnings: Array.isArray(snapshot.warnings) ? snapshot.warnings.filter((text) => typeof text === "string").slice(0, 8) : [],
  };
}

/** A read-only view from a plain member list, for a reader the owner key cannot act as. */
export function readOnlyView(channel, members) {
  const order = { owner: 0, admin: 1, member: 2, guest: 3 };
  return {
    channel: { id: channel, name: null, archived: false, private: false },
    role: null, canEdit: false, canGuest: false,
    people: members.map((m) => ({ pubkey: m.pubkey, name: label(m.name, m.pubkey), role: m.role, self: false, gateways: [], editable: false }))
      .sort((a, b) => (order[a.role] ?? 4) - (order[b.role] ?? 4) || a.name.localeCompare(b.name) || a.pubkey.localeCompare(b.pubkey)),
    others: [], strays: [], community: null, warnings: [],
  };
}

/** One applied change as the panel shows it: ok, or the fixed reason, and each gateway that did not follow. */
export function changeResult(result) {
  const gateways = (Array.isArray(result?.gateways) ? result.gateways : [])
    .filter((row) => HEX.test(row?.pubkey ?? "") && row.ok === false)
    .map((row) => ({ pubkey: row.pubkey, reason: String(row.status), message: reasonText(row.status) }));
  const ok = result?.ok === true;
  const reason = ok ? null : typeof result?.reason === "string" ? result.reason : "unconfirmed";
  return { pubkey: result?.pubkey, ok, reason, message: ok ? null : reasonText(reason), gateways };
}
