import { createHash } from "node:crypto";
import { type ChannelMembersSnapshot, type ChannelView } from "../shared/channel-members";
import { canonicalChannelName } from "../shared/new-workspace";
import { deriveSlug } from "../shared/workspaces";

const privacyError = "This channel must be private, active, owned by you, and have the same people as the approval.";

export function requestChannelName(name: string) {
  const slug = deriveSlug(name);
  if (!slug) throw new Error("Use a workspace name with at least one letter or digit.");
  return slug;
}

/** Stable across retried approvals and multiple copies of the enrolled owner key. */
export function requestedChannelId(owner: string, workspaceName: string) {
  const bytes = createHash("sha256").update(`buzz-paseo-private-workspace-v1:${owner}:${requestChannelName(workspaceName)}`).digest();
  bytes[6] = (bytes[6] & 0x0f) | 0x80;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  const hex = bytes.subarray(0, 16).toString("hex");
  return [hex.slice(0, 8), hex.slice(8, 12), hex.slice(12, 16), hex.slice(16, 20), hex.slice(20)].join("-");
}

function peopleForRequest(snapshot: ChannelMembersSnapshot) {
  if (!snapshot.community_known) throw new Error("Ghost Kitchen could not verify the community member list. Retry.");
  return snapshot.identities.filter((identity) => identity.class === "person" && identity.community);
}

function outsideRoster(channel: ChannelView, snapshot: ChannelMembersSnapshot, gateway: string) {
  if (channel.archived || !channel.private || channel.role !== "owner" ||
      !["stream", "forum"].includes(channel.type) || !channel.members) {
    throw new Error(privacyError);
  }
  const agents = new Set(snapshot.identities.filter(({ class: kind }) =>
    kind === "own_agent" || kind === "agent").map(({ pubkey }) => pubkey));
  return channel.members.filter(({ pubkey }) => pubkey !== snapshot.owner && pubkey !== gateway && !agents.has(pubkey));
}

/** Match by name only within the owner's visible channels. A broad or ambiguous match requires a different name. */
export function reviewRequestChannel(snapshot: ChannelMembersSnapshot, name: string, gateway: string) {
  const wanted = requestChannelName(name);
  const displayName = canonicalChannelName(name).toLowerCase();
  const matches = snapshot.channels.filter((channel) => {
    const candidate = canonicalChannelName(channel.name).toLowerCase();
    return candidate === wanted || candidate === displayName;
  });
  if (matches.length > 1) throw new Error("Several channels have this name. Use a different workspace name.");
  const channel = matches[0];
  const people = peopleForRequest(snapshot);
  if (!channel) return { name, channel: null, channelName: wanted, allowNoTeammate: true, people };
  const others = outsideRoster(channel, snapshot, gateway);
  const allowed = people.filter(({ pubkey }) => pubkey === others[0]?.pubkey);
  if (others.length > 1 || (others.length === 1 && !allowed.length)) throw new Error(privacyError);
  return { name, channel: channel.channel_id, channelName: channel.name, allowNoTeammate: !others.length, people: allowed };
}
