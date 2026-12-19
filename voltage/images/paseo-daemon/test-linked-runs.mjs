import assert from "node:assert/strict";
import test from "node:test";
import { createLinkedRuns } from "./channels/server/linked-runs.mjs";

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
