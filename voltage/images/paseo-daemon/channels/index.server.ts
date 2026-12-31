import { readPreview } from "./server/previews.mjs";
import { preview } from "./shared/contracts";
import { registerWorkspaceRoster } from "./server/workspace-roster.mjs";
import { discover, viewerRole } from "./server/discovery.mjs";
import { discoverWorkspaces, workspaceViewerRole } from "./shared/contracts";
import { registerWorkerChat, registerChatNavigation } from "./server/worker-chat";
import type { PluginServerContext } from "@getpaseo/plugin/server";
// runAcpProvider is exported from server/acp, not from server (0.19 to 0.21).
import { runAcpProvider } from "@getpaseo/plugin/server/acp";
import { activity, channelMembers, channelViewerRole, linkedRuns, threadSpeaker, threadState } from "./shared/contracts";
// A plain module keeps the server logic testable with node.
import { createActivity, createWorkspaceList, run } from "./server/activity.mjs";
import { createThreads } from "./server/threads.mjs";
import { createThreadWatch } from "./server/thread-watch.mjs";
import path from "node:path";
import { createLinkedRuns } from "./server/linked-runs.mjs";
import { createLinkedDecisions } from "./server/linked-decisions.mjs";
import { freshness } from "./shared/thread-status.mjs";
import { createSpeakers } from "./server/speakers.mjs";
import { inboxItems, inboxMarkRead, inboxAssist } from "./shared/contracts";
import { createInbox } from "./server/inbox.mjs";
import { registerHandoffs } from "./server/handoffs.mjs";
import { createInboxActions } from "./server/inbox-actions.mjs";
import { requestWorkspace, workspaceAccess, workspaceTeam, createWorkspace, workspaceAddTeammates } from "./shared/contracts";
import { accessFrom, addTeammates, createTeamWorkspace, readTeam, requestArgs, validWorkspaceName } from "./server/workspace-create.mjs";
import { threadControl, workspacePeople, workspacePeopleSet } from "./shared/contracts";
import { createPeople } from "./server/people.mjs";
import { registerThreadsProvider } from "./server/provider.mjs";
import { createThreadControl } from "./server/thread-control.mjs";
import { lificAccess, lificDraft, lificFixture, lificIntake } from "./shared/contracts";
import { createLificIntake, intakeConfig } from "./server/lific-intake.mjs";
import { createDelegatedWatch } from "./server/delegated-watch.mjs";
import { createSwarmWatch } from "./server/swarm-watch.mjs";
import { chatShare, chatShareOffer, chatShareState, catchupCheck, catchupState, catchupUncheck } from "./shared/contracts";
import { createSharedChats, parsePeople } from "./server/shared-chats.mjs";
import { createCatchupStore } from "./server/catchup.mjs";

const log = (message = "") => console.error(`buzz-channels: ${message}`);

// A hoisted declaration: the host copies CommonJS exports before later statements run.
export default function contribute(server: PluginServerContext) {
  const owner = process.env.BUZZ_PASEO_OWNER ?? "";
  if (!owner) {
    log("BUZZ_PASEO_OWNER is unset; channel activity disabled");
    return () => {};
  }
  registerThreadsProvider(server, { runAcpProvider }, owner, log);
  const requests = new AbortController();
  const config = intakeConfig();
  const intake = createLificIntake({ config, signal: requests.signal });
  server.handle(lificFixture, async ({ channel }) => ({ available: config?.channel === channel }));
  server.handle(lificAccess, (input) => intake.access(input));
  server.handle(lificDraft, (input) => intake.draft(input));
  server.handle(lificIntake, (input) => intake.submit(input));
  let sending = false;
  let lastSent = 0;
  server.handle(requestWorkspace, async ({ name, agents }) => {
    if (sending || Date.now() - lastSent < 5_000) throw new Error("Wait a few seconds before sending another request.");
    if (!validWorkspaceName(name)) throw new Error("Use a name of up to 64 characters with a letter or digit.");
    sending = true;
    try {
      const result = await run("buzz", requestArgs(owner, agents), 30_000, requests.signal, name);
      if (result.code !== 0) throw new Error("Buzz could not confirm the request. Check the connection and retry.");
      lastSent = Date.now();
      return { accepted: true as const };
    } finally { sending = false; }
  });
  // The relay decides every create and add against the owner's live grant;
  // this read only chooses which form the daemon offers.
  const cli = (args: string[], timeout: number, input?: string) => run("buzz", args, timeout, requests.signal, input);
  const workspaceList = createWorkspaceList(owner, (_command: string, args: string[]) => cli(args, 30_000));
  const stopRoster = registerWorkspaceRoster(server, { owner, home: process.env.HOME, cli });
  const access = async () => {
    const result = await cli(["--format", "json", "paseo", "delegation", "--owner=" + owner], 30_000);
    if (result.code !== 0) throw new Error("Could not check workspace permissions.");
    return accessFrom(result.stdout);
  };
  server.handle(workspaceViewerRole, ({ channel }) => viewerRole(cli, owner, channel));
  server.handle(discoverWorkspaces, () => discover(workspaceList, process.env.HOME));
  server.handle(workspaceAccess, access);
  server.handle(workspaceTeam, async () => readTeam({ cli, owner, members: (await access()).members }));
  server.handle(createWorkspace, async (input) => {
    if (!validWorkspaceName(input.name)) throw new Error("Use a name of up to 64 characters with a letter or digit.");
    if (input.teammates.includes(owner)) throw new Error("You are already in the workspace; remove yourself from the teammates.");
    if (sending) throw new Error("Wait for the current request to finish.");
    sending = true;
    try {
      return await createTeamWorkspace({ cli, owner, input });
    } finally { sending = false; }
  });
  server.handle(workspaceAddTeammates, async ({ channel, teammates }) => {
    if (teammates.includes(owner)) throw new Error("You are already in the workspace; remove yourself from the teammates.");
    if (sending) throw new Error("Wait for the current request to finish.");
    sending = true;
    try {
      return { teammates: await addTeammates({ cli, owner, channel, teammates }) };
    } finally { sending = false; }
  });
  // Starts at once through the paseo CLI; hooks feed it turns, and any handler's API lets it update cards.
  // BUZZ_PASEO_WATCH_INTERVAL_MS (at least 1 s) shortens the minute between passes for the daemon test.
  const interval = Number(process.env.BUZZ_PASEO_WATCH_INTERVAL_MS);
  // Created below, once the activity feed and the linked read exist.
  let decisions: ReturnType<typeof createLinkedDecisions> | null = null;
  const delegated = createDelegatedWatch({ owner, notifications: server.notifications, log,
    coveredBy: (childId: string) => decisions?.covers(childId) ?? false,
    ...(Number.isFinite(interval) && interval >= 1000 ? { intervalMs: interval } : {}) });
  const threads = createThreads({ owner, workspaceList, startupReceiptLookup: delegated.startupReceiptLookup });
  let chatPeople = new Map<string, string>();
  try { chatPeople = parsePeople(process.env.BUZZ_PASEO_CHAT_PEOPLE); }
  catch (error) { log(`${error instanceof Error ? error.message : error}; only the owner can direct a shared chat`); }
  const chats = createSharedChats({ owner, people: chatPeople, bound: () => threads.bound(), log });
  const swarms = createSwarmWatch({
    owner,
    notifications: server.notifications,
    log,
    beforeSend: ({ parent, text }) => chats.recordAutomatedPrompt(parent, text),
    ...(Number.isFinite(interval) && interval >= 1000 ? { intervalMs: interval } : {}),
  });
  // Paseo 0.19 hands its API to handlers, not to the plugin's start: the
  // first app subscription or thread open starts the watcher.
  const watch = createThreadWatch({
    owner, threads, log,
    stateFile: path.join(process.env.PASEO_HOME ?? path.join(process.env.HOME ?? "", ".paseo"), "buzz-thread-watch.json"),
  });
  const stopDelegated = delegated.register(server);
  const stopSwarms = swarms.register(server);
  delegated.start();
  swarms.start();
  const stopChats = chats.register(server);
  server.handle(chatShareOffer, (input, context) => chats.offer(input, context.paseo));
  server.handle(chatShareState, ({ agentId }, context) => chats.state(agentId, context.paseo));
  server.handle(chatShare, ({ agentId, shared }, context) => chats.set(agentId, shared, context.paseo));
  const feed = createActivity({ owner, workspaceList, log });
  server.handle(preview, input => readPreview(input));
  const inbox = createInbox({ owner, log, notifications: server.notifications });
  server.handle(inboxItems, (_input, context) => {
    watch.attach(context.paseo);
    delegated.attach(context.paseo);
    decisions?.attach(context.paseo);
    const stop = inbox.subscribe((snapshot: unknown) => {
      context.push(snapshot as never).catch(() => log("inbox push failed"));
    });
    context.signal.addEventListener("abort", stop, { once: true });
  });
  const actions = createInboxActions({ inbox });
  server.handle(inboxMarkRead, async ({ root }) => {
    await actions.read(root);
    return { ok: true as const };
  });
  server.handle(inboxAssist, (input) => actions.assist(input));
  const catchup = createCatchupStore({ owner, currentActivity: () => feed.current() });
  server.handle(catchupState, () => catchup.state());
  server.handle(catchupCheck, (input) => catchup.check(input));
  server.handle(catchupUncheck, (input) => catchup.uncheck(input));
  server.handle(activity, (_input, context) => {
    chats.attach(context.paseo);
    watch.attach(context.paseo);
    delegated.attach(context.paseo);
    decisions?.attach(context.paseo);
    const stop = feed.subscribe((snapshot: unknown) => {
      context.push(readRuns.announce(snapshot) as never).catch(() => log("activity push failed"));
    });
    context.signal.addEventListener("abort", stop, { once: true });
  });
  registerChatNavigation(server, owner, feed.viewerRole, (input, context) => {
    watch.attach(context.paseo);
    delegated.attach(context.paseo);
    decisions?.attach(context.paseo);
    return threads.open(input, context.paseo);
  }, undefined, requests.signal, delegated.startupReceiptLookup);
  server.handle(channelViewerRole, async ({ channel }) => ({ role: await feed.viewerRole(channel) }));
  server.handle(channelMembers, (input) => threads.members(input));
  const people = createPeople({ cli, owner, members: (input: { channel: string }) => threads.members(input) });
  server.handle(workspacePeople, (input) => people.read(input));
  server.handle(workspacePeopleSet, (input) => people.apply(input));
  const controls = createThreadControl();
  server.handle(threadControl, async (input) => {
    const result = await controls.control(input);
    const marker = feed.mark();
    // Read the relay again now, so the pill can verify the control without waiting a minute.
    feed.refreshSoon().catch(() => log("activity refresh after a thread control failed"));
    return { ...result, marker };
  });
  server.handle(threadState, (input) => feed.threadState(input));
  const speakers = createSpeakers({ owner });
  const readRuns = createLinkedRuns({ owner, feed, speakers, cli });
  decisions = createLinkedDecisions({
    owner, read: readRuns, granted: readRuns.grantedDecisions, notifications: server.notifications, log,
    ...(Number.isFinite(interval) && interval >= 1000 ? { intervalMs: interval } : {}),
    stateFile: path.join(process.env.PASEO_HOME ?? path.join(process.env.HOME ?? "", ".paseo"), "buzz-linked-decisions.json"),
    // The read needs a live feed. Without an app subscribed, refresh it for this pass only.
    prepare: async () => {
      const current = feed.current();
      if (!current || current.status !== "live" || freshness(current, Date.now() / 1000).stale) await feed.refresh();
    },
  });
  server.handle(linkedRuns, (input, context) => {
    decisions?.attach(context.paseo);
    return readRuns(input, context.paseo, requests.signal);
  });
  server.handle(threadSpeaker, (input, context) => speakers.speaker(input, context.paseo));

  const stopHandoffs = registerHandoffs(server);
  const stopWorkerChat = registerWorkerChat(server, delegated.launchRoute);
  return async () => {
    requests.abort();
    stopRoster();
    stopHandoffs();
    stopWorkerChat();
    stopDelegated();
    stopSwarms();
    stopChats();
    // The watcher stops first, so the helpers threads.close() stops count as no failed import.
    const watching = watch.close();
    threads.close();
    speakers.close();
    controls.close();
    await Promise.all([watching, feed.close(), inbox.close(), actions.close(), delegated.close(), swarms.close(), chats.close(), decisions?.close()]);
  };
}
