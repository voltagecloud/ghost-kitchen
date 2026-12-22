import { randomUUID } from "node:crypto";
import { defineAgentTool, type PluginHandlerContext, type PluginServerContext } from "@getpaseo/plugin/server";
import { workerKey, bridgeProvider, liveBinding, readBudget, reusedProviders } from "./handoffs.mjs";
import { THREAD_KEY } from "../shared/handoffs.mjs";
import { CHANNEL_KEY, PROVIDER, sessionIdOf } from "../shared/threads.mjs";
import { routeOf } from "../shared/thread-view.mjs";
import { workerMentionRole, threadOpen, workerOpen, workerChat, WORKER_CHAT } from "../shared/contracts";

/** Offer navigation in the calling assistant only. Access is checked at open time. */
export function registerWorkerChat(server: PluginServerContext,
  launchRoute: (parent: string, launch: string) => Promise<{ channel: string; root: string } | null>) {
  const tool = defineAgentTool({
    name: "show_worker_chat",
    description: "Add an Open worker chat button here for an existing thread. Use its channel UUID, root event ID (never a reply), and a short human task title. For an abandoned launch notice, supply launch instead of channel and root. Does not send or start work.",
    input: workerChat.partial({ channel: true, root: true }).extend({ launch: workerChat.shape.root.optional() }),
    async execute({ launch, title, channel, root }, { agent, paseo }) {
      const route = launch ? await launchRoute(agent.id, launch) : { channel, root };
      if (!route) return { isError: true, text: "Original worker chat unavailable in this conversation." };
      const data = workerChat.parse({ ...route, title });
      await paseo.agents.ref(agent.id).timeline.append({
        type: "plugin", id: randomUUID(), kind: WORKER_CHAT, version: 1, data,
      });
      return { text: "Open worker chat button added. Do not repeat identifiers or links." };
    },
  });
  return server.addHook("agent.open.before", ({ request }) => {
    if (request.purpose !== "interactive" || !/^(codex|claude|wa-[a-z2-7]{26})$/.test(request.provider)) return;
    return { ...request, tools: [...request.tools, tool] };
  });
}

/** Both handoff entry points use a fresh owner roster read on the daemon. */
export function registerChatNavigation(server: PluginServerContext, owner: string,
  viewerRole: (channel: string) => Promise<string | null>,
  open: (input: typeof threadOpen.input._output, context: PluginHandlerContext) => Promise<typeof threadOpen.output._output>,
  providers = reusedProviders(), signal = new AbortController().signal,
  startupReceiptLookup?: () => Promise<(child: string, link: string, prompt: string) => boolean>) {
  // The agent list and a mounted card can both predate /fresh. Check the
  // bridge's latest recorded route again before returning a navigation target.
  async function snapshot(paseo: PluginHandlerContext["paseo"], id: string, budget: ReturnType<typeof readBudget>) {
    const abandoned = startupReceiptLookup && await budget.read(startupReceiptLookup);
    const { current, recorded, pending } = await liveBinding(paseo, id, { ...budget, abandoned });
    const route = routeOf({ [THREAD_KEY]: recorded });
    if (recorded !== undefined && !route) throw new Error("Invalid worker binding");
    return { current, route, pending };
  }

  // Admit requests before any roster or timeline work. The RPCs share
  // a limit, but only identical destinations share the in-flight result.
  const pending = new Map<string, Promise<unknown>>();
  function navigate<T>(key: string, run: () => Promise<T>): Promise<T> {
    const existing = pending.get(key);
    if (existing) return existing as Promise<T>;
    if (pending.size >= 4) return Promise.reject(new Error("Worker navigation busy. Try again."));
    const result = Promise.resolve().then(run).finally(() => pending.delete(key));
    pending.set(key, result);
    return result;
  }
  const check = async (channel: string) => {
    if (!await viewerRole(channel)) throw new Error("Workspace access unavailable");
  };
  // Provider IDs are owner-defined. Require a live, routed single-agent
  // bridge before offering channel completions in a worker tab.
  server.handle(workerMentionRole, async ({ agentId, provider, channel, root }, { paseo }) => {
    // The selection check must start after the press, even if another
    // tab is reading this same roster. Keep the shared admission bound.
    return navigate(randomUUID(), async () => {
      const budget = readBudget(signal);
      const bound = async () => {
        const { current, route, pending } = await snapshot(paseo, agentId, budget);
        return !pending && current.provider === provider && !current.background && !current.archivedAt &&
          !current.labels?.["order-up.run"] && !current.labels?.["kitchen.run"] &&
          route?.channel === channel && route.root === root &&
          (current.metadata?.[CHANNEL_KEY] ?? channel) === channel;
      };
      if (!await bound()) return { role: null };
      const bridge = await budget.read(() => bridgeProvider({ provider }, providers));
      const flags = bridge?.command ?? [];
      const fixed = flags.indexOf("--channel");
      if (!workerKey(bridge, owner) || (fixed >= 0 && flags[fixed + 1] !== channel)) return { role: null };
      const role = await budget.read(() => viewerRole(channel));
      return { role: role && await bound() ? role : null };
    });
  });
  server.handle(threadOpen, async (input, context) => {
    if (!input.worker) return open(input, context);
    const channel = input.channel.toLowerCase();
    return navigate(JSON.stringify(["thread", channel, input.root, input.directory]), async () => {
      await readBudget(signal).read(() => check(channel));
      const result = await open(input, context);
      const { current, route } = await snapshot(context.paseo, result.agentId, readBudget(signal));
      if (route ? route.channel !== channel || route.root !== input.root
        : current.activeTurn || current.provider !== PROVIDER || sessionIdOf(current.persistence) !== input.root ||
          current.metadata?.[CHANNEL_KEY] !== channel) {
        throw new Error("Worker binding changed. Refresh the handoff.");
      }
      return result;
    });
  });
  server.handle(workerOpen, async ({ childId, parentId, expected }, { paseo }) => {
    const key = JSON.stringify(["child", childId, parentId, expected?.channel, expected?.root]);
    return navigate(key, async () => {
      const budget = readBudget(signal);
      const initial = await snapshot(paseo, childId, budget);
      const { current } = initial;
      if (current.labels?.["paseo.parent-agent-id"] !== parentId) throw new Error("Worker unavailable");

      const bridge = await budget.read(() => bridgeProvider(current, providers));
      const flags = bridge?.command ?? [];
      const by = flags.indexOf("--owner");
      if (current.provider !== PROVIDER && (by < 0 || flags[by + 1] !== owner)) throw new Error("Unknown worker");
      const at = flags.indexOf("--channel");
      const fixed = at < 0 ? undefined : flags[at + 1];
      // A bridge can move before its channel hint is repaired. Never authorize
      // the current chat using the card's cached channel.
      const afterLookup = await snapshot(paseo, childId, budget);
      const { route, pending } = afterLookup;
      if (afterLookup.current.labels?.["paseo.parent-agent-id"] !== parentId ||
          afterLookup.current.provider !== current.provider || initial.pending !== pending ||
          (initial.route && (initial.route.root !== route?.root || initial.route.channel !== route?.channel))) {
        throw new Error("Worker changed while opening");
      }
      const channel = route?.channel ?? routeOf({ [THREAD_KEY]: pending })?.channel ?? fixed ?? afterLookup.current.metadata?.[CHANNEL_KEY];
      if (channel !== undefined) {
        const parsed = threadOpen.input.shape.channel.parse(channel);
        await budget.read(() => check(parsed));
        const fresh = await snapshot(paseo, childId, budget);
        if (fresh.current.labels?.["paseo.parent-agent-id"] !== parentId || fresh.current.provider !== current.provider ||
            fresh.pending !== pending || fresh.route?.root !== route?.root || (fresh.route?.channel ?? routeOf({ [THREAD_KEY]: fresh.pending })?.channel ?? fixed ?? fresh.current.metadata?.[CHANNEL_KEY]) !== parsed) {
          throw new Error("Worker changed while opening");
        }
      }
      if ((at >= 0 && (!fixed || fixed !== channel)) ||
          (expected && (expected.channel !== route?.channel || expected.root !== route?.root)) ||
          (!channel && (current.provider === PROVIDER || !flags.includes("--agent")))) {
        throw new Error("Worker binding changed. Refresh the handoff.");
      }
      return { agentId: childId };
    });
  });
}
