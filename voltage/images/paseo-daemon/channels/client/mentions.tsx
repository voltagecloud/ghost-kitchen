// The composer's mention control for thread sessions: `@` suggestions and a
// member picker from the channel's roster (`channel.members`).
import type { PluginTheme } from "@getpaseo/plugin";
import type { PluginClientContext, PluginComposerItemProps } from "@getpaseo/plugin/client";
import { useComposer } from "@getpaseo/plugin/client";
import { Combobox, ScrollView, useToast } from "@getpaseo/plugin/client/ui";
import { useEffect, useRef, useState } from "react";
import { Pressable, Text, View } from "react-native";
import { channelMembers, type ChannelMember } from "../shared/contracts";
import { CHANNEL_KEY, PROVIDER, completeMention, mentionOptions, mentionSuggestions, mentionText, typedMention } from "../shared/threads.mjs";

const SHOWN_MEMBERS = 8;
const ROSTER_REFRESH_MS = 30_000;
type MentionOption = ReturnType<typeof mentionOptions>[number];

/** One channel's roster: the last members read, or null before any read succeeded, and the last read's error. */
type Roster = { channel: string; members: ChannelMember[] | null; options: MentionOption[]; error: string | null };

const describe = (error: unknown) => (error instanceof Error ? error.message : String(error));

/**
 * Each suggestion owns the action and its label for keyboard, touch and screen readers.
 * The list is positioned above its item and takes no room in the row, so a host
 * that measures its plugin items keeps its layout. Paseo's sheets show it; Paseo 0.19.1's
 * desktop toolbar clips it from view (see `MentionItem`).
 */
function MentionSuggestions({ theme, options, onSelect }: {
  theme: PluginTheme; options: MentionOption[]; onSelect(option: MentionOption): void;
}) {
  if (!options.length) return null;
  return (
    <ScrollView keyboardShouldPersistTaps="always" style={[
      { maxHeight: 176 },
      { position: "absolute", bottom: "100%", right: 0, width: 224, zIndex: 1,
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
export function contributeMentions(client: PluginClientContext) {
  /**
   * Reads one channel's roster for one composer: once at the start, then only on
   * demand, and never sooner than 30 s after the last read settled. `refresh`
   * reads when that time is up; `want(true)` keeps a read every 30 s until
   * `want(false)`; `retry` reads at once; `latest` waits for a read that runs.
   * Each resolves to the roster after its read. One read runs at a time. A
   * failed read keeps the last members and records its error. After `stop`,
   * nothing reads, publishes or waits.
   */
  function rosterReader(channel: string, publish: (roster: Roster) => void) {
    let stopped = false;
    let wanted = false;
    let cooldown: ReturnType<typeof setTimeout> | undefined;
    let pending: Promise<Roster> | null = null;
    let last: Roster = { channel, members: null, options: [], error: null };
    const read = async () => {
      clearTimeout(cooldown);
      cooldown = undefined;
      try {
        const { members } = await client.rpc(channelMembers, { channel });
        last = { channel, members, options: mentionOptions(members), error: null };
      } catch (error) {
        last = { ...last, error: describe(error) };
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
    const start = () => {
      const run = read();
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
  function useMembers(channel: string, active: boolean) {
    const [roster, setRoster] = useState<Roster | null>(null);
    const reader = useRef<ReturnType<typeof rosterReader> | null>(null);
    useEffect(() => {
      const current = rosterReader(channel, setRoster);
      reader.current = current;
      void current.retry();
      return () => current.stop();
    }, [channel]);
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
    };
  }

  /**
   * `@` mentions in a thread session's composer, for sessions `thread.open` recorded a channel on.
   *
   * Inline suggestions show inside Paseo's sheets. Paseo 0.19.1 mounts composer
   * items in the desktop toolbar when the composer is not compact and the toolbar has room. That
   * toolbar (`agent-controls-toolbar`, about 28 px tall) sets `overflow: "hidden"` ("Clips
   * pickers that run out of room."), so it clips the list above the item entirely. There, the
   * manual picker (`MentionPicker`, with the keyboard or a pointer) is the way to mention.
   * Paseo's own `@` file search also opens in that composer.
   *
   * A compact composer (a phone, or a narrow pane) mounts the items only inside its model sheet.
   * A toolbar without room keeps them mounted but hidden and unreachable, and shows another copy
   * in its features sheet, or in the model sheet when the controls fold. A sheet opens as a modal
   * over the composer, so its list shows only for an `@` token typed before it opened, and a tap
   * completes that token. In every layout the manual picker completes the token or inserts at the
   * cursor.
   *
   * `PluginComposerItemProps` gives only `layout.compact` (the form factor) and
   * `layout.platform`, so the plugin cannot tell the toolbar from a sheet. It draws the list in
   * both; the toolbar only hides it. Typeahead in every layout needs a public composer
   * completion API upstream: a selection getter and a completion slot that Paseo anchors to the
   * text input, unclipped.
   */
  function MentionItem({ theme }: PluginComposerItemProps) {
    const composer = useComposer();
    const channel = composer.agent.provider === PROVIDER ? composer.agent.metadata[CHANNEL_KEY] : undefined;
    if (typeof channel !== "string") return null;
    return <MentionControl key={channel} channel={channel} theme={theme} composer={composer} />;
  }

  function MentionControl({ channel, theme, composer }: {
    channel: string; theme: PluginTheme; composer: ReturnType<typeof useComposer>;
  }) {
    const typed = typedMention(composer.prompt);
    const { members, options, latest, refresh, retry } = useMembers(channel, typed !== null);
    const toast = useToast();
    const applyCompletion = async (next: string) => {
      composer.setPrompt(next);
      await composer.focus({ selection: { start: next.length, end: next.length } });
    };
    // Opening the list refreshes a roster older than 30 s, or retries a roster that never loaded.
    // A search typed meanwhile waits for that read. Paseo shows the list's loading and error states.
    const load = async (opening: boolean) => {
      const roster = await (!opening ? latest() : members ? refresh() : retry());
      if (!roster.members) throw new Error(`Channel members are not loaded: ${roster.error ?? "no answer yet"}`);
      return roster.options;
    };
    return (
      <View style={{ zIndex: typed ? 1 : undefined }}>
        <MentionSuggestions theme={theme} options={mentionSuggestions(options, typed, SHOWN_MEMBERS)}
          onSelect={(option) => {
            const next = completeMention(composer.prompt, option);
            if (next !== null) void applyCompletion(next).catch((error) => toast.error(describe(error)));
          }} />
        <MentionPicker options={options} load={load} onSelect={(option) => {
          const next = completeMention(composer.prompt, option);
          if (next !== null) return applyCompletion(next);
          // Inserts at the cursor. Without a selection getter, `mentionText` spaces it for the draft's end.
          composer.insertText(mentionText(option.text, composer.prompt));
        }} />
      </View>
    );
  }

  return client.addComposerItem({ id: "buzz-mention", Component: MentionItem });
}
