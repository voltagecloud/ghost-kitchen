import assert from "node:assert/strict";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";
import { createLinkedRuns } from "./channels/server/linked-runs.mjs";
import { buildGhostKitchenCatchupBoard } from "./channels/shared/catchup-board.mjs";

const owner = "a".repeat(64);
const channel = "11111111-1111-4111-8111-111111111111";
const root = "b".repeat(64);
const input = { channel, root, parentId: "parent", generation: 1 };
const origin = "https://logbook.example.org";

function fixture(logbook = origin, viewer = owner) {
  const link = { parentId: input.parentId, channel, root, handoffId: "c".repeat(64), childId: "child", goal: "Sample",
    runId: "22222222-2222-4222-8222-222222222222", attempt: 1, revision: 4, open: true,
    stage: "failed", updated: "2026-01-01T01:00:00Z" };
  const grant = { version: 1, viewer, expiresAt: Date.now() + 60000, links: [link] };
  const run = { id: link.runId, stage: link.stage, attempt: 1, updated: link.updated, summary: "PRIVATE" };
  const activity = { viewer, refreshedAt: Date.now(), status: "live",
    marker: { epoch: "first" }, channels: [{ channel, canPost: true }] };
  const f = { grant, link, activity, run, calls: [], role: "member", route: { channel, root } };
  f.read = createLinkedRuns({
    owner: viewer, read: async () => JSON.stringify(f.grant),
    env: { ORDER_UP_SERVER_API: "http://127.0.0.1:8741", ORDER_UP_AUTHENTICATED_LOGBOOK_ORIGIN: logbook },
    feed: { current: () => activity, viewerRole: async () => "member" },
    cli: async (args) => {
      const nonce = args[6].slice("--request=".length);
      assert.deepEqual(args, ["--format", "json", "paseo", "linked-read",
        "--owner=" + viewer, "--channel=" + channel, "--request=" + nonce]);
      await f.onDecision?.();
      const allowed = !f.revoked && !f.inactive && f.role === "member" && !f.gatewayGuest && !f.archived;
      const decision = { owner: viewer, channel, request: nonce, allowed, ...f.override };
      f.last = decision;
      return { code: f.unsupported ? 1 : 0, stdout: JSON.stringify(decision) };
    },
    speakers: { freshScope: async () => { await f.onScope?.(); return f.route; } },
    request: async (url, options) => {
      f.calls.push([url, options.method, options.redirect]);
      f.during?.(options.signal);
      if (f.forbidden) return new Response("PRIVATE", { status: 403 });
      return Response.json({ run, transitions: ["PRIVATE"] });
    },
  });
  return f;
}

for (const first of ["route", "grant"]) {
  test(first + " arrives first, repeated reads never dispatch or expose private detail", async () => {
    const f = fixture();
    f[first] = null;
    assert.equal(await f.read(input), null);
    assert.equal(f.calls.length, 0);
    f[first] = fixture()[first];
    const result = await f.read(input);
    assert.equal(result.bindings.length, 1);
    assert.equal(result.bindings[0].openOrigin, origin);
    assert.equal(result.snapshots[0].runLink, origin + "/runs/" + f.run.id);
    assert.ok(!JSON.stringify(result).includes("PRIVATE"));
    assert.deepEqual(await f.read(input), result);
    assert.deepEqual(f.calls, Array(2).fill(["http://127.0.0.1:8741/api/v1/runs/" + f.run.id, "GET", "error"]));
  });
}

test("Retry reconnect requires matching attempt and keeps the binding", async () => {
  const f = fixture();
  const first = await f.read(input);
  assert.equal(first.snapshots[0].state, "failed");
  Object.assign(f.run, { attempt: 2, stage: "queued" });
  assert.deepEqual((await f.read(input)).bindings, []);
  Object.assign(f.link, { attempt: 2, stage: "queued", revision: 5 });
  f.activity.marker.epoch = "second";
  const next = await f.read({ ...input, generation: 2 });
  assert.deepEqual(next.bindings, [{ ...first.bindings[0], attempt: 2, revision: 5 }]);
  assert.equal(next.epoch, "second");
  assert.equal(next.generation, 2);
  assert.equal(next.snapshots[0].state, "pending");
  f.run.attempt = 1;
  assert.deepEqual((await f.read(input)).snapshots, []);
});

test("permission changes replace the full read even at equal revision", async () => {
  const f = fixture();
  assert.ok((await f.read(input)).bindings[0].openOrigin);
  f.link.open = false;
  const restricted = await f.read(input);
  assert.deepEqual(restricted.snapshots[0].allowedActions, ["status"]);
  assert.equal(restricted.snapshots[0].runLink, null);
  assert.equal(restricted.bindings[0].openOrigin, undefined);
  f.role = "guest";
  assert.equal(await f.read(input), null);
});

test("reject changed authority or route during native read", async () => {
  for (const change of [
    (f) => { f.role = null; }, (f) => { f.route.root = owner; },
    (f) => { f.link.open = false; }, (f) => { f.activity.status = "stale"; },
  ]) {
    const f = fixture();
    f.during = () => change(f);
    assert.equal(await f.read(input), null);
  }
});

test("ambiguous, expired or wrong viewer grants never fetch", async () => {
  for (const change of [
    (f) => f.grant.links.push(f.link), (f) => { f.grant.expiresAt = 1; },
    (f) => { f.grant.viewer = root; }, (f) => { f.route.channel = "other"; },
  ]) {
    const f = fixture();
    change(f);
    assert.equal(await f.read(input), null);
    assert.equal(f.calls.length, 0);
  }
});

test("no open without an authenticated origin", async () => {
  for (const value of ["", "http://example.org", "https://host/path", "https://user@host"]) {
    const result = await fixture(value).read(input);
    assert.equal(result.snapshots[0].runLink, null);
    assert.equal(result.bindings[0].openOrigin, undefined);
  }
});

test("live gateway and posting rights are required despite a stored member role", async () => {
  for (const change of [{ revoked: true }, { role: "guest" }]) {
    const f = fixture();
    f.during = () => Object.assign(f, change);
    assert.equal(await f.read(input), null);
    assert.equal(await f.read(input), null);
    assert.equal(f.calls.length, 1);
  }
});

test("final session read follows a pending authorization", async () => {
  const f = fixture();
  const pending = Promise.withResolvers();
  const started = Promise.withResolvers();
  f.during = () => { f.onDecision = () => { started.resolve(); return pending.promise; }; };
  const result = f.read(input);
  await started.promise;
  f.route = { channel, root: owner };
  pending.resolve();
  assert.equal(await result, null);
});

test("cancelled reads abort native work and drop the projection", async () => {
  const f = fixture();
  const controller = new AbortController();
  let native;
  f.during = (signal) => { native = signal; controller.abort(); };
  assert.equal(await f.read(input, null, controller.signal), null);
  assert.equal(native.aborted, true);
});

test("another parent on the same route cannot use the binding", async () => {
  const f = fixture();
  assert.equal(await f.read({ ...input, parentId: "other" }), null);
  assert.equal(f.calls.length, 0);
  assert.equal((await f.read(input)).bindings.length, 1);
});

test("publisher withdrawal during the last session refresh clears the read", async () => {
  const f = fixture();
  const pending = Promise.withResolvers();
  const started = Promise.withResolvers();
  f.during = () => { f.onScope = () => { started.resolve(); return pending.promise; }; };
  const result = f.read(input);
  await started.promise;
  f.grant.links = [];
  pending.resolve();
  assert.equal(await result, null);
});

test("delegation revoked during the last authorization clears the read", async () => {
  const f = fixture();
  f.during = () => { f.onDecision = () => { f.inactive = true; }; };
  assert.equal(await f.read(input), null);
});

test("joint decision fails closed for missing support, wrong scope and stale replies", async () => {
  for (const change of [{ unsupported: true }, { gatewayGuest: true }, { archived: true },
    { override: { channel: "other" } }, { override: { owner: root } }, { override: { allowed: "true" } }]) {
    const f = fixture();
    Object.assign(f, change);
    assert.equal(await f.read(input), null);
    assert.equal(f.calls.length, 0);
  }
  const f = fixture();
  f.during = () => { f.override = f.last; };
  assert.equal(await f.read(input), null);
  assert.equal(f.calls.length, 1);
});

test("gateway demotion or archive during native I/O clears the whole projection", async () => {
  for (const change of [{ gatewayGuest: true }, { archived: true }]) {
    const f = fixture();
    f.during = () => Object.assign(f, change);
    assert.equal(await f.read(input), null);
    assert.equal(f.calls.length, 1);
  }
});

test("publisher-sanitized decision, blocker and outcome reach only their own viewer and state", async () => {
  const f = fixture();
  Object.assign(f.link, { stage: "needs_you", outcome: "Released", blocker: "Schedule pending",
    decision: { id: "window-1", assignee: owner, question: "Ship at 14:00 UTC?" } });
  f.run.stage = "needs_you";
  let result = await f.read(input);
  assert.deepEqual(result.snapshots[0].decision, { id: "window-1", assignee: owner, question: "Ship at 14:00 UTC?" });
  assert.equal(result.bindings[0].decisionId, "window-1");
  assert.equal(result.snapshots[0].blocker, "Schedule pending");
  // An outcome belongs to a finished run only.
  assert.equal(result.snapshots[0].outcome, null);
  // Another assignee's decision stays private, as does a malformed one.
  for (const decision of [{ id: "window-1", assignee: root }, { id: "has space", assignee: owner }, { id: "", assignee: owner }, "window-1"]) {
    f.link.decision = decision;
    result = await f.read(input);
    assert.equal(result.snapshots[0].decision, null);
    assert.equal(result.bindings[0].decisionId, undefined);
  }
  // An unsafe question drops the text but keeps the decision.
  for (const question of ["a\nb", "<b>x</b>", " ", "x".repeat(281), 7]) {
    f.link.decision = { id: "window-1", assignee: owner, question };
    result = await f.read(input);
    assert.deepEqual(result.snapshots[0].decision, { id: "window-1", assignee: owner });
  }
  for (const blocker of ["a\u0000", "<i>", "x".repeat(281)]) {
    f.link.blocker = blocker;
    assert.equal((await f.read(input)).snapshots[0].blocker, null);
  }
  // Native logs and summaries never fill these fields.
  assert.ok(!JSON.stringify(result).includes("PRIVATE"));
  // A finished run shows its outcome and no decision or blocker.
  Object.assign(f.link, { stage: "merged", blocker: "Schedule pending" });
  f.run.stage = "merged";
  result = await f.read(input);
  assert.equal(result.snapshots[0].outcome, "Released");
  assert.equal(result.snapshots[0].decision, null);
  assert.equal(result.snapshots[0].blocker, null);
  // The exported contract accepts every value the server returns.
  assert.ok(result.snapshots[0].state === "succeeded");
});

test("granted decisions list only owner decisions and nothing when OrderUp is off", async () => {
  const f = fixture();
  assert.deepEqual(await f.read.grantedDecisions(), []);
  f.link.decision = { id: "d", assignee: owner };
  assert.deepEqual(await f.read.grantedDecisions(), [{ route: JSON.stringify([input.parentId, channel, root]),
    key: JSON.stringify([f.link.runId, "d", owner]) }]);
  f.link.decision.assignee = root;
  assert.deepEqual(await f.read.grantedDecisions(), []);
  // A publisher that stops leaves an expired file: it must not keep holding question pushes.
  f.link.decision.assignee = owner;
  f.grant.expiresAt = Date.now() - 1;
  assert.deepEqual(await f.read.grantedDecisions(), []);
  const off = createLinkedRuns({ owner, env: {}, read: async () => { throw new Error("must not read"); } });
  assert.deepEqual(await off.grantedDecisions(), []);
});

test("two personal daemons reconstruct one shared goal with private decisions after reconnect", async () => {
  const peer = "e".repeat(64);
  const decision = { id: "window", assignee: owner, question: "Ship Friday?" };
  for (const stage of ["needs_you", "merged"]) {
    const common = [];
    for (const viewer of [owner, peer]) {
      // Recreate the reader from the same durable identifiers, with local session IDs.
      const f = fixture(origin, viewer);
      const parentId = "parent-" + viewer;
      Object.assign(f.link, { parentId, childId: "child-" + viewer, stage, decision,
        revision: stage === "merged" ? 5 : 4, open: viewer === owner,
        blocker: "Schedule pending", outcome: "Released" });
      f.run.stage = stage;
      const route = { ...input, parentId };
      assert.equal(await f.read({ ...route, root: peer }), null);
      assert.equal(f.calls.length, 0);
      for (const epoch of ["initial", "reconnected"]) {
        f.activity.marker.epoch = epoch;
        const read = await f.read(route);
        assert.equal(read.epoch, epoch);
        assert.equal(read.snapshots.length, 1);
        const { decision: ask, runLink, allowedActions, ...shared } = read.snapshots[0];
        assert.equal(!!runLink, viewer === owner);
        assert.deepEqual(allowedActions, viewer === owner ? ["status", "open"] : ["status"]);
        assert.deepEqual(ask, viewer === owner && stage === "needs_you" ? decision : null);
        if (viewer === peer) assert.doesNotMatch(JSON.stringify(read), /Ship Friday|window|logbook/);
        assert.equal(shared.blocker, stage === "needs_you" ? "Schedule pending" : null);
        assert.equal(shared.outcome, stage === "merged" ? "Released" : null);
        common.push(shared);
      }
      assert.deepEqual(f.calls.map(([, method]) => method), ["GET", "GET"]);
    }
    for (const row of common) assert.deepEqual(row, common[0]);
  }
});

test("a native 403 clears the row and recovery requires fresh authorization", async () => {
  const f = fixture();
  const allowed = await f.read(input);
  f.forbidden = true;
  const denied = await f.read(input);
  assert.deepEqual(denied.bindings, []);
  assert.deepEqual(denied.snapshots, []);
  f.forbidden = false;
  f.revoked = true;
  assert.equal(await f.read(input), null);
  assert.equal(f.calls.length, 2);
  f.revoked = false;
  assert.deepEqual(await f.read(input), allowed);
});

for (const field of ["childId", "runId", "handoffId"]) {
  test("unrelated duplicate " + field + " does not hide an unambiguous thread", async () => {
    const f = fixture();
    const other = { ...f.link, root: "d".repeat(64), childId: "other", handoffId: "e".repeat(64),
      runId: "33333333-3333-4333-8333-333333333333" };
    f.grant.links.push(other, { ...other, root: "f".repeat(64) });
    assert.equal((await f.read(input)).bindings.length, 1);
    other[field] = f.link[field];
    assert.equal(await f.read(input), null);
    assert.equal(f.calls.length, 1);
  });
}

for (const field of ["childId", "runId", "handoffId"]) {
  test("a duplicate " + field + " within one thread fails closed", async () => {
    const f = fixture();
    const twin = { ...f.link, childId: "twin", handoffId: "e".repeat(64),
      runId: "33333333-3333-4333-8333-333333333333" };
    twin[field] = f.link[field];
    f.grant.links.push(twin);
    assert.equal(await f.read(input), null);
    assert.equal(f.calls.length, 0);
  });
}

const pr = "https://github.com/example/demo/pull/7";
const evidence = (assignee = owner, extra = {}) => ({ state: "open", merged: false, assignee, action: "review",
  head: "f".repeat(40), requestId: "request-1", ...extra });

async function staged(stage, extra = {}) {
  const f = fixture();
  Object.assign(f.link, { stage, ...extra });
  f.run.stage = stage;
  const result = await f.read(input);
  return { state: result.snapshots[0].state, decision: result.snapshots[0].decision,
    prUrl: result.bindings[0].prUrl, review: result.bindings[0].review };
}

test("an open pull request is finished run work, with a review only for its assignee", async () => {
  for (const action of ["review", "merge"]) {
    const review = evidence(owner, { action });
    assert.deepEqual(await staged("pr_open", { prUrl: pr, review }),
      { state: "succeeded", decision: null, prUrl: pr, review });
  }
  // Owed by someone else: the link stays, the review does not reach this viewer.
  assert.deepEqual(await staged("pr_open", { prUrl: pr, review: evidence(root) }),
    { state: "succeeded", decision: null, prUrl: pr, review: null });
  assert.deepEqual(await staged("pr_open", { prUrl: pr }),
    { state: "succeeded", decision: null, prUrl: pr, review: null });
});

test("a merged or closed pull request never reports an open review", async () => {
  const merged = evidence(owner, { state: "closed", merged: true });
  assert.deepEqual((await staged("merged", { prUrl: pr, review: merged })).review, merged);
  assert.deepEqual((await staged("pr_open", { prUrl: pr, review: merged })).review, merged);
  for (const review of [evidence(), evidence(owner, { state: "closed", merged: false })]) {
    assert.equal((await staged("merged", { prUrl: pr, review })).review, null);
  }
});

test("Order Up stage closed maps to cancelled and validates closed unmerged review evidence", async () => {
  for (const action of ["review", "merge"]) {
    const review = evidence(owner, { state: "closed", merged: false, action });
    const f = fixture();
    Object.assign(f.link, {
      stage: "closed",
      prUrl: pr,
      review,
      outcome: "Closed without merging",
      blocker: "Stale blocker",
      decision: { id: "d1", assignee: owner, question: "Still waiting?" },
      open: action === "review",
    });
    f.run.stage = "closed";
    const result = await f.read(input);
    assert.equal(result.snapshots[0].state, "cancelled");
    assert.equal(result.snapshots[0].step, "closed");
    assert.equal(result.snapshots[0].outcome, "Closed without merging");
    assert.equal(result.snapshots[0].blocker, null);
    assert.equal(result.snapshots[0].decision, null);
    assert.equal(result.bindings[0].decisionId, undefined);
    assert.equal(result.bindings[0].prUrl, pr);
    assert.deepEqual(result.bindings[0].review, review);
    assert.deepEqual(result.snapshots[0].allowedActions, action === "review" ? ["status", "open"] : ["status"]);
    assert.equal(result.snapshots[0].runLink, action === "review" ? origin + "/runs/" + f.run.id : null);
    assert.equal(result.bindings[0].openOrigin, action === "review" ? origin : undefined);
  }
  // Contradictory, foreign, malformed, and missing-PR evidence is rejected.
  for (const review of [
    evidence(owner, { state: "open", merged: false }),
    evidence(owner, { state: "closed", merged: true }),
    evidence(owner, { state: "closed", merged: "false" }),
    evidence(root, { state: "closed", merged: false }),
    evidence(owner, { state: "closed", merged: false, head: "abc" }),
    evidence(owner, { state: "closed", merged: false, action: "approve" }),
    evidence(owner, { state: "closed", merged: false, requestId: " " }),
  ]) {
    const got = await staged("closed", { prUrl: pr, review });
    assert.equal(got.state, "cancelled");
    assert.equal(got.review, null, JSON.stringify(review));
  }
  const missingPr = await staged("closed", { prUrl: undefined, review: evidence(owner, { state: "closed", merged: false }) });
  assert.deepEqual([missingPr.state, missingPr.prUrl, missingPr.review], ["cancelled", null, null]);
  // Permission loss still fails closed for stage closed.
  const denied = fixture();
  denied.link.stage = "closed";
  denied.run.stage = "closed";
  denied.role = "guest";
  assert.equal(await denied.read(input), null);
});

test("closed unmerged PR stays in Done on the Board and never exposes stale review or merge actions", async () => {
  const nowMs = Date.now();
  const nowSecs = Math.floor(nowMs / 1000);
  const updated = new Date(nowMs - 60_000).toISOString();
  for (const [action, review] of [
    ["review", evidence(owner, { state: "closed", merged: false, action: "review" })],
    ["merge", evidence(owner, { state: "closed", merged: false, action: "merge" })],
    ["contradictory", evidence(owner, { state: "open", merged: false, action: "merge" })],
  ]) {
    const f = fixture();
    Object.assign(f.link, { stage: "closed", updated, prUrl: pr, review, outcome: "Closed without merging" });
    Object.assign(f.run, { stage: "closed", updated });
    const result = await f.read(input);
    const [binding] = result.bindings;
    const [snapshot] = result.snapshots;
    assert.equal(snapshot.state, "cancelled", action);
    const activity = {
      status: "live",
      viewer: owner,
      refreshedAt: nowMs,
      marker: { epoch: result.epoch, sequence: 1 },
      channels: [{
        channel,
        directory: "ops",
        name: "ops",
        canPost: true,
        threads: [{
          root,
          lastAt: nowSecs - 60,
          openable: true,
          messages: 1,
          starter: { pubkey: owner },
          agents: [],
          rootPreview: "Closed PR thread",
          recentReplies: [],
        }],
      }],
    };
    const model = buildGhostKitchenCatchupBoard({
      activity,
      inbox: { status: "live", items: [] },
      linkedBindings: [{
        viewer: result.viewer,
        epoch: result.epoch,
        channel: result.channel,
        root: result.root,
        runId: binding.runId,
        state: snapshot.state,
        step: snapshot.step,
        blocker: snapshot.blocker,
        outcome: snapshot.outcome,
        updatedAt: snapshot.updatedAt,
        prUrl: binding.prUrl,
        prOpenUnmerged: false,
        review: binding.review,
      }],
      catchupState: { checked: {} },
      nowMs,
      localDayStartMs: nowMs - 7_200_000,
    });
    assert.deepEqual(model.byBucket.done_today.map((card) => card.root), [root], action);
    assert.equal(model.byBucket.ready_to_check.length, 0, action);
    assert.equal(model.byBucket.needs_you.length, 0, action);
    assert.equal(model.byBucket.in_progress.length, 0, action);
    const [card] = model.byBucket.done_today;
    assert.equal(card.driveState, "done", action);
    assert.doesNotMatch(card.statusLine, /^(Review|Decide on merge) PR #/, action);
  }
});

test("missing or unverifiable review evidence is null", async () => {
  const bad = [undefined, null, "review", evidence(owner, { state: "draft" }), evidence(owner, { merged: "false" }),
    evidence(owner, { merged: true }), evidence(owner, { action: "approve" }), evidence(owner, { head: "abc" }),
    evidence(owner, { requestId: " " }), evidence(owner, { requestId: undefined })];
  for (const review of bad) assert.equal((await staged("pr_open", { prUrl: pr, review })).review, null, JSON.stringify(review));
  for (const prUrl of [undefined, "http://github.com/example/demo/pull/7", "https://github.example/example/demo/pull/7",
    "https://github.com/example/demo/issues/7", pr + "?token=x", "https://user@github.com/example/demo/pull/7",
    "https://github.com/example/../pull/7"]) {
    const got = await staged("pr_open", { prUrl, review: evidence() });
    assert.deepEqual([got.prUrl, got.review], [null, null], String(prUrl));
  }
  // Open evidence contradicts a run that has no open pull request.
  for (const stage of ["coding", "ready", "publishing", "needs_you", "done", "failed"]) {
    assert.equal((await staged(stage, { prUrl: pr, review: evidence() })).review, null, stage);
  }
});

test("only a run that needs an answer waits", async () => {
  const decision = { id: "d1", assignee: owner, question: "Publish?" };
  assert.equal((await staged("needs_you", { decision })).state, "waiting");
  assert.deepEqual((await staged("ready", { decision })).decision, decision);
  assert.equal((await staged("ready")).state, "running");
  assert.equal((await staged("ready", { decision: { ...decision, assignee: root } })).state, "running");
  assert.equal((await staged("pr_open", { decision })).decision, null);
});

test("an unconfigured or unpublished grant source is inert: no CLI, run read or log", async () => {
  const fail = () => assert.fail("an inert read reached a collaborator");
  const missing = Object.assign(new Error("no grant"), { code: "ENOENT" });
  for (const env of [{}, { ORDER_UP_SERVER_API: "http://127.0.0.1:8741" }]) {
    let reads = 0;
    const read = createLinkedRuns({ owner, env, cli: fail, request: fail, feed: { current: fail },
      speakers: { freshScope: fail }, read: async () => { reads++; throw missing; } });
    for (let n = 0; n < 3; n++) assert.equal(await read(input), null);
    assert.equal(reads, env.ORDER_UP_SERVER_API ? 3 : 0);
    if (!env.ORDER_UP_SERVER_API) assert.deepEqual(await read.grantedDecisions(), []);
  }
});

test("a stale activity feed, another root or another channel reads nothing", async () => {
  const f = fixture();
  assert.ok(await f.read(input));
  assert.equal(await f.read({ ...input, root: owner }), null);
  assert.equal(await f.read({ ...input, channel: "33333333-3333-4333-8333-333333333333" }), null);
  f.activity.refreshedAt = 0;
  assert.equal(await f.read(input), null);
});

test("the activity event says whether a grant source exists now", async (t) => {
  const dir = await mkdtemp(path.join(tmpdir(), "grant-source-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const file = path.join(dir, "linked-runs.json");
  const env = { ORDER_UP_SERVER_API: "http://127.0.0.1:8741", ORDER_UP_LINKED_RUNS_FILE: file };
  const read = createLinkedRuns({ owner, env });
  const announced = () => read.announce({ status: "live" });
  assert.deepEqual(announced(), { status: "live", linkedRunSource: false });
  await writeFile(file, "{}");
  assert.equal(announced().linkedRunSource, true);
  await rm(file);
  assert.equal(announced().linkedRunSource, false);
  assert.equal(createLinkedRuns({ owner, env: {} }).announce({}).linkedRunSource, false);
});
