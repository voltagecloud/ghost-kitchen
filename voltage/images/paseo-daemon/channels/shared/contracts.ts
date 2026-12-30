import { defineRpc, defineSubscription } from "@getpaseo/plugin";
import { z } from "zod";

const uuid = z.string().regex(/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i);

export const person = z.object({
  pubkey: z.string(),
  name: z.string(),
});

/**
 * An agent in a thread by the reader rule of shared/progress.mjs: an
 * attested participant with its NIP-OA owner (null when unverified). `state`
 * is a summary's state only from fresh evidence of a public owner; `private`
 * and `unknown` carry their reason and never count as working.
 */
export const threadAgent = z.object({
  pubkey: z.string(),
  name: z.string(),
  owner: person.nullable(),
  state: z.enum(["working", "waiting", "blocked", "needs-you", "stopped", "private", "unknown"]),
  reason: z.string(),
  /** `summary` when the state comes from a progress summary. */
  source: z.enum(["summary"]).nullable(),
  summaryId: z.string().regex(/^[a-f0-9]{64}$/).optional(),
  /** When the summary was posted, in seconds. */
  at: z.number().int().nullable(),
  /** The summary text: at most 280 characters, which is up to 560 UTF-16 units. */
  text: z.string().max(560),
});
export type ThreadAgent = z.infer<typeof threadAgent>;

const feedMarker = z.object({ epoch: z.string(), sequence: z.number().int() });

export const threadSummary = z.object({
  root: z.string(),
  messages: z.number().int(),
  people: z.array(z.string()),
  /** The root's author, or null when the root is older than the window. */
  starter: person.nullable(),
  viewerMentioned: z.boolean().optional(),
  participants: z.array(person),
  /** Whether the thread-mode bridge can load the thread: a kind 9 chat thread. */
  openable: z.boolean(),
  lastAt: z.number().int(),
  /** Stable revision across all event IDs observed at `lastAt` before `recentReplies` truncation. */
  lastAtRevision: z.string().max(64).nullable().optional(),
  /** When the root was posted, or null when it is older than the window. */
  startedAt: z.number().int().nullable().optional(),
  /** When the newest reply was posted, or null when no reply is in the window. */
  lastReplyAt: z.number().int().nullable().optional(),
  lastAuthor: z.string().nullable(),
  lastPreview: z.string(),
  rootPreview: z.string().optional(),
  /** The workspace slug the root names when the owner or the gateway signed it; null when it names none. */
  workspace: z.string().nullable().optional(),
  /** False while the root, older than the window, has not been read, so `workspace` is not known yet. */
  workspaceKnown: z.boolean().optional(),
  recentReplies: z.array(z.object({ id: z.string(), at: z.number().int(), author: person, preview: z.string() })).max(3).optional(),
  /** Roster preview plus any remaining askers in the 10 × 200 event window. */
  agents: z.array(threadAgent).max(2000).optional(),
  /** The whole roster, for the Board; absent on an older daemon. */
  agentFacts: z.object({
    /** False while an agent is unchecked or part of the thread was not read. */
    complete: z.boolean(),
    viewerOwnsAgent: z.boolean(),
    /** The newest summary the viewer may see, past the preview too; absent on an older daemon. */
    lastSummaryAt: z.number().int().nullable().optional(),
    allStopped: z.boolean(),
    /** The newest stopped summary, only when every agent stopped. */
    latest: threadAgent.nullable(),
    viewerBlocked: threadAgent.nullable(),
    active: threadAgent.nullable(),
  }).optional(),
  /** Agents of two or more owners participate. */
  meeting: z.boolean().optional(),
  /** Who paused the thread's agents: the newest human control is a stop. */
  pauseKnown: z.boolean().optional(),
  paused: person.nullable().optional(),
});

export const channelSummary = z.object({
  directory: z.string(),
  /** The workspace's slug: the value thread roots started in it carry. */
  slug: z.string().optional(),
  /** The workspace's absolute directory on the daemon host, as Paseo lists it. */
  path: z.string(),
  channel: z.string(),
  name: z.string(),
  people: z.array(z.string()),
  threads: z.array(threadSummary),
  /** Up to 32 threads quiet for longer than the window, from the last 7 days, newest first. */
  older: z.array(threadSummary).max(32).optional(),
  /** The read stopped at its page bound before it covered the window: older threads are not loaded. */
  truncated: z.boolean().optional(),
  /** Agents whose attestation the CLI has not checked yet; they show once it answers. */
  agentsPending: z.number().int().optional(),
  /** False when the viewer's own role cannot post here (a guest); absent when unknown. */
  canPost: z.boolean().optional(),
});

export const activitySnapshot = z.object({
  status: z.enum(["live", "stale"]),
  marker: feedMarker.optional(),
  refreshedAt: z.number().nullable(),
  error: z.string().nullable(),
  /**
   * The daemon owner's key: an agent whose owner this is waits on the
   * viewer. Null or absent (an older daemon) routes nothing to the inbox.
   */
  viewer: z.string().nullable().optional(),
  channels: z.array(channelSummary),
  /**
   * Whether the daemon has a linked-run grant source now. False means the app
   * makes no `thread.linked-runs` call and drops what it holds.
   */
  linkedRunSource: z.boolean().optional(),
});

export type ActivitySnapshot = z.infer<typeof activitySnapshot>;
export type ChannelSummary = z.infer<typeof channelSummary>;
export type ThreadSummary = z.infer<typeof threadSummary>;

/** Live activity of the owner's workspace channels over the last 24 hours, and their threads that went quiet. */
export const activity = defineSubscription({
  name: "channels.activity",
  input: z.object({}),
  event: activitySnapshot,
});

/**
 * Open a channel thread as a session on the `buzz-threads` provider, in the
 * workspace bound to `channel`. A thread that already has a session returns
 * it (`imported: false`). Failures reject with a readable message.
 */
export const threadOpen = defineRpc({
  name: "thread.open",
  input: z.object({
    channel: uuid,
    root: z.string().regex(/^[0-9a-f]{64}$/),
    worker: z.boolean().optional(),
    /** The directory of the workspace the request came from; used when the root names no workspace. */
    directory: z.string().max(128).optional(),
  }),
  output: z.object({
    agentId: z.string(),
    imported: z.boolean(),
  }),
});

/** Revalidate a handoff against the daemon's current provider and parent. */
export const workerOpen = defineRpc({
  name: "worker.open",
  input: z.object({
    parentId: z.string().min(1).max(128),
    childId: z.string().min(1).max(128),
    expected: threadOpen.input.pick({ channel: true, root: true }).optional(),
  }),
  output: z.object({ agentId: z.string() }),
});

export const channelMember = z.object({
  pubkey: z.string(),
  /** The name `@Name` matches; null when the profile has none. */
  name: z.string().nullable(),
  role: z.string(),
});

export type ChannelMember = z.infer<typeof channelMember>;

/** The channel's members, for mentions with the bridge's exactly-one-member rule. */
export const channelMembers = defineRpc({
  name: "channel.members",
  input: z.object({ channel: uuid, fresh: z.boolean().optional() }),
  output: z.object({ members: z.array(channelMember) }),
});

/** Current viewer only. No profile enrichment or mention roster limit. */
export const channelViewerRole = defineRpc({
  name: "channel.role",
  input: z.object({ channel: uuid }),
  output: z.object({ role: z.string().nullable() }),
});

export const workerMentionRole = defineRpc({
  name: "channel.worker-mention-role",
  input: channelViewerRole.input.extend({
    agentId: z.string().min(1).max(256), provider: z.string().min(1).max(256), root: threadOpen.input.shape.root,
  }),
  output: channelViewerRole.output,
});

export const inboxItem = z.object({
  type: z.literal("thread"),
  channel: z.string().uuid(),
  root_id: z.string().regex(/^[0-9a-f]{64}$/),
  latest_event_id: z.string().regex(/^[0-9a-f]{64}$/),
  latest_event_time: z.number().int().nonnegative(),
  mentioning_author: z.string().regex(/^[0-9a-f]{64}$/),
  mentioned_key: z.string().regex(/^[0-9a-f]{64}$/),
  preview: z.string().max(8192),
  unread: z.boolean(),
  owner_mention: z.object({
    event_id: z.string().regex(/^[0-9a-f]{64}$/),
    event_time: z.number().int().nonnegative(),
    author: z.string().regex(/^[0-9a-f]{64}$/),
    preview: z.string().max(8192),
    unread: z.boolean(),
  }).optional(),
});
export type InboxItem = z.infer<typeof inboxItem>;
export const inboxItems = defineSubscription({
  name: "inbox.items",
  input: z.object({}),
  event: z.object({ status: z.enum(["live", "stale"]), error: z.string().nullable(), supported: z.boolean().nullable(), items: z.array(inboxItem).max(100) }),
});
export type InboxSnapshot = z.infer<typeof inboxItems.event>;
export const inboxMarkRead = defineRpc({
  name: "inbox.mark-read",
  input: z.object({ root: z.string().regex(/^[0-9a-f]{64}$/) }),
  output: z.object({ ok: z.literal(true) }),
});

const inboxThread = z.object({ channel: z.string().uuid(), root: z.string().regex(/^[0-9a-f]{64}$/) });
export const inboxAssist = defineRpc({
  name: "inbox.assist", input: inboxThread, output: z.object({ agentId: z.string().uuid() }),
});

/**
 * The verified speaker of one Buzz post in a `buzz-threads` session. The
 * server answers only for an event in that session's thread, from the signed
 * event (`buzz paseo speakers`); it never reads the post's `[Name]` text.
 * `role` is `agent` for a key with a valid owner attestation, `you` for the
 * owner or this daemon's gateway, else `person`. `name` is null when the
 * author has no profile name. Failures reject with a readable message.
 */
export const threadSpeaker = defineRpc({
  name: "thread.speaker",
  input: z.object({ agentId: z.string().min(1).max(128), event: z.string().regex(/^[0-9a-f]{64}$/) }),
  output: z.object({
    author: z.string(),
    name: z.string().nullable(),
    role: z.enum(["person", "agent", "you"]),
    content: z.string(),
  }),
});

/**
 * Whether a personal assistant chat is shared with its workspace channel.
 * `available` is false where there is no channel to share with. `people` can
 * direct the assistant from the thread; `others` counts replies that did not.
 */
export const chatShareState = defineRpc({
  name: "chat.share-state",
  input: z.object({ agentId: z.string().min(1).max(128) }),
  output: z.object({
    available: z.boolean(),
    workspace: z.string().nullable(),
    shared: z.boolean(),
    channel: z.string().nullable(),
    root: z.string().nullable(),
    waiting: z.number().int().nonnegative(),
    others: z.number().int().nonnegative(),
    held: z.boolean(),
    people: z.array(z.string()),
  }),
});

/** Share a chat from now on, continue a waiting one, or make it private again. */
export const chatShare = defineRpc({
  name: "chat.share",
  input: chatShareState.input.extend({ shared: z.boolean() }),
  output: chatShareState.output,
});

/** Whether a new chat in a project can start out shared. The keys it is chosen with are in share-new.mjs. */
export const chatShareOffer = defineRpc({
  name: "chat.share-offer",
  input: z.object({ projectId: z.string().min(1).max(512), provider: z.string().min(1).max(128) }),
  output: z.object({ available: z.boolean(), workspace: z.string().nullable(), channel: z.string().nullable(), people: z.array(z.string()) }),
});

/** Pause all agents or Resume in a thread: a gateway-signed thread control. */
export const threadControl = defineRpc({
  name: "thread.control",
  input: z.object({
    channel: uuid,
    root: z.string().regex(/^[0-9a-f]{64}$/),
    action: z.enum(["stop", "resume"]),
  }),
  output: z.object({ accepted: z.literal(true), marker: feedMarker, action: z.enum(["stop", "resume"]) }),
});

/**
 * The state of one thread that the activity snapshot does not hold, such as
 * one quiet for more than 7 days, read on its own. `available: false` comes
 * with the reason; it is never a guessed state. `readAt` is in milliseconds.
 */
export const threadState = defineRpc({
  name: "thread.state",
  input: z.object({ channel: uuid, root: z.string().regex(/^[0-9a-f]{64}$/) }),
  output: z.object({
    available: z.boolean(),
    marker: feedMarker,
    readAt: z.number(),
    reason: z.string().optional(),
    thread: threadSummary.optional(),
  }),
});

export const requestWorkspace = defineRpc({
  name: "channels.workspace.request",
  /**
   * `agents` is the explicit choice the owner reviews; an empty list proposes
   * none. A client from before agent choice omits it and sends the older
   * request, whose approval enrolls every eligible agent.
   */
  input: z.object({ name: z.string().trim().min(1).max(128), agents: z.array(z.string().regex(/^[0-9a-f]{64}$/)).max(64).optional() }),
  output: z.object({ accepted: z.literal(true) }),
});

/** Current signed-in owner's routing roots, including shared channels. */
export const workspaceViewerRole = defineRpc({
  name: "channels.workspace.viewer-role",
  input: z.object({ channel: uuid }),
  output: z.object({ role: z.enum(["owner", "admin", "member", "guest", "bot"]).nullable() }),
});

export const discoverWorkspaces = defineRpc({
  name: "channels.workspace.discover",
  input: z.object({}),
  output: z.array(z.object({
    channel: z.string().uuid(), name: z.string(), directory: z.string(), guest: z.boolean(),
  })).max(64),
});

/**
 * What the owner's grant lets this daemon do for a new workspace: create it
 * directly, and add teammates (Manage channel members).
 */
export const workspaceAccess = defineRpc({
  name: "channels.workspace.access",
  input: z.object({}),
  output: z.object({ create: z.boolean(), members: z.boolean().default(false) }),
});

const hexKey = z.string().regex(/^[0-9a-f]{64}$/);
/** Most agents and teammates one new workspace may name. */
export const maxWorkspaceAgents = 64;
export const maxWorkspaceTeammates = 32;
const named = z.object({ pubkey: hexKey, name: z.string().max(256) });

/**
 * Who a new workspace can include: the owner's agents (the same inventory as
 * Agents in channels), and the community's people when the grant holds
 * Manage channel members (`people` is null without it). Each list carries
 * fixed failure wording instead of a silently empty list.
 */
export const workspaceTeam = defineRpc({
  name: "channels.workspace.team",
  input: z.object({}),
  output: z.object({
    agents: z.array(named).max(maxWorkspaceAgents * 2),
    agentsError: z.string().max(512).nullable(),
    people: z.array(named).max(5000).nullable(),
    peopleError: z.string().max(512).nullable(),
  }),
});

/**
 * Create a private channel and its workspace under the owner's grant, with
 * only the chosen agents, then add the chosen teammates. The client keeps
 * `request`, `createdAt` and both lists across retries, so the relay returns
 * the committed result instead of creating a second channel, and a teammate
 * already added stays added.
 */
export const createWorkspace = defineRpc({
  name: "channels.workspace.create",
  input: z.object({
    name: z.string().trim().min(1).max(128),
    request: z.uuid(),
    createdAt: z.number().int().positive(),
    agents: z.array(hexKey).max(maxWorkspaceAgents),
    teammates: z.array(hexKey).max(maxWorkspaceTeammates),
  }),
  output: z.union([z.object({
    accepted: z.literal(true),
    directory: z.string().min(1).max(64),
    /** Agents the channel roster lists after the create; null when it could not be read. */
    joined: z.array(hexKey).max(maxWorkspaceAgents).nullable(),
    /** Each teammate's add: ok, or fixed wording for why it did not complete. */
    teammates: z.array(z.object({ pubkey: hexKey, ok: z.boolean(), message: z.string().max(512).nullable() }))
      .max(maxWorkspaceTeammates),
  }),
  /** The relay refused outright: nothing was created, so the choices may change. */
  z.object({ accepted: z.literal(false), refused: z.string().max(512) })]),
});

/**
 * Add teammates to a workspace this form already created, without resending
 * the create: the result screen's Retry for teammates that were not added.
 */
export const workspaceAddTeammates = defineRpc({
  name: "channels.workspace.add-teammates",
  input: z.object({ channel: z.uuid(), teammates: z.array(hexKey).min(1).max(maxWorkspaceTeammates) }),
  output: z.object({
    teammates: z.array(z.object({ pubkey: hexKey, ok: z.boolean(), message: z.string().max(512).nullable() }))
      .max(maxWorkspaceTeammates),
  }),
});

const peopleGateway = z.object({
  pubkey: z.string(), name: z.string(), role: z.string(), live: z.boolean(), bound: z.boolean(),
  /** Set when the gateway's person is gone from the channel or a guest. */
  flag: z.enum(["person_gone", "person_restricted"]).nullable(),
});

/**
 * The roster of a workspace's channel with each person's gateways under
 * them. `canEdit` is true for an owner or admin; everyone else reads.
 */
export const workspacePeople = defineRpc({
  name: "channels.workspace.people",
  input: z.object({ channel: uuid }),
  output: z.object({
    channel: z.object({ id: z.string(), name: z.string().nullable(), archived: z.boolean(), private: z.boolean() }),
    role: z.string().nullable(),
    canEdit: z.boolean(),
    canGuest: z.boolean(),
    people: z.array(z.object({
      pubkey: z.string(), name: z.string(), role: z.string(), self: z.boolean(), editable: z.boolean(),
      gateways: z.array(peopleGateway),
    })),
    others: z.array(z.object({ pubkey: z.string(), name: z.string(), role: z.string() })),
    strays: z.array(peopleGateway),
    community: z.array(z.object({ pubkey: z.string(), name: z.string() })).nullable(),
    warnings: z.array(z.string()),
  }),
});

/** Add, remove or change the role of people in the workspace's channel; gateways follow. */
export const workspacePeopleSet = defineRpc({
  name: "channels.workspace.people.set",
  input: z.object({
    channel: uuid,
    changes: z.array(z.object({ pubkey: z.string().regex(/^[0-9a-f]{64}$/), role: z.enum(["absent", "member", "admin", "guest"]) })).min(1).max(20),
  }),
  output: z.object({
    results: z.array(z.object({
      pubkey: z.string().optional(), ok: z.boolean(), reason: z.string().nullable(), message: z.string().nullable(),
      gateways: z.array(z.object({ pubkey: z.string(), reason: z.string(), message: z.string() })),
    })),
  }),
});

const intakeRoute = z.object({ channel: uuid, root: hexKey });
const destination = { repository: z.string().optional(), branch: z.string().optional() };
export const lificDraft = defineRpc({
  name: "lific.intake.draft",
  input: intakeRoute,
  output: z.object({ title: z.string(), text: z.string(), refs: z.array(z.string()), ...destination }),
});

export const lificFixture = defineRpc({
  name: "lific.intake.fixture",
  input: intakeRoute,
  output: z.object({ available: z.boolean() }),
});

export const lificAccess = defineRpc({
  name: "lific.intake.access",
  input: intakeRoute,
  output: z.object({ enabled: z.boolean(), project: z.string().nullable(), canCreate: z.boolean(), ...destination }),
});

export const lificIntake = defineRpc({
  name: "lific.intake.apply",
  input: intakeRoute.extend({
    action: z.enum(["create-issue", "create-plan", "link", "sync"]),
    request: z.string().max(80),
    title: z.string().max(240).optional(),
    ref: z.string().max(64).optional(),
    text: z.string().max(4000).optional(),
    category: z.enum(["decision", "progress", "pr"]).optional(),
    pr: z.string().max(512).optional(),
  }),
  output: z.object({ id: z.number().int().positive(), project: z.string(), identifier: z.string(), url: z.string().url(), status: z.string().optional(), eventId: hexKey }).or(z.object({ invalidReference: z.literal(true) })),
});

/** A relay-only handoff has no child session until the developer opens it. */
export const workerChat = z.object({
  channel: uuid,
  root: z.string().regex(/^[0-9a-f]{64}$/),
  title: z.string().trim().min(1).max(120).regex(/^(?!.*(?:buzz:\/\/|[a-f0-9]{64}|[a-f0-9-]{36})).+$/i),
});
export const WORKER_CHAT = "buzz-worker-chat";

export const preview = defineRpc({
  name: "inbox.preview",
  input: z.object({
    agentId: uuid, run_id: uuid, attempt: z.number().int().positive(),
    item_id: z.string().regex(/^[A-Za-z0-9_-]{1,96}$/), revision: z.number().int().positive(),
  }),
  output: z.object({
    author: uuid, caption: z.string(), question: z.string(), answered: z.boolean(),
    expires: z.number(), kind: z.enum(["pair", "report"]), content: z.array(z.string()).min(1).max(2),
  }),
});

export const orderUpExpediterDriveCounts = z.object({
  driving: z.number().int().nonnegative(),
  waitingExternal: z.number().int().nonnegative(),
  needsOwner: z.number().int().nonnegative(),
  done: z.number().int().nonnegative(),
  parked: z.number().int().nonnegative(),
});

export const orderUpExpediterSummary = z.object({
  mode: z.enum(["shadow", "active", "off"]),
  corrupt: z.boolean(),
  driveCounts: orderUpExpediterDriveCounts.nullable(),
  pendingProposalsCount: z.number().int().nonnegative(),
});

export const catchupStateSnapshot = z.object({
  checked: z.record(z.string().max(180), z.number().int().nonnegative()),
  watermarks: z.record(z.string().max(180), z.string().max(160)).default({}),
  updatedAt: z.number().int().nonnegative(),
  orderUp: z.object({
    reachable: z.boolean(),
    webUrl: z.string().nullable(),
    summary: z.object({
      needsYouCount: z.number().int().nonnegative(),
      hostAlias: z.string().nullable(),
      fleetEnabled: z.boolean(),
      expediter: orderUpExpediterSummary.nullable().optional(),
    }).nullable(),
  }).nullable(),
});
export type CatchupStateSnapshot = z.infer<typeof catchupStateSnapshot>;

export const catchupState = defineRpc({
  name: "channels.catchup.state",
  input: z.object({}),
  output: catchupStateSnapshot,
});

export const catchupCheck = defineRpc({
  name: "channels.catchup.check",
  input: z.object({
    channel: uuid,
    root: hexKey,
    checkedAtMs: z.number().int().nonnegative().optional(),
    watermarkId: z.string().max(160).nullable().optional(),
  }),
  output: z.object({
    key: z.string(),
    checkedAtMs: z.number().int().nonnegative(),
    watermarkId: z.string().max(160).nullable(),
  }),
});

export const catchupUncheck = defineRpc({
  name: "channels.catchup.uncheck",
  input: z.object({
    channel: uuid,
    root: hexKey,
  }),
  output: z.object({
    key: z.string(),
  }),
});

const eventKey = z.string().regex(/^[0-9a-f]{64}$/);
const runRoute = z.object({
  parentId: z.string().min(1).max(128), channel: uuid, root: eventKey,
  generation: z.number().int().nonnegative().safe(),
});
const runIdentity = z.object({
  handoffId: eventKey, runId: uuid, revision: z.number().int().positive().safe(),
});

/** Replace the complete read on refresh. Null revokes every prior binding. */
export const linkedRuns = defineRpc({
  name: "thread.linked-runs",
  input: runRoute,
  output: runRoute.extend({
    viewer: eventKey, epoch: z.string().min(1),
    bindings: z.array(runIdentity.extend({
      childId: z.string(), attempt: z.number().int().positive().safe(), openOrigin: z.string().optional(),
      decisionId: z.string().optional(),
      // Review evidence for the run's pull request. Null or absent never implies that a review is owed.
      prUrl: z.string().nullable().optional(), review: z.object({
        state: z.enum(["open", "closed"]), merged: z.boolean(), assignee: eventKey,
        action: z.enum(["review", "merge"]), head: z.string(), requestId: z.string(),
      }).nullable().optional(),
    })),
    snapshots: z.array(runIdentity.extend({
      version: z.literal(1), channel: uuid, root: eventKey,
      state: z.enum(["pending", "running", "waiting", "succeeded", "failed", "cancelled"]),
      goal: z.string(), step: z.string(), updatedAt: z.string(),
      // Viewer-specific: a decision only for its assignee, while waiting.
      blocker: z.string().nullable(), outcome: z.string().nullable(),
      decision: z.object({ id: z.string(), assignee: eventKey, question: z.string().optional() }).nullable(),
      allowedActions: z.array(z.enum(["status", "open"])), runLink: z.string().nullable(),
    })),
  }).nullable(),
});
