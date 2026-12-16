import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
import { channelId } from "./contracts";
import { canonicalChannelName, channelNameError, maxDescriptionChars } from "./new-workspace";

// One channel's name, description and archive state. The CLI reads and
// writes with the owner key, in one kind:9002 event confirmed by a re-read;
// these contracts carry only its validated JSON and fixed reason codes.
// Deleting a channel is deliberately not here.

export const channelSettings = z.object({
  channel_id: channelId,
  name: z.string().max(1024),
  description: z.string().max(4096).nullable(),
  type: z.string().max(64),
  visibility: z.enum(["private", "open"]),
  /** The relay's unique-name rule covers it: open, listed, stream or forum. */
  listed: z.boolean(),
  archived: z.boolean(),
  /** The owner's role there; null when the roster does not list them once. */
  role: z.enum(["owner", "admin", "member", "guest", "bot"]).nullable(),
  can_edit: z.boolean(),
});
export type ChannelSettings = z.infer<typeof channelSettings>;

/** What the owner asks for. A missing field stays as it is. */
export const channelSettingsRequest = z
  .object({
    name: z.string().max(1024).optional(),
    description: z.string().max(4 * maxDescriptionChars).optional(),
    archived: z.boolean().optional(),
  })
  .strict();
export type ChannelSettingsRequest = z.infer<typeof channelSettingsRequest>;

/** What a request changes against the relay's current settings; null fields stay. */
export const channelSettingsChanges = z.object({
  name: z.string().max(1024).nullable(),
  description: z.string().max(4096).nullable(),
  archived: z.boolean().nullable(),
});
export type ChannelSettingsChanges = z.infer<typeof channelSettingsChanges>;

export const channelSettingsReasons = [
  "invalid",
  "not_found",
  "ineligible",
  "not_allowed",
  "archived",
  "changed",
  "name_taken",
  "delegated",
  "admission",
  "bundle",
  "refused",
  "unavailable",
  "unconfirmed",
] as const;
export type ChannelSettingsReason = (typeof channelSettingsReasons)[number];

/**
 * The fixed reason for a CLI failure, from its markers. Relay and CLI text
 * never reaches the client.
 */
export function channelSettingsReason(stderr: string): ChannelSettingsReason {
  if (stderr.includes("relay_membership_required")) return "admission";
  if (stderr.includes("owner's direct signing key")) return "delegated";
  if (stderr.includes("unrecognized subcommand") || stderr.includes("unexpected argument")) return "bundle";
  for (const [marker, reason] of [
    ["invalid_channel_settings", "invalid"],
    ["channel_not_found", "not_found"],
    ["channel_ineligible", "ineligible"],
    ["channel_not_allowed", "not_allowed"],
    ["channel_archived", "archived"],
    ["channel_changed", "changed"],
    ["channel_name_taken", "name_taken"],
    ["channel_update_refused", "refused"],
    ["channel_update_unconfirmed", "unconfirmed"],
  ] as const)
    if (stderr.includes(marker)) return reason;
  return "unavailable";
}

/** Owner-facing wording for each reason; `channel` is a name or "this channel". */
export function channelSettingsMessage(reason: ChannelSettingsReason, channel: string): string {
  const text = reasonText(reason, channel);
  return text.charAt(0).toUpperCase() + text.slice(1);
}

function reasonText(reason: ChannelSettingsReason, channel: string): string {
  switch (reason) {
    case "invalid":
      return `The Ghost Kitchen CLI refused these settings for ${channel}: a name needs 1 to 255 characters and a description at most ${maxDescriptionChars}. Nothing was changed.`;
    case "not_found":
      return `${channel} no longer exists, or you can no longer read it. Nothing was changed.`;
    case "ineligible":
      return `${channel} is not a stream or forum channel, so its settings do not change here.`;
    case "not_allowed":
      return `Only an owner or admin of ${channel} can rename it, edit its description, or archive or unarchive it. Nothing was changed; ask one of them.`;
    case "archived":
      return `${channel} is archived. Unarchive it in the same change to rename it or edit its description. Nothing was changed.`;
    case "changed":
      return `Someone archived or unarchived ${channel} since it was read. Nothing was changed; review the current settings and try again.`;
    case "name_taken":
      return "An open channel with this name already exists in this Ghost Kitchen community. Choose another name. Nothing was changed.";
    case "delegated":
      return "Channel settings need this host's owner identity, not a delegated key.";
    case "admission":
      return "Ask the Ghost Kitchen operator to admit your owner public key, then check access again.";
    case "bundle":
      return "This Ghost Kitchen Setup bundle's CLI does not support channel settings. Install the matching bundle.";
    case "refused":
      return `The relay refused the change to ${channel}. Refresh and try again.`;
    case "unconfirmed":
      return `The relay accepted the change to ${channel}, but the re-read does not show it yet. Refresh to see what holds.`;
    case "unavailable":
      return `The change to ${channel} could not be completed or confirmed. Refresh to see what holds, then retry.`;
  }
}

/** Why the request cannot be sent as it is, or null. Mirrors the CLI's checks. */
export function channelSettingsRefusal(request: ChannelSettingsRequest): string | null {
  if (request.name !== undefined) {
    const error = channelNameError(request.name);
    if (error) return error;
  }
  if (request.description !== undefined && [...request.description.trim()].length > maxDescriptionChars)
    return `Use a description of at most ${maxDescriptionChars} characters.`;
  return null;
}

/** The changes a request makes against `current`, as the CLI computes them. */
export function channelSettingsChangesOf(current: ChannelSettings, request: ChannelSettingsRequest): ChannelSettingsChanges {
  const name = request.name === undefined ? null : canonicalChannelName(request.name);
  const description = request.description === undefined ? null : request.description.trim();
  return {
    name: name !== null && name !== current.name ? name : null,
    description: description !== null && description !== (current.description ?? "") ? description : null,
    archived: request.archived !== undefined && request.archived !== current.archived ? request.archived : null,
  };
}

export const noChannelSettingsChanges = (changes: ChannelSettingsChanges) =>
  changes.name === null && changes.description === null && changes.archived === null;

/** The outcome of the last apply for one channel on this target. */
export const channelSettingsResult = z.object({
  channel_id: channelId,
  ok: z.boolean(),
  reason: z.enum(channelSettingsReasons).nullable(),
  changes: channelSettingsChanges,
});
export type ChannelSettingsResult = z.infer<typeof channelSettingsResult>;

const target = z.object({ targetRevision: z.string(), channel: channelId });

export const channelSettingsRead = defineRpc({
  name: "setup.channel-settings.read",
  input: target,
  output: z.object({ settings: channelSettings, result: channelSettingsResult.nullable() }),
});

/** Check a change against the relay's rules and write nothing. */
export const channelSettingsCheck = defineRpc({
  name: "setup.channel-settings.check",
  input: target.extend({ request: channelSettingsRequest }),
  output: z.object({
    settings: channelSettings,
    changes: channelSettingsChanges,
    /** Whether another open channel has the new name; null when unknown. */
    taken: z.boolean().nullable(),
  }),
});

export const channelSettingsApply = defineRpc({
  name: "setup.channel-settings.apply",
  input: target.extend({ request: channelSettingsRequest }),
  output: z.object({ accepted: z.literal(true) }),
});
