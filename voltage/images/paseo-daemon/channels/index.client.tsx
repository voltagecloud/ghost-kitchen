import { WorkspaceScreen } from "./client/discovery";
import type { PluginClientContext, PluginSidebarItemProps } from "@getpaseo/plugin/client";
import { SidebarRow } from "@getpaseo/plugin/client/ui";
import { openExternalUrl } from "@getpaseo/plugin/client";
import { useCallback, useSyncExternalStore } from "react";
import { WorkspaceRequestForm } from "./client/workspace-request";
import { workspaceStatusItem } from "./client/workspace-row";
import { useNowSecs } from "./client/clock";
import * as contracts from "./shared/contracts";
import { freshness } from "./shared/thread-status.mjs";
import { goalHistory, goalReads, useLinkedGoals, type GoalRead } from "./client/linked-goals";
import { contributeHandoffs } from "./client/handoffs";
import { contributeSpeakers } from "./client/speakers";
import { contributeThreadView, goalHook } from "./client/thread-view";
import { contributeMentions } from "./client/mentions";
import { activity, type ActivitySnapshot } from "./shared/contracts";
import { contributeInbox, needsYouThreads, useInbox, INBOX_SCREEN } from "./client/inbox";
import { focusDecision } from "./client/open-thread";
import { contributeRecentSidebar } from "./client/recent";
import { contributeLificIntake } from "./client/lific-intake";
import { requestThread } from "./client/open-thread";
import { plainText } from "./shared/status.mjs";
import { contributePeople } from "./client/people";

// One subscription per host feeds every surface of this plugin.
let snapshot: ActivitySnapshot | null = null;
const listeners = new Set<() => void>();
const store = {
  subscribe(listener: () => void) { listeners.add(listener); return () => { listeners.delete(listener); }; },
  read: () => snapshot,
};
const useActivity = () => useSyncExternalStore(store.subscribe, store.read, store.read);

function DecisionSidebar({ openScreen, currentScreen }: PluginSidebarItemProps) {
  const needs = needsYouThreads(useActivity(), useNowSecs());
  if (!needs.length) return null;
  const label = needs.length === 1 ? "1 decision needed" : `${needs.length} decisions needed`;
  const open = () => openScreen({ screenId: INBOX_SCREEN, params: { view: "decisions" } });
  const go = () => {
    if (needs.length > 1) return open();
    const { channel, thread } = needs[0];
    requestThread(open, {
      channel, root: thread.root,
      title: plainText(thread.rootPreview || thread.lastPreview || "") || "Channel thread",
    });
  };
  return <SidebarRow icon="AtSign" label={label} active={currentScreen?.screenId === INBOX_SCREEN && currentScreen.params?.view === "decisions"}
    onPress={go} />;
}

// A hoisted declaration: the host copies CommonJS exports before later statements run.
export default function contribute(client: PluginClientContext) {
  // Standalone builds lack #455. Only use the registered contract and its schema.
  const rpc = Reflect.get(contracts, "linkedRuns");
  return registerClient(client, rpc ? sharedReads(async (input) =>
    rpc.output.parse(await client.rpc(rpc, input))) : undefined);
}

/**
 * Paseo uses a plugin's notification handler instead of the notification's
 * own target once any handler returns. Every notice this daemon sends names
 * its target in `data`; a notice without one (an older daemon) throws so the
 * host falls back to the declarative target.
 */
export function openNotification({ event, navigation, openScreen }: Parameters<Parameters<PluginClientContext["onNotificationOpen"]>[0]>[0]) {
  const data = event.data ?? {};
  const text = (value: unknown) => typeof value === "string" && value.length > 0 && value.length <= 128 ? value : null;
  const agentId = text(data.agentId) ?? text(data.parentId);
  if (data.kind === "buzz-decision" && agentId && text(data.runId) && text(data.decisionId)) {
    // The card and roster highlight it only while it is still this viewer's current decision.
    focusDecision({ parentId: agentId, runId: data.runId as string, decisionId: data.decisionId as string });
    navigation.openAgent({ agentId });
  } else if (data.kind === "buzz-agent" && agentId) navigation.openAgent({ agentId });
  else if (data.kind === "buzz-screen" && data.screenId === INBOX_SCREEN) openScreen({ screenId: INBOX_SCREEN });
  else throw new Error("No Buzz notification target");
}

export function registerClient(client: PluginClientContext, useRead?: Parameters<typeof goalHook>[2]) {
  const useGoals = useRead ? goalHook(useActivity, store.read, useRead) : useLinkedGoals;
  const handle = client.subscribe(activity, {}, (event) => {
    snapshot = event;
    for (const listener of listeners) listener();
  });
  const cleanups = [
    ...(typeof client.onNotificationOpen === "function" ? [client.onNotificationOpen(openNotification)] : []),
    contributeInbox(client, useActivity),
    contributeRecentSidebar(client),
    client.addScreen({ id: "team-workspaces", title: "Workspaces", Component: WorkspaceScreen }),
    client.addSidebarHeaderItem({ id: "team-workspaces", title: "Workspaces", Component: ({ openScreen, currentScreen }) =>
      <SidebarRow icon="FolderPlus" label="Workspaces" active={currentScreen?.screenId === "team-workspaces"} onPress={() => openScreen({ screenId: "team-workspaces" })} /> }),
    ...(typeof client.addNewWorkspaceItem === "function"
      ? [client.addNewWorkspaceItem({ id: "buzz-workspace-request", Component: () => <WorkspaceRequestForm /> })]
      : []),
    client.addSidebarHeaderItem({ id: "buzz-mentions", title: "Decisions needed", Component: DecisionSidebar }),
    // The id stays, so a row item someone hid in the sidebar's Show menu stays hidden.
    client.addWorkspaceRowBadgeItem({
      id: "buzz-channel-activity", title: "Ghost Kitchen thread status", icon: "MessagesSquare",
      Component: workspaceStatusItem(client, useActivity, useInbox),
    }),
    contributeMentions(client),
    contributeHandoffs(client, useGoals),
    contributeSpeakers(client),
    contributeThreadView(client, useActivity, {}, useInbox, useGoals),
    contributePeople(client, useActivity, useInbox),
    contributeLificIntake(client, useActivity),
  ];
  return () => {
    handle();
    for (const cleanup of cleanups) cleanup();
    snapshot = null;
    for (const listener of listeners) listener();
  };
}

// All mounted cards and the roster share one stream per recorded route.
// Refresh on the existing activity feed, with no new timer or notification.
export function sharedReads(fetchRead: Parameters<typeof goalReads>[0]) {
  type Input = Parameters<typeof fetchRead>[0];
  const history = goalHistory();
  function stream(input: Input) {
    const reads = goalReads(fetchRead, (url) => { void openExternalUrl(url).catch(() => {}); }, history);
    const refresh = async () => {
      const activity = store.read();
      const prior = reads.get();
      if (prior && (prior.viewer !== activity?.viewer || prior.epoch !== activity?.marker?.epoch)) reads.begin()(null);
      const finish = reads.begin();
      if (activity?.status !== "live" || denied.get(activity)?.has(input.channel) || !activity.viewer || !activity.marker?.epoch ||
          freshness(activity, Date.now() / 1000).stale ||
          !activity.channels.some((c) => c.channel === input.channel && c.canPost === true)) return finish(null);
      try {
        const read = await fetchRead(input);
        finish(read && read.viewer === activity.viewer && read.epoch === activity.marker.epoch &&
          read.channel === input.channel && read.root === input.root && read.parentId === input.parentId &&
          read.generation === input.generation ? read : null);
      } catch { finish(null); }
    };
    const stop = store.subscribe(refresh);
    void refresh();
    return { reads, stop, input, count: 0 };
  }
  const streams = new Map<string, ReturnType<typeof stream>>();
  const denied = new WeakMap<ActivitySnapshot, Set<string>>();
  function useRead(parentId: string, generation: number, route: Pick<GoalRead, "channel" | "root"> | null) {
    const channel = route?.channel, root = route?.root;
    const key = JSON.stringify([parentId, channel, root, generation]);
    const subscribe = useCallback((notify: () => void) => {
      if (!channel || !root) return () => {};
      let entry = streams.get(key);
      if (!entry) {
        entry = stream({ parentId, channel, root, generation });
        streams.set(key, entry);
      }
      entry.count++;
      const unsubscribe = entry.reads.subscribe(notify);
      return () => {
        unsubscribe();
        if (--entry.count === 0) {
          entry.stop();
          entry.reads.begin()(null);
          streams.delete(key);
        }
      };
    }, [key, parentId, channel, root, generation]);
    const get = () => streams.get(key)?.reads.get() ?? null;
    return useSyncExternalStore(subscribe, get, get);
  }
  useRead.revoke = (channel: string) => {
    const current = store.read();
    if (current) denied.set(current, new Set([...(denied.get(current) ?? []), channel]));
    for (const entry of streams.values()) {
      if (entry.input.channel === channel) entry.reads.begin()(null);
    }
  };
  return useRead;
}
