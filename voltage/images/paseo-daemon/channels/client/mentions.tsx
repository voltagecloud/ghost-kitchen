// The composer's mention control for thread sessions: `@` suggestions and a
// member picker from the channel's roster (`channel.members`).
import type { PluginTheme } from "@getpaseo/plugin";
import type { PluginClientContext, PluginComposerItemProps, PluginComposerPillItemProps } from "@getpaseo/plugin/client";
import { useAgent, useComposer, useComposers, usePaseo, useWorkspace } from "@getpaseo/plugin/client";
import { Combobox, ComposerPill, ScrollView, useToast } from "@getpaseo/plugin/client/ui";
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { Pressable, Text, View } from "react-native";
import { workerMentionRole, channelMembers, channelViewerRole, type ActivitySnapshot, type ChannelMember } from "../shared/contracts";
import {
  CHANNEL_KEY, PROVIDER, channelOf, completeMention, isPersonalProvider, mentionOptions, mentionSuggestions, mentionText,
  privateChannelOf, privateOption, typedMention,
} from "../shared/threads.mjs";
import { THREAD_KEY } from "../shared/handoffs.mjs";
import { routeOf } from "../shared/thread-view.mjs";

const SHOWN_MEMBERS = 8;
const ROSTER_REFRESH_MS = 30_000;
type Worker = { agentId: string; provider: string; root: string };
type MentionOption = ReturnType<typeof mentionOptions>[number];

/** One channel's roster: the last members read, or null before any read succeeded, and the last read's error. */
type Roster = { channel: string; members: ChannelMember[] | null; options: MentionOption[]; error: string | null };

const describe = (error: unknown) => (error instanceof Error ? error.message : String(error));

/**
 * Each suggestion owns the action and its label for keyboard, touch and screen readers.
 * Keep the list in flow. Desktop toolbars clip absolute children.
 */
function MentionSuggestions({ theme, options, onSelect }: {
  theme: PluginTheme; options: MentionOption[]; onSelect(option: MentionOption): void;
}) {
  if (!options.length) return null;
  return (
    <ScrollView keyboardShouldPersistTaps="always" style={[
      { maxHeight: 176 },
      { width: 224,
        backgroundColor: theme.colors.surface2, borderWidth: 1, borderColor: theme.colors.border, borderRadius: 6 },
    ]}>
      {options.map((option) => (
        <Pressable key={option.id} accessible focusable
          accessibilityRole="button"
          accessibilityLabel={`Mention ${option.label}${option.description ? ", agent" : ""}`}
          onPress={() => onSelect(option)}
          style={({ pressed }) => ({
            minHeight: 44,
            justifyContent: "center",
            paddingHorizontal: 10,
            backgroundColor: pressed ? theme.colors.surface1 : "transparent",
          })}>
          <Text accessible={false} aria-hidden numberOfLines={1} style={{ color: theme.colors.foreground }}>
            @{option.label}{option.description ? " · Agent" : ""}
          </Text>
        </Pressable>
      ))}
    </ScrollView>
  );
}

/** Paseo's searchable list. Paseo calls `search` with an empty query when the list opens. */
function MentionPicker({ options, load, onSelect }: {
  options: MentionOption[]; load(opening: boolean): Promise<MentionOption[]>; onSelect(option: MentionOption): void | Promise<void>;
}) {
  return (
    <Combobox title="Mention a channel member" icon="AtSign" value={null}
      search={async ({ query }) => {
        const needle = query.toLowerCase();
        const shown = await load(query === "");
        return shown.filter((option) => option.label.toLowerCase().includes(needle)).slice(0, 50);
      }}
      onSelect={({ item }) => {
        const current = options.find((option) => option.id === item.id && option.text === item.text);
        if (!current) throw new Error("This mention changed. Reopen the member picker and try again.");
        return onSelect(current);
      }} />
  );
}

/** The composer item, bound to this client. */
export function contributeMentions(client: PluginClientContext, useActivity: () => ActivitySnapshot | null,
  readActivity: () => ActivitySnapshot | null = () => null) {
  const pills = typeof client.addComposerPillItem === "function" && typeof useComposers === "function";

  /**
   * Reads one channel's roster for one composer: once at the start, then only on
   * demand, and never sooner than 30 s after the last read settled. `refresh`
   * reads when that time is up; `want(true)` keeps a read every 30 s until
   * `want(false)`; `retry` reads at once; `latest` waits for a read that runs.
   * Each resolves to the roster after its read. One read runs at a time. A
   * failed read clears modern controls and records its error. After `stop`,
   * nothing reads, publishes or waits.
   */
  function rosterReader(channel: string, publish: (roster: Roster) => void, worker?: Worker) {
    let stopped = false;
    let wanted = false;
    let cooldown: ReturnType<typeof setTimeout> | undefined;
    let pending: Promise<Roster> | null = null;
    let last: Roster = { channel, members: null, options: [], error: null };
    const read = async (fresh: boolean) => {
      clearTimeout(cooldown);
      cooldown = undefined;
      try {
        const checkRole = async () => {
          const { role } = worker ? await client.rpc(workerMentionRole, { channel, ...worker })
            : await client.rpc(channelViewerRole, { channel });
          if (!role || role === "guest" || stopped) throw new Error("Cannot verify posting permission");
        };
        if (pills || fresh) await checkRole();
        const { members } = await client.rpc(channelMembers, fresh ? { channel, fresh } : { channel });
        // The worker can switch roots while profile enrichment runs.
        if (worker && fresh) await checkRole();
        last = { channel, members, options: mentionOptions(members), error: null };
      } catch (error) {
        last = pills ? { channel, members: null, options: [], error: describe(error) } : { ...last, error: describe(error) };
      }
      if (!stopped) {
        publish(last);
        cooldown = setTimeout(() => {
          cooldown = undefined;
          if (wanted) void start();
        }, ROSTER_REFRESH_MS);
      }
      return last;
    };
    const start = (fresh = false) => {
      const run = read(fresh);
      pending = run;
      void run.then(() => { if (pending === run) pending = null; });
      return run;
    };
    const refresh = () => pending ?? (stopped || cooldown !== undefined ? Promise.resolve(last) : start());
    return {
      /** The roster after the read that runs now, or the last roster. */
      latest: () => pending ?? Promise.resolve(last),
      refresh,
      retry: () => pending ?? (stopped ? Promise.resolve(last) : start()),
      /** A read that began after this call: a read already running is awaited, never joined. */
      async confirm() {
        while (pending) await pending;
        return stopped ? last : start(true);
      },
      want(next: boolean) {
        wanted = next;
        if (next) void refresh();
      },
      stop() {
        stopped = true;
        clearTimeout(cooldown);
      },
    };
  }

  /**
   * The roster of `channel` for a mounted composer. It is read on mount and on a
   * channel change, then again only while `active` (an `@` token or an open member
   * list) or when the caller asks; see `rosterReader`.
   */
  function useMembers(channel: string, active: boolean, worker?: Worker) {
    const [roster, setRoster] = useState<Roster | null>(null);
    const reader = useRef<ReturnType<typeof rosterReader> | null>(null);
    useEffect(() => {
      const current = rosterReader(channel, setRoster, worker);
      reader.current = current;
      void current.retry();
      return () => current.stop();
    }, [channel, worker?.agentId, worker?.provider, worker?.root]);
    useEffect(() => { reader.current?.want(active); }, [channel, active]);
    const shown = roster?.channel === channel ? roster : null;
    const idle = () => Promise.resolve(shown ?? { channel, members: null, options: [], error: null });
    return {
      roster: shown,
      members: shown?.members ?? null,
      options: shown?.options ?? [],
      latest: () => reader.current?.latest() ?? idle(),
      refresh: () => reader.current?.refresh() ?? idle(),
      retry: () => reader.current?.retry() ?? idle(),
      confirm: () => reader.current?.confirm() ?? idle(),
    };
  }

  // Never infer a destination from the focused tab. A recorded thread wins
  // over cwd (imported sessions can live outside their original workspace).
  function MentionPills({ agentId, workspaceId, host, layout, theme }: PluginComposerPillItemProps) {
    const composers = useComposers({ agentId });
    const agent = useAgent(agentId);
    const activity = useActivity();
    // The Paseo workspace's own directory, only while it is this host's live workspace.
    const directory = useWorkspace(workspaceId, (workspace) =>
      workspace.hostId === host.id && !workspace.background && !workspace.archivingAt ? workspace.directory : null);
    const composer = composers[0];
    if (composers.length !== 1 || composer.context !== "agent" || !agent || composer.agent.provider !== agent.provider ||
        agent.hostId !== host.id || agent.workspaceId !== workspaceId) return null;
    const typed = typedMention(composer.prompt);
    if (!typed || /[\\/]/.test(typed.query)) return null;
    const metadata = composer.agent.metadata ?? {};
    if (agent.background || agent.labels?.["order-up.run"] || agent.labels?.["kitchen.run"]) return null;
    if (isPersonalProvider(agent.provider)) {
      // A personal assistant chat has no recorded channel: a recorded one means another binding, so suggest nothing.
      if ([metadata, agent.metadata ?? {}].some((record) =>
        record[CHANNEL_KEY] !== undefined || record[THREAD_KEY] !== undefined)) return null;
      const mapped = privateChannelOf(activity, directory ?? undefined, agent.cwd);
      if (!mapped) return null;
      return <Matches theme={theme} key={JSON.stringify(["private", host.id, workspaceId, agentId, agent.provider, agent.cwd, mapped.channel])}
        agentId={agentId} workspaceId={workspaceId} hostId={host.id} channel={mapped.channel} binding={JSON.stringify(["private", agent.provider, agent.cwd])}
        prompt={composer.prompt} compact={layout.compact} privateChat />;
    }
    if (metadata[CHANNEL_KEY] !== agent.metadata?.[CHANNEL_KEY] ||
        metadata[THREAD_KEY] !== agent.metadata?.[THREAD_KEY]) return null;
    const recorded = metadata[CHANNEL_KEY];
    const route = routeOf(metadata);
    if (metadata[THREAD_KEY] !== undefined && !route) return null;
    if (agent.provider !== PROVIDER && !route) return null;
    const worker = agent.provider !== PROVIDER && route ? { agentId, provider: agent.provider, root: route.root } : undefined;
    const channel = route?.channel ?? (recorded === undefined && activity?.status === "live"
      ? channelOf(activity, agent.cwd)?.channel : recorded);
    if (typeof channel !== "string" || !channel) return null;
    const mappedCwd = recorded === undefined && !route ? agent.cwd : undefined;
    return <Matches theme={theme} worker={worker} key={JSON.stringify([agent.provider, host.id, workspaceId, agentId, channel, recorded, route?.root, mappedCwd])}
      agentId={agentId} workspaceId={workspaceId} hostId={host.id} mappedCwd={mappedCwd} channel={channel} binding={JSON.stringify([recorded, metadata[THREAD_KEY]])}
      prompt={composer.prompt} compact={layout.compact} />;
  }

  function Matches({ theme, channel, agentId, workspaceId, hostId, mappedCwd, binding, prompt, compact, worker, privateChat = false }: {
    theme: PluginTheme; channel: string; agentId: string; workspaceId: string; hostId: string; mappedCwd?: string; binding: string; prompt: string; compact: boolean;
    privateChat?: boolean; worker?: Worker;
  }) {
    const members = useMembers(channel, true, worker);
    const { confirm } = members;
    const paseo = usePaseo();
    // A private chat never gets `@Name`: only the key's reference, which wakes no one by itself.
    const shape = (list: MentionOption[]) => privateChat
      ? list.flatMap((item) => privateOption(item) ?? []) : list;
    const options = useMemo(() => shape(members.options), [members.options, privateChat]);
    const toast = useToast();
    // Invalidate retained press handlers on draft edits, tab changes and
    // unmount, including while a fresh permission and roster read runs.
    const draft = useMemo(() => Symbol(), [prompt]);
    const active = useRef<symbol | null>(null);
    const selecting = useRef(false);
    useLayoutEffect(() => {
      active.current = draft;
      selecting.current = false;
      return () => { active.current = null; };
    }, [draft]);
    // The composer lacks cwd. Recheck path-based bindings from the live agent
    // and activity store even if React has not rendered the change yet.
    const stillBound = (provider: string, liveMetadata: Record<string, unknown>) => {
      if (!privateChat) {
        if (provider !== (worker?.provider ?? PROVIDER) || JSON.stringify([liveMetadata[CHANNEL_KEY], liveMetadata[THREAD_KEY]]) !== binding) return false;
        if (mappedCwd === undefined) return true; // Recorded routes take precedence over cwd.
      } else if (!isPersonalProvider(provider)) return false;
      const agentRef = paseo.agents.ref(agentId);
      const agent = agentRef.current() as Record<string, any> | null;
      if (!agent || agent.provider !== provider || (agent.hostId ?? hostId) !== hostId ||
          (agent.workspaceId ?? agentRef.workspaceId) !== workspaceId) return false;
      if ([liveMetadata, agent.metadata ?? {}].some((record) => record[CHANNEL_KEY] !== undefined || record[THREAD_KEY] !== undefined)) return false;
      const cwd = agent.cwd ?? agentRef.cwd;
      if (!privateChat) {
        const snapshot = readActivity();
        return cwd === mappedCwd && snapshot?.status === "live" && channelOf(snapshot, cwd)?.channel === channel;
      }
      if (JSON.stringify(["private", provider, cwd]) !== binding) return false;
      const workspaceRef = paseo.workspaces.ref(workspaceId);
      const workspace = workspaceRef.current() as Record<string, any> | null;
      if (!workspace || (workspace.hostId ?? hostId) !== hostId || workspace.background || workspace.archivingAt) return false;
      const directory = workspace.directory ?? workspace.workspaceDirectory ?? workspaceRef.directory;
      return privateChannelOf(readActivity(), directory ?? undefined, cwd ?? undefined)?.channel === channel;
    };
    const choose = async (option: MentionOption) => {
      if (active.current !== draft || selecting.current) return;
      selecting.current = true;
      // Wait out any read already running, then read again: a selection never accepts a permission or roster
      // that was confirmed before the press.
      const fresh = await confirm();
      if (active.current !== draft) return;
      selecting.current = false;
      const current = shape(fresh.options).find(item => item.id === option.id && item.text === option.text &&
        item.name === option.name && item.description === option.description);
      if (!current) {
        toast.error("Channel members changed or could not be verified. Choose again.");
        return;
      }
      const liveComposers = client.composers({ agentId });
      const live = liveComposers[0];
      if (liveComposers.length !== 1 || live.context !== "agent" || live.prompt !== prompt) return;
      const liveMetadata = live.agent.metadata ?? {};
      if (!stillBound(live.agent.provider, liveMetadata)) return;
      const next = completeMention(prompt, current);
      if (next === null) return;
      live.setPrompt(next);
      await live.focus({ selection: { start: next.length, end: next.length } });
    };
    const limit = compact ? 3 : SHOWN_MEMBERS;
    const matches = mentionSuggestions(options, typedMention(prompt), options.length);
    const [page, setPage] = useState({ draft, offset: 0 });
    const offset = page.draft === draft && page.offset < matches.length ? page.offset : 0;
    const more = offset + limit < matches.length;
    const destination = privateChat ? "Private reference" : "Channel post";
    // Paseo 0.21.6 overlays up to 220 px of native file results on the bottom
    // of the pill row. Keep it available without covering the member controls.
    const status = members.roster?.error ? "Unavailable · Retry" :
      !members.members ? "Loading…" : !matches.length ? "No matches" : null;
    return <View style={{ flexDirection: "row", alignItems: "center", gap: 6, paddingBottom: 232 }}>
      <Text style={{ color: theme.colors.foreground, backgroundColor: theme.colors.surface2, borderRadius: 6, padding: 5 }}>{privateChat ? "Private" : "Channel"}</Text>
      {status ? <ComposerPill icon={members.roster?.error ? "RefreshCw" : "AtSign"}
        disabled={!members.roster?.error} label={status} title={`${destination} · ${status}`}
        onPress={async () => { await members.retry(); }} /> : matches.slice(offset, offset + limit).map(option => (
        <ComposerPill key={option.id} icon={option.description ? "Bot" : "User"}
          label={`@${option.label}${option.description ? " · Agent" : ""}`}
          title={`${destination} · Mention ${option.label}${option.description ? ", agent" : ""}`}
          onPress={() => choose(option).catch(error => toast.error(describe(error)))} />
      ))}
      {matches.length > limit && <ComposerPill icon={more ? "ChevronRight" : "ChevronLeft"}
        label={more ? "More" : "First"} onPress={() => setPage({ draft, offset: more ? offset + limit : 0 })} />}
    </View>;
  }

  // Older hosts only have the toolbar and model sheet.
  function MentionItem({ theme }: PluginComposerItemProps) {
    const composer = useComposer();
    if (composer.agent.provider !== PROVIDER) return null;
    const channel = routeOf(composer.agent.metadata)?.channel ?? composer.agent.metadata[CHANNEL_KEY];
    const typed = typedMention(composer.prompt);
    if (composer.context !== "agent" && typed && !/[\\/]/.test(typed.query) && !channel) {
      return <Text style={{ color: theme.colors.foreground }}>Channel post · Member list needs a bound workspace</Text>;
    }
    if (typeof channel !== "string" || (composer.agent.metadata[THREAD_KEY] !== undefined &&
        !routeOf(composer.agent.metadata))) return null;
    return <MentionControl key={channel} channel={channel} theme={theme} composer={composer} />;
  }

  function MentionControl({ channel, theme, composer }: {
    channel: string; theme: PluginTheme; composer: ReturnType<typeof useComposer>;
  }) {
    const typed = typedMention(composer.prompt);
    const inline = (!pills || composer.context === "draft" || composer.context === "new-workspace") && typed !== null && !/[\\/]/.test(typed.query);
    const { members, options, latest, refresh, retry, confirm, roster } = useMembers(channel, inline);
    const current = useRef<typeof composer | null>(null);
    useLayoutEffect(() => {
      current.current = composer;
      return () => { current.current = null; };
    }, [composer]);
    const toast = useToast();
    const select = async (option: MentionOption) => {
      const prompt = composer.prompt;
      const binding = JSON.stringify(composer.agent.metadata);
      const fresh = await confirm();
      const live = current.current;
      if (!live || live.prompt !== prompt || live.agent.provider !== PROVIDER || live.context !== composer.context ||
          JSON.stringify(live.agent.metadata) !== binding || fresh.error ||
          !fresh.options.some(item => item.id === option.id && item.name === option.name &&
            item.text === option.text && item.description === option.description)) {
        throw new Error("Draft or channel changed. Choose again.");
      }
      const next = completeMention(prompt, option);
      if (next === null) return live.insertText(mentionText(option.text, prompt));
      live.setPrompt(next);
      await live.focus({ selection: { start: next.length, end: next.length } });
    };
    // Opening the list refreshes a roster older than 30 s, or retries a roster that never loaded.
    // A search typed meanwhile waits for that read. Paseo shows the list's loading and error states.
    const load = async (opening: boolean) => {
      const roster = await (!opening ? latest() : members ? refresh() : retry());
      if (!roster.members) throw new Error(`Channel members are not loaded: ${roster.error ?? "no answer yet"}`);
      return roster.options;
    };
    return (
      <View>
        {inline && (roster?.error && !members
          ? <Pressable accessibilityRole="button" onPress={() => void retry()}><Text style={{ color: theme.colors.foreground }}>Members unavailable · Retry</Text></Pressable>
          : !members || !mentionSuggestions(options, typed, 1).length
            ? <Text style={{ color: theme.colors.foreground }}>{members ? "No matching members" : "Loading members…"}</Text>
            : <MentionSuggestions theme={theme} options={mentionSuggestions(options, typed, SHOWN_MEMBERS)}
                onSelect={option => void select(option).catch(error => toast.error(describe(error)))} />)}
        <MentionPicker options={options} load={load} onSelect={select} />
      </View>
    );
  }

  const removePicker = client.addComposerItem({ id: "buzz-mention", Component: MentionItem });
  const removePills = pills ? client.addComposerPillItem({
    id: "buzz-mention-matches", title: "Mention a channel member", Component: MentionPills,
  }) : null;
  return () => { removePills?.(); removePicker(); };
}
