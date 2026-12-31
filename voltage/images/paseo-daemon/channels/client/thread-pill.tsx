import { LinkedGoal, type UseGoals } from "./linked-goals";
import type { PluginClientContext, PluginComposerPillItemProps, PluginComposerPillPopoverProps, PluginTheme } from "@getpaseo/plugin/client";
import { useComposers } from "@getpaseo/plugin/client";
import { ComposerPill, ScrollView } from "@getpaseo/plugin/client/ui";
import { useEffect, useState, useSyncExternalStore } from "react";
import { Pressable, StyleSheet, Text, View } from "react-native";
import { channelMembers, channelViewerRole, threadControl, threadState, type ActivitySnapshot, type InboxSnapshot, type ThreadSummary } from "../shared/contracts";
import { memberUri, mentionOptions, mentionText } from "../shared/threads.mjs";
import type { questionChoices } from "../shared/question-choices.mjs";
import { personColor } from "../shared/colors.mjs";
import {
  PAUSE_HELP, STALE_AFTER_SECS, VERIFY_MS, agentLine, pauseControl, pillStatus, questionLead, statusModel, verifyControl, visibility,
} from "../shared/thread-status.mjs";
import { useNowSecs } from "./clock";
import { useQuestionFocus } from "./open-thread";
import { threadOf, useRoute } from "./thread-view";

type Colors = PluginTheme["colors"];
type Route = { channel: string; root: string };
type Action = "stop" | "resume";
/** The viewer's own Pause or Resume of one thread. `sentAt` is in milliseconds. */
type Marker = NonNullable<ActivitySnapshot["marker"]>;
type Control = { marker?: Marker; action: Action; phase: "confirm" | "sending" | "sent" | "failed"; sentAt: number; message?: string };
type Read = { received?: number; failedAttempt?: Control; marker?: Marker; source: "loading" | "thread" | "unavailable"; thread: ThreadSummary | null; readAt: number | null; reason: string };

/** Reads of a thread after a control, when the snapshot does not hold it: bounded, then the verify deadline decides. */
const FOLLOW_UP_MS = [1_500, 8_000, 25_000];
const READ_MS = 30_000;

export function contributeThreadPill(client: PluginClientContext, useActivity: () => ActivitySnapshot | null, useInbox: () => InboxSnapshot | null, useGoals: UseGoals) {
  let disposed = false;
  const timers = new Set<ReturnType<typeof setTimeout>>();
  const intervals = new Set<ReturnType<typeof setInterval>>();
  const inFlight = new Set<string>();
  function later(fn: () => void, delay: number) {
    const timer = setTimeout(() => {
      timers.delete(timer);
      if (!disposed) fn();
    }, delay);
    timers.add(timer);
  }
  const controls = new Map<string, Control>();
  const lastResume = new Map<string, number>();
  const reads = new Map<string, Read>();
  // An incomplete snapshot cannot undo a complete observation, even if a
  // direct read started before that observation and finished afterwards.
  const complete = new Map<string, Marker>();
  const obsolete = (key: string, marker?: Marker) => {
    const latest = complete.get(key);
    return latest && marker && (latest.epoch !== marker.epoch || latest.sequence >= marker.sequence);
  };
  let version = 0;
  const listeners = new Set<() => void>();
  const notify = () => { version += 1; for (const listener of listeners) listener(); };
  const subscribe = (listener: () => void) => { listeners.add(listener); return () => { listeners.delete(listener); }; };
  const useStore = () => useSyncExternalStore(subscribe, () => version, () => version);
  const keyOf = (route: Route) => `${route.channel}/${route.root}`;

  /** Read a thread the snapshot does not hold (`thread.state`), and record what the read saw. */
  async function readThread(route: Route) {
    const key = keyOf(route);
    if (disposed || inFlight.has(key)) return;
    inFlight.add(key);
    const attempt = controls.get(key);
    if (!reads.has(key)) { reads.set(key, { source: "loading", thread: null, readAt: null, reason: "" }); notify(); }
    try {
      const result = await client.rpc(threadState, route);
      if (disposed || obsolete(key, result.marker)) return;
      reads.set(key, result.available && result.thread
        ? { source: "thread", thread: result.thread, marker: result.marker, readAt: Date.now(), received: performance.now(), reason: "" }
        : { source: "unavailable", thread: null, marker: result.marker, readAt: Date.now(), received: performance.now(), reason: result.reason ?? "unknown reason" });
    } catch (error) {
      if (disposed) return;
      const reason = error instanceof Error ? error.message : String(error);
      reads.set(key, { source: "unavailable", thread: null, failedAttempt: attempt, readAt: Date.now(), received: performance.now(), reason });
    } finally { inFlight.delete(key); }
    notify();
  }

  /** Send a Pause or Resume, then check the thread until it shows it or the deadline passes. */
  async function sendControl(route: Route, action: Action, quiet: boolean) {
    const key = keyOf(route);
    if (disposed) return;
    const sentAt = performance.now();
    controls.set(key, { action, phase: "sending", sentAt });
    notify();
    try {
      const { marker } = await client.rpc(threadControl, { ...route, action });
      // The server refreshes the snapshot at once; a quiet thread is read on its own.
      if (disposed) return;
      const sent = { action, phase: "sent" as const, marker, sentAt: performance.now() };
      controls.set(key, sent);
      if (action === "resume") lastResume.set(key, Math.floor(Date.now() / 1000));
      for (const delay of quiet ? FOLLOW_UP_MS : [25_000, 50_000]) later(() => { if (controls.get(key) === sent) void readThread(route); }, delay);
      later(notify, VERIFY_MS + 100);
    } catch (error) {
      if (disposed) return;
      controls.set(key, { action, phase: "failed", sentAt, message: error instanceof Error ? error.message : String(error) });
    }
    notify();
  }

  /** The channel roles of the route's members, for the guest marks. Empty until `channel.members` answers. */
  function useRoles(channel: string | null) {
    const [roles, setRoles] = useState<{ channel: string; options: ReturnType<typeof mentionOptions>; map: Map<string, string> } | null>(null);
    useEffect(() => {
      if (!channel || disposed) return;
      let current = true;
      client.rpc(channelMembers, { channel }).then(
        ({ members }) => { if (current && !disposed) setRoles({ channel, options: mentionOptions(members), map: new Map(members.map((member) => [member.pubkey, member.role])) }); },
        () => { if (current && !disposed) setRoles(null); },
      );
      return () => { current = false; };
    }, [channel]);
    return roles && roles.channel === channel ? roles : null;
  }

  const roleRequests = new Map<string, symbol>();
  function useViewerRole(channel: string | null) {
    const [result, setResult] = useState<{ channel: string; role: string | null } | null>(null);
    useEffect(() => {
      if (!channel || disposed) return;
      let current = true;
      const request = Symbol();
      roleRequests.set(channel, request);
      const apply = (role: string | null) => {
        if (disposed || roleRequests.get(channel) !== request) return;
        roleRequests.delete(channel);
        // Closing the sheet ends local updates, not a channel-wide revocation.
        if (!role || role === "guest") useGoals.revoke?.(channel);
        if (current) setResult({ channel, role });
      };
      client.rpc(channelViewerRole, { channel }).then(({ role }) => apply(role), () => apply(null));
      return () => { current = false; };
    }, [channel]);
    return result && result.channel === channel ? result.role : null;
  }

  /**
   * The live state of the Ghost Kitchen thread of `agentId`'s tab: the snapshot's
   * thread, or the thread read on its own when the snapshot does not hold
   * it. Null for a tab that is not a Ghost Kitchen thread session.
   */
  function useThreadStatus(agentId: string, open = false) {
    useStore();
    const route = useRoute(agentId);
    const goals = useGoals(agentId);
    const snapshot = useActivity();
    const inbox = useInbox();
    const nowSecs = useNowSecs();
    const focus = useQuestionFocus(route);
    const roster = useRoles(route?.channel ?? null);
    const role = useViewerRole(open && route ? route.channel : null);
    const summary = threadOf(snapshot, route);
    const key = route ? keyOf(route) : null;
    const current = snapshot?.marker;
    const prior = key ? complete.get(key) : undefined;
    // The daemon starts each feed at sequence one. An incomplete snapshot
    // preserves the last complete sequence within that feed.
    const floor = Math.max(
      prior && prior.epoch === current?.epoch ? prior.sequence : 0,
      summary?.pauseKnown && current ? current.sequence : 0,
    );
    useEffect(() => {
      if (disposed || !key || !current) return;
      const saved = complete.get(key);
      if (!saved || saved.epoch !== current.epoch || floor > saved.sequence) {
        complete.set(key, { epoch: current.epoch, sequence: floor });
      }
      if (obsolete(key, reads.get(key)?.marker)) reads.delete(key);
    }, [key, current?.epoch, floor]);
    const cached = key ? reads.get(key) : null;
    const expired = cached?.received != null && performance.now() - cached.received > STALE_AFTER_SECS * 1000;
    const superseded = cached?.marker && current && (cached.marker.epoch !== current.epoch || cached.marker.sequence <= floor);
    const read = expired || superseded ? null : cached;
    const newerRead = Boolean(read?.marker);
    const covered = summary?.pauseKnown && snapshot?.status === "live" && snapshot.refreshedAt != null
      && Date.now() - snapshot.refreshedAt <= STALE_AFTER_SECS * 1000;
    const fromSnapshot = covered && !newerRead ? summary : null;
    const loaded = snapshot?.refreshedAt != null;
    useEffect(() => {
      if (disposed || !route || covered || !loaded) return;
      const refresh = () => { void readThread(route); };
      refresh();
      const timer = setInterval(refresh, READ_MS);
      intervals.add(timer);
      return () => { clearInterval(timer); intervals.delete(timer); };
    }, [key, covered, loaded, snapshot?.status, snapshot?.marker?.epoch, snapshot?.marker?.sequence]);
    const control = key ? controls.get(key) ?? null : null;
    // Snapshot age affects display and polling. Only the feed marker orders
    // verification, even if the daemon wall clock is hours behind this app.
    const useSnapshot = summary?.pauseKnown && snapshot?.status === "live" && !newerRead;
    const evidence = useSnapshot ? summary : read?.thread;
    const marker = useSnapshot ? snapshot?.marker : read?.marker;
    // A transport failure cannot verify a send. A pre-send snapshot
    // cannot turn that failure into evidence that the action disagreed.
    const phase = verifyControl(control, [{
      marker, paused: evidence ? Boolean(evidence.paused) : null,
      failed: read?.failedAttempt === control,
    }], performance.now());
    // A subsequent control by another member must not revive a completed send.
    useEffect(() => {
      if (key && phase === "verified" && control && controls.get(key) === control) {
        controls.delete(key);
        notify();
      }
    }, [key, phase, control]);
    if (!route || !key) return null;
    const channel = snapshot?.channels.find((entry) => entry.channel === route.channel);
    const source = fromSnapshot ? "snapshot" : !loaded ? "loading" : read?.source ?? (expired ? "unavailable" : "loading");
    const thread = fromSnapshot ?? read?.thread ?? null;
    // The popover mounts with a fresh roster request on every open.
    // Until it returns, the earlier snapshot alone cannot authorize actions.
    const roles = new Map(roster?.map);
    // Profile requests can span multiple opens. Only the independent
    // signed roster read supplies the viewer's role in either direction.
    if (snapshot?.viewer && role != null) roles.set(snapshot.viewer, role);
    const canPost = channel?.canPost === true && role != null && role !== "guest";
    const model = statusModel(thread, {
      snapshot, source, readAt: read?.readAt ?? null, reason: read?.reason ?? (expired ? "last read is stale" : ""), viewer: snapshot?.viewer ?? null, nowSecs,
      inbox: inbox?.supported === true ? inbox.items : [], inboxLive: inbox?.status === "live", focus, roles, canPost, channel: route.channel,
    });
    const reason = read?.reason ?? "";
    // A fresh role read can revoke access before activity catches up.
    const visibleGoals = open && !canPost ? [] : goals;
    return { goals: visibleGoals, route, key, roster, role, model, control, phase, reason, lastResumeAt: lastResume.get(key) ?? null, nowSecs };
  }

  function QuestionReplies({ choices, name, colors, draft }: {
    choices: ReturnType<typeof questionChoices>; name: string; colors: Colors; draft: (answer?: string) => void;
  }) {
    const [review, setReview] = useState(false);
    if (!choices.length) return (
      <Button label="Reply" name={`Reply to ${name}`} hint={`Closes this and mentions ${name} in the composer`}
        colors={colors} onPress={() => draft()} />
    );
    if (!review) return (
      <Button label="Review answers" name={`Review answers for ${name}`} colors={colors} onPress={() => setReview(true)} />
    );
    return <View style={{ gap: 6 }}>
      <Text style={[styles.small, { color: colors.foregroundMuted }]}>Choose a draft to edit in the composer.</Text>
      {choices.map(({ label, answer, recommended }) => {
        const title = label + " · " + answer + (recommended ? " · Recommended" : "");
        return <Button key={label} label={title} name={`Draft reply to ${name} · ${title}`}
          colors={colors} primary={recommended} onPress={() => draft(answer)} />;
      })}
      <Button label="Write my own" name={`Write my own reply to ${name}`} colors={colors} onPress={() => draft()} />
    </View>;
  }

  function Button({ label, name, hint, onPress, colors, primary, danger, disabled, testID }: {
    label: string; name?: string; hint?: string; onPress: () => void; colors: Colors; primary?: boolean; danger?: boolean; disabled?: boolean; testID?: string;
  }) {
    return (
      <Pressable testID={testID} accessibilityRole="button" accessibilityLabel={name ?? label} accessibilityHint={hint}
        accessibilityState={{ disabled: Boolean(disabled) }} disabled={disabled} onPress={onPress}
        style={({ pressed }) => [styles.button, { borderColor: danger ? colors.statusWarning : colors.border, opacity: disabled ? 0.5 : pressed ? 0.65 : 1 },
          primary && { backgroundColor: colors.surface2 }]}>
        <Text accessible={false} style={[styles.buttonText, { color: colors.foreground }]}>{label}</Text>
      </Pressable>
    );
  }

  /**
   * The roster of the pill's thread, in a popover on wide layouts and a bottom
   * sheet on phones: who is here with their agents' states, every open
   * question with Reply, what the viewer may see, and the one place for a
   * confirmed Pause all or Resume.
   */
  function rosterPopover() {
    return function RosterPopover({ agentId, close, theme }: PluginComposerPillPopoverProps) {
      const status = useThreadStatus(agentId, true);
      const composers = typeof useComposers === "function" ? useComposers({ agentId }) : [];
      const [replyError, setReplyError] = useState<string | null>(null);
      if (!status) return null;
      const { colors } = theme;
      const { route, key, roster, role, model, control, phase, reason, lastResumeAt, nowSecs } = status;
      const confirming = control?.phase === "confirm" ? "confirm" : phase;
      const pause = role == null
        ? { status: "Posting permission unverified", button: null, tone: "muted", confirm: false }
        : pauseControl({ paused: model.paused, control, phase: confirming, reason, canPost: model.canPost, lastResumeAt, nowSecs });
      const unknown = model.source === "loading" || model.source === "unavailable";
      const quiet = model.source !== "snapshot";
      const fg = { color: colors.foreground };
      const muted = { color: colors.foregroundMuted };
      const reply = async (pubkey: string, answer = "") => {
        setReplyError(null);
        const [composer] = composers;
        if (!composer) { setReplyError("This Paseo app cannot reach the composer."); return; }
        try {
          const target = roster?.options.find((option) => option.id === pubkey)?.text ?? memberUri(pubkey);
          composer.insertText(mentionText(target, composer.prompt) + answer);
          close();
          await composer.focus();
        } catch (error) { setReplyError(error instanceof Error ? error.message : String(error)); }
      };
      const chips = [model.meeting ? "Meeting" : null, model.paused ? `Paused by ${model.paused.you ? "you" : model.paused.name}` : null].filter(Boolean) as string[];
      return (
        <ScrollView testID="buzz-thread-roster" style={styles.scroll} contentContainerStyle={styles.popover}>
          <View style={styles.row}>
            {/* The host titles the sheet "In this thread"; the popover starts with the counts. */}
            <Text accessibilityRole="header" style={[styles.title, fg]}>{model.counts}</Text>
            {chips.map((chip) => <Text key={chip} style={[styles.chip, { borderColor: colors.border }, fg]}>{chip}</Text>)}
          </View>
          {status.goals.filter((goal) => goal.mine).map((goal) => <LinkedGoal key={goal.childId} goal={goal} colors={colors} />)}
          <Text testID="buzz-thread-activity" style={[styles.line, muted]}>{model.activity}</Text>
          <View testID="buzz-thread-pause" style={[styles.pause, { borderColor: pause.confirm ? colors.statusWarning : colors.border }]}>
            {pause.status ? (
              <Text testID="buzz-thread-pause-status" accessibilityLiveRegion="polite"
                style={[styles.line, pause.tone === "warning" ? { color: colors.statusWarning } : fg]}>{pause.status}</Text>
            ) : null}
            {unknown ? null : pause.confirm ? (
              <>
                <Text style={[styles.small, muted]}>{PAUSE_HELP.pause}</Text>
                <View style={styles.row}>
                  <Button label="Pause all agents now" primary danger colors={colors} onPress={() => { void sendControl(route, "stop", quiet); }} />
                  <Button label="Cancel" colors={colors} onPress={() => { controls.delete(key); notify(); }} />
                </View>
              </>
            ) : pause.button ? (
              <Button testID="buzz-thread-pause-button" label={pause.button} primary danger={pause.button === "Pause all"} colors={colors} disabled={pause.disabled}
                name={pause.button === "Pause all" ? "Pause all agents in this thread" : "Resume the agents in this thread"}
                hint={pause.button === "Pause all" ? "Asks for confirmation first" : PAUSE_HELP.resume}
                onPress={() => {
                  if (pause.button === "Pause all") { controls.set(key, { action: "stop", phase: "confirm", sentAt: 0 }); notify(); }
                  else void sendControl(route, "resume", quiet);
                }} />
            ) : null}
            <Text style={[styles.small, muted]}>{model.paused ? PAUSE_HELP.resume : ""}</Text>
          </View>
          {model.questions.map((question) => (
            <View key={question.id} testID="buzz-thread-question"
              style={[styles.question, { borderLeftColor: personColor(question.asker.owner ?? question.asker.pubkey, colors, colors.border),
                backgroundColor: question.focused ? colors.surface2 : undefined }]}>
              <View>
                <Text style={[styles.lead, fg]}>{questionLead(question)}{question.focused ? <Text style={muted}> · from your mention</Text> : null}</Text>
                <Text style={[styles.line, fg]}>{question.text}</Text>
              </View>
              {question.owes.you && model.canPost ? (
                <QuestionReplies key={JSON.stringify([key, question.id, question.eventId, question.text, question.at, question.choices.length, model.fresh.stale])}
                  choices={model.fresh.stale ? [] : question.choices} name={question.asker.name} colors={colors}
                  draft={(answer) => { void reply(question.asker.pubkey, answer); }} />
              ) : null}
            </View>
          ))}
          {replyError ? <Text accessibilityLiveRegion="polite" style={[styles.line, { color: colors.statusWarning }]}>{replyError}</Text> : null}
          {status.goals.filter((goal) => !goal.mine).map((goal) => <LinkedGoal key={goal.childId} goal={goal} colors={colors} />)}
          {model.people.map((person) => (
            <View key={person.pubkey ?? "unverified"} style={styles.person}>
              <Text style={[styles.lead, fg]}>
                <Text accessible={false} style={{ color: personColor(person.pubkey, colors, colors.foregroundMuted) }}>● </Text>
                {person.you ? "You" : person.name}{person.guest ? " · guest, reads only" : ""}
              </Text>
              {person.agents.map((agent) => (
                <View key={agent.pubkey}>
                  <Text style={[styles.line, styles.indent, fg]}>{agentLine(agent, nowSecs)}</Text>
                  <Text style={[styles.small, styles.indent, muted]}>{visibility(agent, person)}</Text>
                </View>
              ))}
            </View>
          ))}
          <Text style={[styles.small, model.fresh.stale ? { color: colors.statusWarning } : muted]}>{model.fresh.line}</Text>
        </ScrollView>
      );
    };
  }

  /**
   * The "In this thread" composer pill (Paseo 0.21 `addComposerPillItem`). It
   * shows only on a tab whose session is a Ghost Kitchen thread, says that thread's
   * state at a glance, and opens its roster. Other tabs show nothing.
   */
  const Popover = rosterPopover();
  function ThreadPill({ agentId, openPopover }: PluginComposerPillItemProps) {
    const status = useThreadStatus(agentId);
    if (!status) return null;
    const { label, icon, title } = pillStatus(status.model, { phase: status.phase, control: status.control });
    const decision = status.goals.some((goal) => goal.mine);
    const hint = decision ? "Your decision" : status.goals.length ? "Goal" : "";
    return <ComposerPill icon={icon} label={decision ? "Your decision" : label} title={hint ? title + ", " + hint : title} onPress={() => openPopover(Popover)} />;
  }
  const remove = client.addComposerPillItem({ id: "buzz-thread", title: "In this thread", Component: ThreadPill });
  return () => {
    disposed = true;
    for (const timer of timers) clearTimeout(timer);
    for (const timer of intervals) clearInterval(timer);
    timers.clear(); intervals.clear(); listeners.clear();
    remove();
    // A stopped plugin keeps no thread state for the next start.
    for (const map of [controls, lastResume, reads, complete]) map.clear();
  };
}

const styles = StyleSheet.create({
  // The popover's height is the host's; the roster scrolls inside it, and the pause control comes first.
  scroll: { maxHeight: 560 },
  popover: { gap: 8, padding: 4, maxWidth: 520 },
  row: { flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: 6 },
  grow: { flex: 1, gap: 1 },
  title: { fontSize: 14, lineHeight: 20, fontWeight: "600" },
  chip: { borderWidth: 1, borderRadius: 4, paddingHorizontal: 6, fontSize: 11, lineHeight: 16 },
  line: { fontSize: 13, lineHeight: 18 },
  small: { fontSize: 12, lineHeight: 16 },
  lead: { fontSize: 13, lineHeight: 18, fontWeight: "600" },
  indent: { paddingLeft: 14 },
  question: { gap: 8, borderLeftWidth: 3, paddingLeft: 8, paddingVertical: 4, borderRadius: 4 },
  person: { gap: 2 },
  pause: { borderWidth: 1, borderRadius: 8, padding: 8, gap: 6 },
  button: { minHeight: 44, minWidth: 44, borderWidth: 1, borderRadius: 7, paddingHorizontal: 12, justifyContent: "center", alignSelf: "flex-start" },
  buttonText: { fontSize: 13, lineHeight: 18, fontWeight: "500" },
});
