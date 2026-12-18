import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
import { channelId, publicKey } from "./contracts";
import { maxChannelAgentChanges } from "./channel-agents";

const proposal = z.object({
  channel: channelId,
  name: z.string(),
  revision: z.string(),
  retry: z.boolean(),
  uncertain: z.boolean(),
  unconfirmed: z.array(publicKey).max(maxChannelAgentChanges).default([]),
  agents: z.array(z.object({ pubkey: publicKey, name: z.string() })).max(2000),
});
export type Proposal = z.infer<typeof proposal>;

export const invitedTeams = defineRpc({
  name: "setup.invited-teams",
  input: z.object({ targetRevision: z.string() }),
  output: z.array(proposal).max(32),
});

export const approveTeam = defineRpc({
  name: "setup.approve-team",
  input: z.object({
    targetRevision: z.string(), channel: channelId, revision: z.string(),
    agents: z.array(publicKey).max(maxChannelAgentChanges),
  }),
  output: z.object({ confirmed: z.number(), remaining: z.number(), uncertain: z.boolean() }),
});
