import type { PluginClientContext, PluginComposerPillItemProps, PluginComposerPillPopoverProps } from "@getpaseo/plugin/client";
import { ComposerPill } from "@getpaseo/plugin/client/ui";
import { useEffect, useState, useSyncExternalStore } from "react";
import { Pressable, StyleSheet, Text, View } from "react-native";
import type { z } from "zod";
import { chatShare, chatShareState } from "../shared/contracts";
import { requestThread } from "./open-thread";

type State = z.infer<typeof chatShareState.output>;
const REFRESH_MS = 15_000;

const listed = (names: string[]) => names.length < 2 ? names.join("") : `${names.slice(0, -1).join(", ")} and ${names.at(-1)}`;

/** Who can direct the assistant from a shared thread. */
export const directsText = (people: string[]) => people.length ? `${listed(people)} can answer and correct your assistant from the thread.` : "Only you can direct your assistant.";

/** The pill's words and the popover's explanation for one state. */
export function shareText(state: State) {
  const where = state.workspace ?? "this workspace";
  const directs = directsText(state.people);
  if (!state.shared) return { label: "Private", icon: "Lock", action: `Share with ${where}`,
    body: `Only you can see this chat. If you share it, your next messages and the assistant's answers are posted to a thread in ${where}, where everyone in the channel can read them. ${directs} Earlier messages and tool activity stay private.` };
  if (state.held) return { label: "Shared, waiting for you", icon: "Users", action: "Continue",
    body: `Your teammates and the assistant have gone back and forth for a while without you, so ${state.waiting} ${state.waiting === 1 ? "reply is" : "replies are"} waiting. Send a message or continue here.` };
  return { label: `Shared with ${where}`, icon: "Users", action: null,
    body: `New messages and answers are posted to a thread in ${where}. ${directs}${state.root ? "" : " Your next message starts the thread."}${state.others ? ` ${state.others} ${state.others === 1 ? "reply" : "replies"} from others did not reach the assistant.` : ""}` };
}

/** The Private or Shared pill of a personal assistant chat. Other tabs show nothing. */
export function contributeShareChat(client: PluginClientContext) {
  if (typeof client.addComposerPillItem !== "function") return () => {};
  const states = new Map<string, { state?: State; busy?: boolean; error?: string }>();
  const listeners = new Set<() => void>();
  let disposed = false, version = 0;
  const put = (agentId: string, next: object) => {
    if (disposed) return;
    states.set(agentId, { ...states.get(agentId), ...next });
    version += 1;
    for (const listener of listeners) listener();
  };
  const subscribe = (listener: () => void) => { listeners.add(listener); return () => { listeners.delete(listener); }; };
  const useEntry = (agentId: string) => { useSyncExternalStore(subscribe, () => version, () => version); return states.get(agentId); };
  const load = async (agentId: string) => {
    const before = states.get(agentId)?.state;
    try {
      const state = await client.rpc(chatShareState, { agentId });
      // A switch that finished during this read is newer.
      if (!states.get(agentId)?.busy && states.get(agentId)?.state === before) put(agentId, { state });
    } catch { /* Keep the last verified state; the next read retries. */ }
  };
  const change = async (agentId: string, shared: boolean) => {
    if (states.get(agentId)?.busy) return;
    put(agentId, { busy: true, error: undefined });
    try { put(agentId, { busy: false, state: await client.rpc(chatShare, { agentId, shared }) }); }
    catch (error) { put(agentId, { busy: false, error: error instanceof Error ? error.message : String(error) }); }
  };

  function Popover({ agentId, close, theme }: PluginComposerPillPopoverProps) {
    const entry = useEntry(agentId);
    const [openError, setOpenError] = useState(false);
    if (!entry?.state) return null;
    const { state, busy, error } = entry;
    const { colors } = theme;
    const { body, action } = shareText(state);
    const button = (label: string, onPress: () => void) => (
      <Pressable key={label} accessibilityRole="button" accessibilityLabel={label} accessibilityState={{ disabled: Boolean(busy) }} disabled={busy} onPress={onPress}
        style={({ pressed }) => [styles.button, { borderColor: colors.border, opacity: busy ? 0.5 : pressed ? 0.65 : 1 }]}>
        <Text accessible={false} style={[styles.buttonText, { color: colors.foreground }]}>{label}</Text>
      </Pressable>
    );
    return (
      <View testID="buzz-share-chat" style={styles.popover}>
        <Text style={[styles.line, { color: colors.foreground }]}>{body}</Text>
        {error ? <Text accessibilityRole="alert" style={[styles.line, { color: colors.statusWarning }]}>{error}</Text> : null}
        {openError ? <Text accessibilityRole="alert" style={[styles.line, { color: colors.statusWarning }]}>Could not open the thread. Try again.</Text> : null}
        <View style={styles.row}>
          {action ? button(action, () => { void change(agentId, true); }) : null}
          {state.shared && state.channel && state.root ? button("Open thread", () => {
            try {
              requestThread((input) => client.openScreen(input), { channel: state.channel!, root: state.root!, title: "Shared chat" });
              close();
            } catch { setOpenError(true); }
          }) : null}
          {state.shared ? button("Make private", () => { void change(agentId, false); }) : null}
        </View>
      </View>
    );
  }

  function SharePill({ agentId, openPopover }: PluginComposerPillItemProps) {
    const entry = useEntry(agentId);
    useEffect(() => {
      void load(agentId);
      const timer = setInterval(() => { void load(agentId); }, REFRESH_MS);
      return () => clearInterval(timer);
    }, [agentId]);
    if (!entry?.state || (!entry.state.available && !entry.state.shared)) return null;
    const { label, icon } = shareText(entry.state);
    return <ComposerPill icon={icon} label={label} title={label} onPress={() => openPopover(Popover)} />;
  }
  const remove = client.addComposerPillItem({ id: "buzz-share-chat", title: "Share this chat", Component: SharePill });
  return () => { disposed = true; remove(); states.clear(); listeners.clear(); };
}

const styles = StyleSheet.create({
  popover: { gap: 10, padding: 4, maxWidth: 420 },
  row: { flexDirection: "row", flexWrap: "wrap", gap: 8 },
  line: { fontSize: 13, lineHeight: 18 },
  button: { minHeight: 44, borderWidth: 1, borderRadius: 7, paddingHorizontal: 12, justifyContent: "center" },
  buttonText: { fontSize: 13, lineHeight: 18, fontWeight: "500" },
});
