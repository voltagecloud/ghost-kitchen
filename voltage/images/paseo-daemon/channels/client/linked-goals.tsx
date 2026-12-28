import type { PluginTheme } from "@getpaseo/plugin/client";
import { useLayoutEffect, useRef, useSyncExternalStore } from "react";
import { Pressable, Text, View } from "react-native";
import { z } from "zod";
import { freshness } from "../shared/thread-status.mjs";
import type { ActivitySnapshot } from "../shared/contracts";

const key = z.string().regex(/^[0-9a-f]{64}$/);
const uuid = z.string().uuid();
const line = z.string().min(1).max(280).regex(/^[^<>\p{Cc}\p{Cf}\u2028\u2029]+$/u).refine((s) => !!s.trim());
const snapshot = z.object({
  version: z.literal(1), handoffId: key, channel: uuid, root: key,
  runId: uuid.nullable(), revision: z.number().int().positive().safe(),
  state: z.enum(["pending", "running", "waiting", "succeeded", "failed", "cancelled"]),
  goal: line, step: line, updatedAt: z.string().datetime({ offset: true }),
  blocker: line.nullable(), outcome: line.nullable(),
  allowedActions: z.array(z.string()), runLink: z.string().nullish(),
  decision: z.object({ id: line, assignee: key, question: z.unknown() }).nullable(),
});

type Route = { channel: string; root: string };
type Binding = {
  childId: string; handoffId: string; runId: string | null; revision: number; attempt: number;
  // Independent grants from the current authenticated read, never from row data.
  decisionId?: string;
  prUrl?: string | null;
  review?: {
    state: "open" | "closed"; merged: boolean; assignee: string; action: "review" | "merge";
    head: string; requestId: string;
  } | null;
  openOrigin?: string;
  recheckAndOpen?: (stillAllowed: () => boolean) => void;
};

/** One complete, currently authorized read. The source must invalidate on
 * permission changes and pin each binding to the latest confirmed revision. */
export type GoalRead = Route & {
  checking?: boolean;
  viewer: string; parentId: string; epoch: string; generation: number; bindings: Binding[]; snapshots: unknown[];
};

function uniqueBinding({ childId, handoffId, runId }: Binding, bindings: Binding[]) {
  return bindings.filter((other) => other.childId === childId || other.handoffId === handoffId ||
    (runId && other.runId === runId)).length === 1;
}

const maxHandoffs = 1024;
const maxRetiredDecisions = 64;

// Kept for one client registration, never containing a grant, URL or question.
// Stop admitting new identities at capacity instead of evicting a replay fence.
export function goalHistory() {
  type Seen = Pick<Binding, "childId" | "runId" | "attempt" | "revision" | "decisionId">;
  return new Map<string, Seen & { state: z.infer<typeof snapshot>["state"]; retired: Set<string> }>();
}

export function goalReads(
  reread: (input: Route & { parentId: string; generation: number }) => Promise<GoalRead | null>,
  open: (url: string) => void,
  latest = goalHistory(),
) {
  let serial = 0;
  let refreshing = false;
  // Activity reads replace each other. An Open is a separate intent which
  // must match every published refresh as well as its authorization reply.
  let intent: ((read: GoalRead) => string | null | undefined) | undefined;
  let wake: (() => void) | undefined;
  let current: GoalRead | null = null;
  const listeners = new Set<() => void>();
  const subscribe = (listener: () => void) => {
    listeners.add(listener);
    return () => listeners.delete(listener);
  };
  const get = () => current;
  const waitForRefresh = () => new Promise<void>((resolve) => { wake = resolve; });
  const notify = () => {
    for (const listener of listeners) listener();
  };
  const publish = (read: GoalRead | null) => {
    refreshing = false;
    if (intent && (!read || !intent(read))) intent = undefined;
    current = read && { ...read, checking: !!intent };
    wake?.();
    wake = undefined;
    notify();
    return current ?? undefined;
  };
  function begin() {
    refreshing = true;
    const request = ++serial;
    return (read: GoalRead | null): GoalRead | undefined => {
      if (request !== serial) return;
      serial++;
      // Filtering a stale duplicate must never make an ambiguous join valid.
      if (!read || read.bindings.some((binding) => !uniqueBinding(binding, read.bindings))) return publish(null);
      const bindings = read.bindings.flatMap((binding) => {
        const { childId, handoffId, runId, attempt, revision } = binding;
        const id = JSON.stringify([read.viewer, read.parentId, read.channel, read.root, handoffId]);
        const previous = latest.get(id);
        if (!previous && latest.size >= maxHandoffs) return [];
        if (!Number.isSafeInteger(attempt) || attempt < 1 || !Number.isSafeInteger(revision) || revision < 1 ||
            (previous && (previous.childId !== childId || (previous.runId && previous.runId !== runId) ||
              attempt < previous.attempt || revision < previous.revision ||
              (attempt > previous.attempt && revision === previous.revision)))) return [];
        const retired = previous?.retired ?? new Set<string>();
        // A missing grant can be temporary. Retire only on an attempt
        // change, a different decision, or confirmed progress past waiting.
        const row = boundSnapshot(read, binding);
        if (!row) return [];
        // Permissions can change at equal revision. Run state cannot, and a
        // terminal attempt can only be superseded by a new attempt.
        if (previous && row.state !== previous.state &&
            (revision === previous.revision || (attempt === previous.attempt &&
              ["succeeded", "failed", "cancelled"].includes(previous.state)))) return [];
        const resolved = row.state !== "waiting";
        if (retired.size < maxRetiredDecisions && previous?.decisionId && (attempt > previous.attempt || resolved ||
            (binding.decisionId && previous.decisionId !== binding.decisionId))) retired.add(previous.decisionId);
        const decisionId = retired.size < maxRetiredDecisions && binding.decisionId && !retired.has(binding.decisionId) ? binding.decisionId : undefined;
        const remembered = decisionId ?? (previous?.decisionId && !retired.has(previous.decisionId) ? previous.decisionId : undefined);
        latest.set(id, { childId, runId, attempt, revision, state: row.state, decisionId: remembered, retired });
        const recheckAndOpen = async (stillAllowed: () => boolean) => {
          if (!stillAllowed() || !current || current.checking ||
              !current.bindings.some((b) => b.recheckAndOpen === recheckAndOpen)) return;
          const { parentId, channel, root, generation, viewer, epoch } = read;
          const sameScope = (next: GoalRead) => next.viewer === viewer && next.epoch === epoch &&
            next.generation === generation && next.parentId === parentId && next.channel === channel && next.root === root;
          const exactUrl = (next: GoalRead) => {
            const grant = next.bindings.find((b) => b.childId === childId && b.handoffId === handoffId &&
              b.runId === runId && b.attempt === attempt && b.revision === revision && b.openOrigin === binding.openOrigin);
            return grant && sameScope(next) && permittedUrl(next, grant);
          };
          if (!exactUrl(current)) return;
          intent = exactUrl;
          current = { ...current, checking: true };
          notify();
          try {
            while (refreshing && intent === exactUrl) await waitForRefresh();
            if (intent !== exactUrl || !stillAllowed()) return;
            const before = serial;
            let fresh: GoalRead | null;
            try { fresh = await reread({ parentId, channel, root, generation }); }
            catch { fresh = null; }
            if (intent !== exactUrl) return;
            if (!fresh || !sameScope(fresh) || fresh.bindings.some((b) => !uniqueBinding(b, fresh.bindings))) {
              begin()(null);
              return;
            }
            // A newer refresh owns the displayed data. Never overwrite it
            // with a slower authorization response, even at equal revision.
            if (before === serial) begin()(fresh);
            else if (!exactUrl(fresh)) {
              begin()(null);
              return;
            }
            while (refreshing && intent === exactUrl) await waitForRefresh();
            const url = current && exactUrl(current);
            if (intent === exactUrl && url && stillAllowed()) open(url);
          } finally {
            if (intent === exactUrl) {
              intent = undefined;
              if (current) current = { ...current, checking: false };
              notify();
            }
          }
        };
        return [{ ...binding, decisionId, recheckAndOpen }];
      });
      return publish({ ...read, bindings });
    };
  }
  function useRead() {
    return useSyncExternalStore(subscribe, get, get);
  }
  useRead.revoke = (channel: string) => {
    if (current?.channel === channel) begin()(null);
  };
  return { begin, useRead, subscribe, get };
}

function boundSnapshot(read: GoalRead, binding: Binding) {
  const { runId, handoffId, revision } = binding;
  const rows = read.snapshots.filter((s) => (s as Binding | null)?.handoffId === handoffId ||
    (runId && (s as Binding | null)?.runId === runId));
  const row = snapshot.safeParse(rows[0]);
  if (rows.length !== 1 || !row.success) return null;
  const s = row.data;
  return s.handoffId === handoffId && s.runId === runId && s.channel === read.channel && s.root === read.root &&
    s.revision === revision && s.allowedActions.includes("status") && (runId || s.state === "pending") ? s : null;
}

function permittedUrl(read: GoalRead, binding: Binding) {
  const { runId, openOrigin } = binding;
  if (!runId || !openOrigin || !/^https:\/\/[a-z0-9.-]+$/.test(openOrigin)) return null;
  const row = boundSnapshot(read, binding);
  const url = openOrigin + "/runs/" + runId;
  return row?.allowedActions.includes("open") && row.runLink === url ? url : null;
}

/** Pure replacement, including on equal revisions. Do not retain private fields across renders. */
export function linkedGoals(parentId: string, route: Route | null, activity: ActivitySnapshot | null, read: GoalRead | null, nowSecs: number) {
  if (!read || !route || !activity?.viewer || activity.status !== "live" ||
      freshness(activity, nowSecs).stale || !activity.marker?.epoch || activity.marker.epoch !== read.epoch ||
      !key.safeParse(read.viewer).success || read.viewer !== activity.viewer || read.parentId !== parentId ||
      read.channel !== route.channel || read.root !== route.root) return [];

  const member = activity.channels.find((c) => c.channel === route.channel);
  if (member?.canPost !== true) return [];
  return read.bindings.flatMap((binding) => {
    const { childId, runId, recheckAndOpen } = binding;
    if (!childId || !uniqueBinding(binding, read.bindings)) return [];
    const s = boundSnapshot(read, binding);
    if (!s) return [];
    const mine = !!runId && s.state === "waiting" && s.decision?.assignee === read.viewer &&
      s.decision.id === binding.decisionId;
    const question = mine ? line.safeParse(s.decision?.question) : null;
    const canOpen = recheckAndOpen && permittedUrl(read, binding);
    return [{ childId, runId, decisionId: mine ? binding.decisionId ?? null : null, mine, checking: read.checking,
      question: question?.success ? question.data : null,
      open: canOpen ? recheckAndOpen : null, state: s.state, goal: s.goal, step: s.step,
      updatedAt: s.updatedAt, blocker: s.blocker, outcome: s.outcome }];
  }).sort((a, b) => Number(b.mine) - Number(a.mine));
}

type Goal = Omit<ReturnType<typeof linkedGoals>[number], "open"> & {
  open: ((mounted: () => boolean) => void) | null;
  /** The decision a notification opened, still current and the viewer's own. */
  focused?: boolean;
};
export type UseGoals = {
  (parentId: string): Goal[];
  revoke?: (channel: string) => void;
};

// OrderUp stays off until an authenticated projection source is available.
export const useLinkedGoals: UseGoals = () => [];

const STATE_WORDS = {
  pending: "Queued", running: "Running", waiting: "Waiting", succeeded: "Done", failed: "Failed", cancelled: "Cancelled",
} as const;
const updated = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "short" });

/** Plain text a screen reader reads once for the whole goal; the Open run link stays a separate stop. */
export function goalSummary(goal: Pick<Goal, "mine" | "focused" | "state" | "goal" | "question" | "step" | "blocker" | "outcome" | "updatedAt">) {
  const when = new Date(goal.updatedAt);
  return [
    goal.mine ? "Your decision" : "Linked run",
    goal.focused ? "opened from your notification" : null,
    goal.goal,
    goal.question ? "Question: " + goal.question : null,
    "Status: " + STATE_WORDS[goal.state],
    "Step: " + goal.step,
    goal.blocker ? "Blocked: " + goal.blocker : null,
    goal.outcome ? "Outcome: " + goal.outcome : null,
    Number.isFinite(when.getTime()) ? "Updated " + updated.format(when) : null,
  ].filter(Boolean).join(". ");
}

/** Shared by the native card and Paseo's responsive roster popover/sheet. */
export function LinkedGoal({ goal, colors }: { goal: Goal; colors: PluginTheme["colors"] }) {
  const mounted = useRef(false);
  useLayoutEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);
  const text = { color: colors.foreground, fontSize: 13, lineHeight: 18 };
  const muted = { color: colors.foregroundMuted, fontSize: 12, lineHeight: 16 };
  const when = new Date(goal.updatedAt);
  const warn = goal.mine || goal.state === "failed";
  return (
    <View testID={goal.focused ? "buzz-linked-goal-focused" : "buzz-linked-goal"}
      style={{ backgroundColor: colors.surface2, padding: 10, borderRadius: 8, gap: 4,
        borderLeftWidth: 3, borderLeftColor: goal.focused || goal.mine ? colors.statusWarning : colors.border }}>
      <View accessible accessibilityLabel={goalSummary(goal)} style={{ gap: 4 }}>
        <Text style={[muted, warn ? { color: colors.statusWarning } : null, { fontWeight: "600" }]}>
          {(goal.mine ? "Your decision" : "Linked run") + " · " + STATE_WORDS[goal.state]}
          {goal.focused ? <Text style={muted}> · from your notification</Text> : null}
        </Text>
        <Text style={[text, { fontWeight: "600" }]}>{goal.goal}</Text>
        {goal.question ? <Text style={text}>{goal.question}</Text> : null}
        <Text style={text}>Step · {goal.step}</Text>
        {goal.blocker ? <Text style={text}>Blocked · {goal.blocker}</Text> : null}
        {goal.outcome ? <Text style={text}>Outcome · {goal.outcome}</Text> : null}
        {Number.isFinite(when.getTime()) ? <Text style={muted}>Updated {updated.format(when)}</Text> : null}
      </View>
      {goal.open ? (
        <Pressable testID="buzz-linked-goal-open" accessibilityRole="link" accessibilityLabel={goal.checking ? "Checking run access" : "Open run: " + goal.goal}
          disabled={!!goal.checking} accessibilityState={{ busy: !!goal.checking, disabled: !!goal.checking }}
          onPress={() => goal.open?.(() => mounted.current)}
          style={{ minHeight: 44, minWidth: 44, justifyContent: "center", alignSelf: "flex-start" }}>
          <Text accessible={false} style={[text, { textDecorationLine: "underline" }]}>{goal.checking ? "Checking…" : "Open run"}</Text>
        </Pressable>
      ) : null}
    </View>
  );
}
