import { randomUUID } from "node:crypto";
import { statSync } from "node:fs";
import { readFile } from "node:fs/promises";
import { freshness } from "../shared/thread-status.mjs";

// The grant publisher's read-only mount. The operator can point the daemon
// elsewhere, as it does ORDER_UP_SERVER_API; the harness uses a temp file.
const GRANTS = "/etc/paseo-buzz/order-up/linked-runs.json";
const key = /^[0-9a-f]{64}$/;
const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const line = /^[^<>\p{Cc}\p{Cf}\u2028\u2029]{1,280}$/u;
const opaque = /^[A-Za-z0-9._:-]{1,128}$/;
const terminal = new Set(["succeeded", "failed", "cancelled"]);
// The publisher sanitizes these viewer-specific fields upstream. Each one is
// a separate grant: an absent or invalid field stays null and is never
// reconstructed from the native run, its logs or its stage.
const safe = (value) => typeof value === "string" && value.length <= 280 && line.test(value) && !!value.trim() ? value : null;
// `waiting` means the run itself needs an answer. An open pull request is
// finished run work (`succeeded`); any review owed is separate evidence.
const states = new Map([
  ["queued", "pending"], ["coding", "running"], ["needs_you", "waiting"],
  ["failed", "failed"], ["interrupted", "failed"], ["cancelled", "cancelled"],
  ["closed", "cancelled"],
  ["done", "succeeded"], ["merged", "succeeded"], ["pr_open", "succeeded"],
  ["claiming", "pending"], ["preparing", "running"], ["packaging", "running"],
  ["verification_queued", "running"], ["checking", "running"], ["review_queued", "running"],
  ["reviewing", "running"], ["ready", "running"], ["publish_queued", "running"],
  ["publishing", "running"], ["publication_retry", "running"], ["publication_attention", "waiting"],
]);
const prLink = /^https:\/\/github\.com\/[A-Za-z0-9-]{1,39}\/(?!\.{1,2}\/)[A-Za-z0-9._-]{1,100}\/pull\/[1-9][0-9]{0,9}$/;
const commit = /^(?:[0-9a-f]{40}|[0-9a-f]{64})$/;

// The publisher verifies this against the pull request. Anything incomplete,
// contradicting the run's stage or owed by someone else is null: unknown never
// means that a review is needed.
function reviewEvidence(value, stage, owner) {
  if (!value || typeof value !== "object" || value.assignee !== owner) return null;
  const { state, merged, assignee, action, head, requestId } = value;
  const open = state === "open" && merged === false && stage === "pr_open";
  const closed = state === "closed" && typeof merged === "boolean" &&
    (stage === "pr_open" || stage === "done" || (stage === "merged" && merged) || (stage === "closed" && !merged));
  if (!(open || closed) || (action !== "review" && action !== "merge") ||
      typeof head !== "string" || !commit.test(head) ||
      typeof requestId !== "string" || !opaque.test(requestId)) return null;
  return { state, merged, assignee, action, head, requestId };
}

function trustedOrigin(value) {
  if (!/^https:\/\/[a-z0-9.-]+$/.test(value)) return null;
  try { return new URL(value).origin === value ? value : null; } catch { return null; }
}

// Only the hosted grant publisher can select runs. Never take a run ID,
// viewer, link, or permission from a client or session metadata.
export function createLinkedRuns({ owner, feed, speakers, cli, env = process.env,
  read: suppliedRead, request = (...args) => fetch(...args) }) {
  const api = env.ORDER_UP_SERVER_API;
  const file = env.ORDER_UP_LINKED_RUNS_FILE || GRANTS;
  const read = suppliedRead ?? (() => readFile(file, "utf8"));
  const origin = trustedOrigin(env.ORDER_UP_AUTHENTICATED_LOGBOOK_ORIGIN);
  const headers = { "X-Order-Up-Local": "1" };
  if (env.ORDER_UP_API_TOKEN) headers["X-Order-Up-Token"] = env.ORDER_UP_API_TOKEN;

  // An expired or foreign grant names nothing, for reads and decision coverage alike.
  const current = (grant) => grant?.version === 1 && grant.viewer === owner &&
    Number.isSafeInteger(grant.expiresAt) && grant.expiresAt > Date.now();

  const readRuns = async ({ parentId, channel, root, generation }, paseo, signal) => {
    if (signal?.aborted || api !== "http://127.0.0.1:8741") return null;
    try {
      const source = await read();
      const grant = JSON.parse(source);
      const valid = () => current(grant);
      if (!valid() || !Array.isArray(grant.links) || grant.links.length > 64) return null;
      const links = grant.links.filter((l) => l.parentId === parentId && l.channel === channel && l.root === root);
      if (!links.length || links.length > 8) return null;
      for (const field of ["handoffId", "runId", "childId"]) {
        // Check selected identities against the entire grant. Conflicts solely
        // between other routes cannot make this route ambiguous.
        if (links.some((link) => grant.links.filter((l) => l[field] === link[field]).length !== 1)) return null;
      }
      const authorized = async () => {
        if (signal?.aborted) return false;
        // Each pass needs a new joint decision. An older relay or CLI
        // cannot authorize a read through separate roster and grant queries.
        const nonce = randomUUID();
        const result = await cli(["--format", "json", "paseo", "linked-read",
          "--owner=" + owner, "--channel=" + channel, "--request=" + nonce], 10_000);
        if (result.code !== 0 || signal?.aborted) return false;
        const decision = JSON.parse(result.stdout);
        if (decision.allowed !== true || decision.owner !== owner ||
            decision.channel !== channel || decision.request !== nonce) return false;
        const route = await speakers.freshScope(parentId, paseo);
        return route.channel === channel && route.root === root &&
          await read() === source && !signal?.aborted && valid();
      };
      if (!await authorized()) return null;

      const rows = await Promise.all(links.map(async (link) => {
        const { handoffId, runId, childId, revision, goal, attempt } = link;
        if (typeof runId !== "string" || !uuid.test(runId) || typeof handoffId !== "string" || !key.test(handoffId) ||
            typeof childId !== "string" || !childId || typeof goal !== "string" || !goal.trim() || !line.test(goal) ||
            !Number.isSafeInteger(revision) || revision < 1 || !Number.isSafeInteger(attempt) || attempt < 1) return null;
        const deadline = AbortSignal.timeout(5000);
        const response = await request(api + "/api/v1/runs/" + runId, {
          method: "GET", headers, redirect: "error", signal: signal ? AbortSignal.any([deadline, signal]) : deadline,
        });
        if (!response.ok) return null;
        const { run } = await response.json();
        const asked = link.decision;
        const answerable = asked && typeof asked === "object" && asked.assignee === owner &&
          typeof asked.id === "string" && opaque.test(asked.id);
        // A run held at `ready` waits only when it asks this viewer something.
        const state = run.stage === "ready" && answerable ? "waiting" : states.get(run.stage);
        if (!state || run.id !== runId || run.attempt !== attempt || run.stage !== link.stage ||
            typeof run.updated !== "string" || run.updated !== link.updated) return null;
        const identity = { handoffId, runId, revision };
        const open = link.open === true && origin;
        // Only the assignee sees a decision, and only while the run waits.
        const decision = state === "waiting" && answerable
          ? { id: asked.id, assignee: owner, ...(safe(asked.question) ? { question: asked.question } : {}) } : null;
        const prUrl = typeof link.prUrl === "string" && prLink.test(link.prUrl) ? link.prUrl : null;
        const review = prUrl ? reviewEvidence(link.review, run.stage, owner) : null;
        return {
          binding: { ...identity, childId, attempt, ...(open ? { openOrigin: origin } : {}),
            ...(decision ? { decisionId: decision.id } : {}), prUrl, review },
          snapshot: {
            ...identity, version: 1, channel, root, goal, state, step: run.stage.replaceAll("_", " "),
            updatedAt: new Date(run.updated).toISOString(), decision,
            blocker: state === "waiting" ? safe(link.blocker) : null,
            outcome: terminal.has(state) ? safe(link.outcome) : null,
            allowedActions: open ? ["status", "open"] : ["status"],
            runLink: open ? origin + "/runs/" + runId : null,
          },
        };
      }));
      // Recheck both authorities after network I/O, even at equal revision.
      if (!await authorized()) return null;
      const activity = feed.current();
      if (activity.viewer !== owner || activity.status !== "live" || !activity.marker?.epoch ||
          freshness(activity, Date.now() / 1000).stale ||
          !activity.channels.some((c) => c.channel === channel && c.canPost === true)) return null;
      return { parentId, channel, root, generation, viewer: owner, epoch: activity.marker.epoch,
        bindings: rows.flatMap((row) => row ? [row.binding] : []),
        snapshots: rows.flatMap((row) => row ? [row.snapshot] : []) };
    } catch {
      // No stale fallback, native payloads or exception details cross the RPC.
      return null;
    }
  };
  readRuns.sourceAvailable = () => {
    if (api !== "http://127.0.0.1:8741") return false;
    if (suppliedRead) return true;
    try { return statSync(file).isFile(); } catch { return false; }
  };

  /** The activity event the app sees: it reads linked runs only while a source exists. */
  readRuns.announce = (snapshot) => ({ ...snapshot, linkedRunSource: readRuns.sourceAvailable() });

  /**
   * The owner's decisions the grant names, for the decision notifier: each
   * route as JSON `[parentId, channel, root]` and key as JSON `[runId,
   * decisionId, owner]`. Naming is not authorization; only a read authorizes.
   */
  readRuns.grantedDecisions = async () => {
    if (api !== "http://127.0.0.1:8741") return [];
    const grant = JSON.parse(await read());
    if (!current(grant) || !Array.isArray(grant.links)) return [];
    return grant.links.slice(0, 64).filter((l) => l?.decision?.assignee === owner).map((l) => ({
      route: JSON.stringify([l.parentId, l.channel, l.root]), key: JSON.stringify([l.runId, l.decision.id, owner]),
    }));
  };
  return readRuns;
}
