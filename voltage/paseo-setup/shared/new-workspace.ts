import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
import { channelAgentResult, maxChannelAgentChanges } from "./channel-agents";
import { channelId, publicKey } from "./contracts";
import { createRefusal, maxSourcesPerWorkspace } from "./workspaces";

// A new project in one reviewed apply: an owner channel (or an existing one),
// its workspace with the hosted daemon's gateway, and the agents in it. The
// CLI is the authority; these rules let Ghost Kitchen Setup refuse bad input before
// anything is written.

/** The relay's limits on a channel name and description, in characters. */
export const maxChannelNameChars = 255;
export const maxDescriptionChars = 1000;

/** The name the relay stores: no leading `#` or whitespace, no trailing whitespace. */
export function canonicalChannelName(name: string) {
  return name.replace(/^[#\s]+/u, "").replace(/\s+$/u, "");
}

/** Why the relay would refuse this channel name, or null. */
export function channelNameError(name: string): string | null {
  const canonical = canonicalChannelName(name);
  if (!canonical) return "Enter a channel name.";
  if ([...canonical].length > maxChannelNameChars) return `Use a channel name of at most ${maxChannelNameChars} characters.`;
  return null;
}

export const visibilities = [
  { id: "private", label: "Private" },
  { id: "open", label: "Open" },
] as const;
export type Visibility = (typeof visibilities)[number]["id"];

/** Who can see a channel, said where the owner chooses. */
export function visibilityNotice(visibility: Visibility, name: string) {
  const channel = canonicalChannelName(name) ? `#${canonicalChannelName(name)}` : "the channel";
  return visibility === "private"
    ? `Only members can find ${channel} and see its name, description, members and messages. Its members are you, your hosted daemon's gateway and the agents you add here.`
    : `Everyone in this Ghost Kitchen community can find ${channel} in the channel list and see its name, description, members and messages. No two open channels share a name, ignoring case.`;
}

export const ownerNotice =
  "Your owner key creates the channel, so you become its owner. Ghost Kitchen Setup does not rename, archive or delete channels; do that in Ghost Kitchen.";

const text = (max: number) => z.string().max(max).refine((value) => !value.includes("\0"));

const requestId = z.string().regex(/^[0-9a-f]{64}$/);

/** Most agents a hosted request may propose; the relay accepts as many on approval. */
export const maxRequestAgents = 64;
const agentChoice = z.array(publicKey).max(maxRequestAgents)
  .refine((agents) => new Set(agents).size === agents.length, "Each agent may appear once.");

/**
 * A hosted request. `agents` is the hosted form's explicit choice (possibly
 * empty); null or absent for a request from an older hosted daemon, whose
 * approval enrolls every eligible agent as before.
 */
export const workspaceRequest = z.object({ id: requestId, name: text(256), agents: agentChoice.nullable().optional() });
export const workspaceRequestInbox = z.object({
  requests: z.array(workspaceRequest).max(32),
  truncated: z.boolean(),
});

export const newWorkspacePlan = z.object({
  approval: z.object({
    id: requestId, person: publicKey.nullable(), gateway: publicKey,
    /** The approved agents, enforced by the relay; null or absent enrolls every eligible agent (older requests). */
    agents: agentChoice.nullable().optional(),
  }).optional(),
  channel: z.discriminatedUnion("mode", [
    z.object({
      mode: z.literal("new"),
      name: text(1024),
      visibility: z.enum(["private", "open"]),
      description: text(4096),
    }),
    z.object({ mode: z.literal("existing"), channel_id: channelId }),
  ]),
  workspace: z.object({
    name: text(1024),
    sources: z.array(z.string().max(256)).max(maxSourcesPerWorkspace),
  }),
  agents: z
    .array(z.object({ agent: publicKey, state: z.enum(["private", "shared"]) }))
    .max(maxChannelAgentChanges)
    .refine((agents) => new Set(agents.map(({ agent }) => agent)).size === agents.length, "Each agent may appear once."),
});
export type NewWorkspacePlan = z.infer<typeof newWorkspacePlan>;

/**
 * Why this plan cannot be applied, or null. `workspaces` is the owner's
 * current list; `channel` is the channel the workspace will use, or "" for
 * one not created yet.
 */
export function planRefusal(
  plan: NewWorkspacePlan,
  workspaces: readonly { slug: string; channel: string; sources?: readonly string[] }[],
  channel: string,
): string | null {
  if (plan.channel.mode === "new") {
    const name = channelNameError(plan.channel.name);
    if (name) return name;
    if ([...plan.channel.description.trim()].length > maxDescriptionChars)
      return `Use a channel description of at most ${maxDescriptionChars} characters.`;
  }
  return createRefusal({ name: plan.workspace.name, sources: plan.workspace.sources, channel }, workspaces);
}

export const stepNames = ["channel", "person", "workspace", "agents"] as const;
export type StepName = (typeof stepNames)[number];
const stepState = z.enum(["pending", "done", "failed"]);
export type StepState = z.infer<typeof stepState>;

/** A plan that has started to apply, kept until every step is confirmed. */
export const pendingWorkspace = z.object({
  /** Chosen before the first write and reused by every retry. */
  channel_id: channelId,
  plan: newWorkspacePlan,
  steps: z.object({ channel: stepState, person: stepState.optional(), workspace: stepState, agents: stepState }),
  /**
   * A create was sent and its outcome is not known to be a refusal. The
   * channel's settings then stay as sent until a retry confirms the channel.
   */
  channel_sent: z.boolean().default(false),
  /** Keep the signed project ID stable across an ambiguous approval result. */
  approval_created_at: z.number().int().positive().optional(),
  /** Reuse a channel confirmed when upgrading an older journal. Freeze the choice before sending. */
  approval_legacy_channel: z.boolean().optional(),
  /** Fixed words for each failed step. */
  errors: z.object({
    channel: z.string().max(1024).nullable(),
    person: z.string().max(1024).nullable().optional(),
    workspace: z.string().max(1024).nullable(),
    agents: z.string().max(1024).nullable(),
  }),
  /** What the confirming re-reads found. */
  created: z.object({
    channel: z.object({ name: z.string().max(1024), visibility: z.enum(["private", "open"]), created: z.boolean() }).nullable(),
    slug: z.string().max(64).nullable(),
    /** The approved agents the relay roster listed after approval; null when unknown or not chosen. */
    roster: z.object({ joined: z.array(publicKey).max(maxRequestAgents), not_joined: z.array(publicKey).max(maxRequestAgents) })
      .nullable().optional(),
  }),
  agent_results: z.array(channelAgentResult).max(maxChannelAgentChanges).nullable(),
});
export type PendingWorkspace = z.infer<typeof pendingWorkspace>;

/** Whether the channel's settings may still change: never once a create may have landed. */
export function channelEditable(pending: PendingWorkspace | null) {
  return !pending || (pending.steps.channel !== "done" && !pending.channel_sent);
}

const target = z.object({ targetRevision: z.string() });

export const newWorkspaceRead = defineRpc({
  name: "setup.new-workspace.read",
  input: target,
  output: z.object({
    /** The saved plan while any step is not confirmed done; progress while an apply runs. */
    pending: pendingWorkspace.nullable(),
    /** The last plan whose every step was confirmed, on this target. */
    completed: pendingWorkspace.nullable(),
  }),
});

export const newWorkspaceCheck = defineRpc({
  name: "setup.new-workspace.check",
  input: target.extend({ plan: newWorkspacePlan }),
  output: z.object({ refusal: z.string().max(1024).nullable() }),
});

export const newWorkspaceApply = defineRpc({
  name: "setup.new-workspace.apply",
  input: target.extend({ plan: newWorkspacePlan }),
  output: z.object({ accepted: z.literal(true) }),
});

export const newWorkspaceDiscard = defineRpc({
  name: "setup.new-workspace.discard",
  input: target,
  output: z.object({ message: z.string().max(1024) }),
});

export const workspaceRequests = defineRpc({
  name: "setup.workspace-requests.list",
  input: target,
  output: workspaceRequestInbox.extend({ pending: pendingWorkspace.nullable() }),
});

export const workspaceRequestReview = defineRpc({
  name: "setup.workspace-requests.review",
  input: target.extend({ id: requestId }),
  output: z.object({
    name: text(256),
    channel: channelId.nullable(),
    channelName: text(1024),
    allowNoTeammate: z.boolean(),
    people: z.array(z.object({ pubkey: publicKey, name: text(256).optional() })).max(5000),
    /**
     * The agents the hosted form chose, each with its name and whether it is
     * one of your agents now; null for an older request, whose approval
     * enrolls every eligible agent.
     */
    requested: z.array(z.object({ pubkey: publicKey, name: text(256), yours: z.boolean() })).max(maxRequestAgents).nullable().default(null),
    /** Your agents that the request did not choose, by name. */
    notRequested: z.array(text(256)).max(5000).default([]),
  }),
});

export const workspaceRequestApprove = defineRpc({
  name: "setup.workspace-requests.approve",
  input: target.extend({
    id: requestId, channel: channelId.nullable(), person: publicKey.nullable(),
    /** A subset of the request's agents; null exactly when the request chose none (an older request). */
    agents: agentChoice.nullable().default(null),
  }),
  output: z.object({ accepted: z.literal(true) }),
});
