import type { PluginClientContext } from "@getpaseo/plugin/client";
import { useComposer, useNewWorkspace } from "@getpaseo/plugin/client";
import { ComposerPill, Modal } from "@getpaseo/plugin/client/ui";
import { useEffect, useState, useSyncExternalStore } from "react";
import { Pressable, StyleSheet, Text, View } from "react-native";
import type { z } from "zod";
import { chatShareOffer } from "../shared/contracts";
import { isNativeAssistant, SHARE_KEY, VISIT_KEY } from "../shared/share-new.mjs";
import { directsText } from "./share-chat";
import { requestId } from "./workspace-request";

type Offer = z.infer<typeof chatShareOffer.output>;
/** The choice as the composer keeps it and sends it with the agent it creates. */
type Choice = { visit: string; channel: string; provider: string; workspace: string; people: string[] };
/** The New workspace screen now: what the composer item cannot read itself. */
type Screen = { projectId: string | null; local: boolean; visit: string | null };

const audience = (workspace: string, people: string[]) =>
  `Everyone in the ${workspace} channel can read this chat: your messages and the assistant's answers are posted to a thread there. ${directsText(people)} Tool activity and reasoning stay private.`;

const KEPT = "This draft will be sent as a private chat. To share it, use the Private pill of the chat after you send it.";

/**
 * The Private or Shared choice of the New workspace screen. Paseo gives the
 * project to a New workspace item and the provider to a composer item, so the
 * first publishes the screen and the second holds the choice.
 */
export function contributeShareNewChat(client: PluginClientContext) {
  if (typeof client.addNewWorkspaceItem !== "function" || typeof client.addComposerItem !== "function") return () => {};
  let screen: Screen | null = null;
  let chosen: (Choice & { projectId: string }) | null = null;
  const listeners = new Set<() => void>();
  const subscribe = (listener: () => void) => { listeners.add(listener); return () => { listeners.delete(listener); }; };
  const notify = () => { for (const listener of listeners) listener(); };
  const useScreen = () => useSyncExternalStore(subscribe, () => screen, () => screen);
  const useChosen = () => useSyncExternalStore(subscribe, () => chosen, () => chosen);
  const choose = (next: typeof chosen) => {
    if (JSON.stringify(next) === JSON.stringify(chosen)) return;
    chosen = next;
    notify();
  };

  /**
   * Publishes the screen. On a phone the choice sits in the composer's sheet,
   * so a Shared chat is repeated here, where it stays in sight.
   */
  function NewWorkspaceVisit({ theme, layout }: { theme: { colors: { foregroundMuted: string } }; layout: { compact: boolean } }) {
    const setup = useNewWorkspace();
    const projectId = setup.project?.id ?? null;
    const local = setup.isolation === "local";
    // New on each visit and project change, so an earlier choice never matches.
    const [current, setCurrent] = useState(() => ({ projectId, visit: requestId() }));
    if (current.projectId !== projectId) setCurrent({ projectId, visit: requestId() });
    const stored = setup.metadata[VISIT_KEY];
    useEffect(() => {
      // A host without workspace metadata cannot offer Shared.
      if (stored !== current.visit) setup.setMetadata({ [VISIT_KEY]: current.visit }).catch(() => {});
    }, [stored, current.visit]);
    const visit = stored === current.visit ? current.visit : null;
    useEffect(() => { screen = { projectId, local, visit }; notify(); }, [projectId, local, visit]);
    useEffect(() => () => { screen = null; chosen = null; notify(); }, []);
    const shared = useChosen();
    if (!layout.compact || !shared || !local || shared.visit !== visit || shared.projectId !== projectId) return null;
    // This item cannot read the provider, and the composer item that can is closed with its sheet.
    return <Text testID="buzz-share-new-audience" style={[styles.line, { color: theme.colors.foregroundMuted }]}>Shared with {shared.workspace}. {audience(shared.workspace, shared.people)} This choice is for the provider you made it with: with another one, your message is not sent.</Text>;
  }

  function ShareChoice({ theme }: { theme: { colors: { foreground: string; border: string; statusWarning: string } } }) {
    const composer = useComposer();
    const state = useScreen();
    const [open, setOpen] = useState(false);
    const [error, setError] = useState("");
    const creating = composer.context === "new-workspace";
    const provider = composer.agent.provider;
    const choice = composer.agent.metadata[SHARE_KEY] as Choice | undefined;
    const projectId = creating && state?.local ? state.projectId : null;
    const key = projectId && provider ? JSON.stringify([projectId, provider]) : null;
    const [read, setRead] = useState<{ key: string; offer: Offer } | null>(null);
    useEffect(() => {
      if (!key || !projectId || !provider) return;
      let live = true;
      // A failed read offers nothing: the chat stays private.
      client.rpc(chatShareOffer, { projectId, provider }).then((offer) => { if (live) setRead({ key, offer }); }, () => {});
      return () => { live = false; };
    }, [key]);
    const offer = key && read?.key === key ? read.offer : null;

    // The choice holds only for the visit, project and provider it was made for.
    const stale = Boolean(choice && (
      (provider && choice.provider !== provider)
      || (creating && state && (!state.local || (state.visit && choice.visit !== state.visit)))
      || (offer && offer.channel !== choice.channel)));
    useEffect(() => {
      if (stale) composer.setMetadata({ [SHARE_KEY]: null }).catch(() => {});
    }, [stale]);
    const shared = Boolean(choice && !stale && (!creating || (offer && choice.visit === state?.visit)));
    useEffect(() => {
      // While the offer loads, the screen keeps what it already shows.
      if (creating && projectId && (offer || !choice || stale)) choose(shared && choice ? { ...choice, projectId } : null);
    }, [creating, projectId, offer, stale, shared, choice?.channel, choice?.visit]);

    // A draft in a workspace can have lost its choice to a reload, so it says it is Private.
    const kept = composer.context === "draft" && !shared && isNativeAssistant(provider);
    const available = creating ? Boolean(offer?.available && state?.visit) : shared || kept;
    if (composer.context === "agent" || !available) return null;
    const workspace = (shared ? choice?.workspace : offer?.workspace) ?? "this workspace";
    const people = (shared ? choice?.people : offer?.people) ?? [];
    const label = shared ? `Shared with ${workspace}` : "Private";
    const set = (next: Choice | null) => {
      setError("");
      composer.setMetadata({ [SHARE_KEY]: next }).then(() => setOpen(false), (failure) => setError(failure instanceof Error ? failure.message : String(failure)));
    };
    const option = (title: string, selected: boolean, onPress: () => void) => (
      <Pressable accessibilityRole="button" accessibilityLabel={title} accessibilityState={{ selected }} onPress={onPress}
        style={({ pressed }) => [styles.button, { borderColor: selected ? theme.colors.foreground : theme.colors.border, opacity: pressed ? 0.65 : 1 }]}>
        <Text accessible={false} style={[styles.buttonText, { color: theme.colors.foreground }]}>{title}</Text>
      </Pressable>
    );
    return (
      <View testID="buzz-share-new-chat">
        <ComposerPill icon={shared ? "Users" : "Lock"} label={label} title={label} onPress={() => setOpen(true)} />
        {open ? (
          <Modal title="Who can see this chat" open onOpenChange={setOpen}>
            <Modal.Content>
              <Text style={[styles.line, { color: theme.colors.foreground }]}>Private: only you can see this chat.</Text>
              <Text style={[styles.line, { color: theme.colors.foreground }]}>{kept ? KEPT : `Shared with ${workspace}: ${audience(workspace, people)}`}</Text>
              {error ? <Text accessibilityRole="alert" style={[styles.line, { color: theme.colors.statusWarning }]}>{error}</Text> : null}
              {kept ? null : <View style={styles.row}>
                {option("Private", !shared, () => set(null))}
                {option(`Shared with ${workspace}`, shared, () => {
                  if (!creating) { setOpen(false); return; }
                  if (offer?.channel && state?.visit && provider) set({ visit: state.visit, channel: offer.channel, provider, workspace, people });
                })}
              </View>}
            </Modal.Content>
          </Modal>
        ) : null}
      </View>
    );
  }

  const removals = [
    client.addNewWorkspaceItem({ id: "buzz-share-new-chat", Component: NewWorkspaceVisit }),
    client.addComposerItem({ id: "buzz-share-new-chat", Component: ShareChoice }),
  ];
  return () => { for (const remove of removals) remove(); listeners.clear(); screen = null; chosen = null; };
}

const styles = StyleSheet.create({
  row: { flexDirection: "row", flexWrap: "wrap", gap: 8 },
  line: { fontSize: 13, lineHeight: 18 },
  button: { minHeight: 44, borderWidth: 1, borderRadius: 7, paddingHorizontal: 12, justifyContent: "center" },
  buttonText: { fontSize: 13, lineHeight: 18, fontWeight: "500" },
});
