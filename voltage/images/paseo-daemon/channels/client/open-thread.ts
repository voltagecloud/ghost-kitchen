// Opening a Buzz thread from a surface that has no client navigation.
//
// Paseo gives workspace row items no `navigation`, so a row cannot open a
// session itself. It leaves a one-time request here and opens the Buzz
// mentions screen, whose props carry `navigation`; the screen takes the
// request once and opens the thread's session. A request the screen does not
// take within REQUEST_MS does not apply later, and a taken request is gone,
// so going back to the screen never opens the thread again.
import type { PluginOpenScreenInput } from "@getpaseo/plugin/client";
import { useSyncExternalStore } from "react";

/** The Buzz mentions screen: the inbox, and where a requested thread opens. */
export const INBOX_SCREEN = "inbox";

export type ThreadTarget = {
  channel: string;
  root: string;
  /** The thread's title, plain text, for the screen's progress and error lines. */
  title: string;
  /** The workspace directory `thread.open` falls back to when the root names none. */
  directory?: string;
  /** A live session bound to the thread: opened directly instead of `thread.open`. */
  agentId?: string | null;
  worker?: boolean;
} | {
  title: string;
  worker: true;
  /** Recheck a live delegation when opened, including on retry. */
  child: (current: boolean) => Promise<string>;
  hasRoute: boolean;
};

export type ThreadRequest = ThreadTarget & { at: number };

const REQUEST_MS = 10_000;
let pending: ThreadRequest | null = null;
const listeners = new Set<() => void>();
const notify = () => { for (const listener of listeners) listener(); };
const subscribe = (listener: () => void) => { listeners.add(listener); return () => { listeners.delete(listener); }; };
const read = () => pending;

/** Ask the Buzz mentions screen to open `request`'s thread, and open that screen. */
export function requestThread(openScreen: (input: PluginOpenScreenInput) => void, request: ThreadTarget) {
  pending = { ...request, at: Date.now() };
  const queued = pending;
  try {
    openScreen({ screenId: INBOX_SCREEN });
  } catch (error) {
    takeThreadRequest(queued);
    throw error;
  }
  notify();
}

/** Take `request` once: true only for the pending request, which is then gone. */
export function takeThreadRequest(request: ThreadRequest) {
  if (pending !== request) return false;
  pending = null;
  notify();
  return true;
}

/** The thread a surface asked to open in the last few seconds, or null. */
export function useThreadRequest() {
  const current = useSyncExternalStore(subscribe, read, read);
  return current && Date.now() - current.at < REQUEST_MS ? current : null;
}

/**
 * The question a member tapped in Buzz mentions: the mention's event in its
 * thread. Paseo has no API to scroll a session to a timeline item, so the
 * thread footer shows this question first, marked "from your mention", with
 * Reply. It stays until another mention is tapped.
 */
export type QuestionFocus = { channel: string; root: string; eventId: string };
let focused: QuestionFocus | null = null;
const readFocus = () => focused;

/** Record the mention a member is opening, before the session opens. */
export function focusQuestion(focus: QuestionFocus | null) {
  focused = focus;
  notify();
}

/**
 * The linked decision a notification opened. It highlights only while that
 * exact decision is still current and the viewer's own; a resolved, retired
 * or revoked decision matches nothing, so the highlight clears with it.
 */
export type DecisionFocus = { parentId: string; runId: string; decisionId: string };
let decisionFocus: DecisionFocus | null = null;
const readDecision = () => decisionFocus;

/** Record the decision a notification is opening, before its session opens. */
export function focusDecision(focus: DecisionFocus | null) {
  decisionFocus = focus;
  notify();
}

/** The notification-opened decision, or null. */
export function useDecisionFocus() {
  return useSyncExternalStore(subscribe, readDecision, readDecision);
}

/** The tapped mention's event id when it is in `route`'s thread, else null. */
export function useQuestionFocus(route: { channel: string; root: string } | null) {
  const current = useSyncExternalStore(subscribe, readFocus, readFocus);
  return current && route && current.channel === route.channel && current.root === route.root ? current.eventId : null;
}
