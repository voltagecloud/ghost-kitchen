import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { isDeepStrictEqual } from "node:util";
import test from "node:test";

const fixture = name => JSON.parse(readFileSync(new URL(name, import.meta.url)));
const join = fixture("child-join.json");
const sample = fixture(join.firstSnapshot);
const peerWaiting = fixture("peer-waiting.json");
const { handoffId, runId, channel, root, decision } = sample;
const owner = decision.assignee;
const peer = "c".repeat(64);
const running = { ...sample, revision: 3, state: "running", decision: null, blocker: null };

// The original UI fixtures represent attempt one and omit this internal field.
const attemptOf = ({ attempt = 1 }) => attempt;

// Shared across client reconnects. Each synchronous method models one serialized operation.
class Ledger {
  sessions = new Map();
  intents = new Map();
  service = new Map();
  inbox = new Map();
  retiredDecisions = new Set();
  commands = new Map();
  confirmations = new Map();
  members = new Set([owner, peer]);
  operators = new Set([owner]);
  counts = { sessions: 0, enqueues: 0, runs: 0, cancels: 0 };

  open(viewer, event, source) {
    assert(this.members.has(viewer));
    const key = JSON.stringify([viewer, event.channel, event.root]);
    if (!this.sessions.has(key)) this.sessions.set(key, ++this.counts.sessions);
    if (source === "attach") this.observe(event);
    return this.sessions.get(key);
  }

  enqueue(id, delivery) {
    if (this.intents.has(id)) return;
    this.intents.set(id, null); // durable reservation before sending
    this.counts.enqueues++;
    if (delivery === "request lost") return;
    const serial = ++this.counts.runs;
    const uuid = serial === 1 ? runId : "33333333-3333-4333-8333-" + String(serial).padStart(12, "0");
    this.service.set(id, { ...running, handoffId: id, runId: uuid,
      runLink: "https://example.invalid/runs/" + uuid });
    if (delivery !== "reply lost") this.reconcile(id);
  }

  reconnect(viewer, id) {
    if (this.reconcile(id) === "refetch") {
      return { stale: true, refetch: true, last: this.view(viewer, id) };
    }
    return { stale: !this.service.has(id), last: this.view(viewer, id) };
  }

  reconcile(id) {
    if (this.service.has(id)) return this.observe(this.service.get(id), true);
  }

  observe(next, verifiedReadback = false) {
    const attempt = attemptOf(next);
    if (!Number.isSafeInteger(attempt) || attempt < 1) return "refetch";
    const old = this.intents.get(next.handoffId);
    if (next.version !== 1 || !Number.isSafeInteger(next.revision) || next.revision < 1) return;
    if (next.runId && [...this.intents.values()].some(row =>
      row?.runId === next.runId && row.handoffId !== next.handoffId)) return "refetch";
    const advanced = old && attempt > attemptOf(old);
    if (next.decision && (next.state !== "waiting" ||
        this.retiredDecisions.has(JSON.stringify([next.runId, next.decision.id])) ||
        (advanced && next.decision.id === old.decision?.id))) {
      next = { ...next, decision: null };
    }
    if (old) {
      if ((old.runId !== null && old.runId !== next.runId) ||
          old.channel !== next.channel || old.root !== next.root) return "refetch";
      if (attempt < attemptOf(old) || old.revision > next.revision) return;
      if (advanced && (!verifiedReadback || !next.runId)) return "refetch";
      if (old.revision === next.revision) return isDeepStrictEqual(old, next) ? "replay" : "refetch";
      if (!advanced && ["cancelled", "succeeded", "failed"].includes(old.state)) return;
    }
    this.intents.set(next.handoffId, next);
    if (old?.decision && (old.decision.id !== next.decision?.id ||
        old.decision.assignee !== next.decision?.assignee)) {
      if (old.decision.id !== next.decision?.id) {
        this.retiredDecisions.add(JSON.stringify([old.runId, old.decision.id]));
      }
      const alert = this.inbox.get(this.alertKey(old));
      if (alert) alert.resolved = true;
    }
  }

  view(viewer, id) {
    if (!this.members.has(viewer)) return null;
    const row = this.intents.get(id);
    if (!row) return null;
    const { version, handoffId, channel, root, runId, revision, state, goal,
      step, updatedAt, blocker, outcome } = row;
    const operator = this.operators.has(viewer);
    const link = operator && row.runLink === "https://example.invalid/runs/" + runId;
    const allowedActions = link ? ["status", "open"] : ["status"];
    if (operator && state === "running") allowedActions.push("cancel");
    const d = row.decision;
    let decision = null;
    if (operator && state === "waiting" && d?.assignee === viewer) {
      decision = { id: d.id, assignee: viewer };
      const q = d.question;
      if (typeof q === "string" && q.trim() && q.length <= 280 &&
          !/[\p{Cc}\p{Cf}\p{Zl}\p{Zp}<>]/u.test(q)) decision.question = q.trim();
    }
    return { version, handoffId, channel, root, runId, revision, state, goal, step,
      updatedAt, blocker, outcome, runLink: link ? row.runLink : null, allowedActions,
      decision };
  }

  // The daemon supplies bindings from the authenticated parent timeline.
  card(scope, card, table = join) {
    if (["viewer", "parentId", "channel", "root"].some(key => scope[key] !== table[key])) return null;
    const child = card.data.childId;
    if (card.kind !== "buzz-handoff" || card.version !== 1 || card.id !== "buzz-handoff:" + child) return null;
    const matches = table.bindings.filter(binding => binding.childId === child);
    if (matches.length !== 1) return null;
    const row = this.view(scope.viewer, matches[0].handoffId);
    return row?.channel === scope.channel && row.root === scope.root ? row : null;
  }

  alertKey(row) {
    return JSON.stringify([row.runId, row.decision.id, row.decision.assignee]);
  }

  notify(viewer, evidence, source) {
    const row = this.view(viewer, evidence.handoffId);
    if (!row?.decision || row.revision !== evidence.revision ||
        this.alertKey(row) !== this.alertKey(evidence)) return;
    const key = this.alertKey(row);
    if (!this.inbox.has(key)) this.inbox.set(key, { source, resolved: false });
    return { ...this.inbox.get(key) };
  }

  // Simulate an explicit user confirmation before the request reaches submit.
  confirmCancel(viewer, request) {
    const { key, handoffId, runId, revision } = request;
    const row = this.view(viewer, handoffId);
    assert(row?.allowedActions.includes("cancel") && row.runId === runId && row.revision === revision);
    const confirmation = this.confirmations.size + 1;
    this.confirmations.set(confirmation, JSON.stringify([viewer, key, handoffId, runId, revision]));
    return { ...request, action: "cancel", confirmation };
  }

  submit(viewer, { key, action, handoffId, runId, revision, confirmation }) {
    const row = this.view(viewer, handoffId);
    const rejected = { key, status: "rejected", revision };
    const authorized = row && this.operators.has(viewer) && row.runId === runId;
    const target = JSON.stringify([viewer, handoffId, runId, action, revision]);
    const args = JSON.stringify([target, confirmation]);
    const prior = this.commands.get(key);
    if (prior) return authorized && prior.args === args ? { ...prior.result } : rejected;

    const consent = this.confirmations.get(confirmation);
    if (!authorized || revision !== row.revision || action !== "cancel" ||
        !row.allowedActions.includes(action) ||
        consent !== JSON.stringify([viewer, key, handoffId, runId, revision])) {
      this.commands.set(key, { args, result: rejected });
      return { ...rejected };
    }
    const duplicate = [...this.commands.values()].find(entry =>
      entry.target === target && entry.result.status === "pending");
    const result = duplicate?.result ?? { key, status: "pending", revision };
    const attempt = attemptOf(this.intents.get(handoffId));
    this.commands.set(key, { args, target, result, handoffId, runId, revision, attempt });
    if (!duplicate) this.counts.cancels++;
    return { ...result };
  }

  confirm(key, snapshot) {
    const command = this.commands.get(key);
    if (command?.result.status !== "pending" || snapshot.handoffId !== command.handoffId || snapshot.runId !== command.runId ||
        attemptOf(snapshot) !== command.attempt || attemptOf(this.intents.get(command.handoffId)) !== command.attempt ||
        snapshot.revision <= command.revision || snapshot.state !== "cancelled") return;
    if (this.observe(snapshot) === "refetch") return;
    if (isDeepStrictEqual(this.intents.get(command.handoffId), snapshot)) {
      Object.assign(command.result, { status: "confirmed", revision: snapshot.revision });
    }
  }
}

for (const first of ["attach", "import"]) {
  test(first + " first, replay, reconnect and two handoffs in one thread", () => {
    const db = new Ledger();
    const second = { ...sample, handoffId: "e".repeat(64),
      runId: "33333333-3333-4333-8333-333333333333", runLink: null };
    for (const source of [first, "import", "attach", "attach", "import"]) {
      assert.equal(db.open(owner, sample, source), 1);
    }
    db.enqueue(handoffId, "delivered");
    assert.equal(db.open(owner, second, "attach"), 1);
    assert.equal(db.intents.size, 2);
    assert.equal(db.open(peer, sample, "import"), 2);
    assert.deepEqual(db.counts, { sessions: 2, runs: 0, enqueues: 0, cancels: 0 });
  });
}

for (const loss of ["request lost", "reply lost"]) {
  test(loss + " only reconciles by original intent", () => {
    const db = new Ledger();
    db.enqueue(handoffId, loss);
    assert.equal(db.intents.get(handoffId), null);
    for (let i = 0; i < 2; i++) {
      db.open(owner, sample, "import");
      db.enqueue(handoffId, "delivered");
      db.reconcile(handoffId);
    }
    const accepted = loss === "reply lost";
    assert.equal(db.intents.get(handoffId), accepted ? db.service.get(handoffId) : null);
    assert.deepEqual(db.counts, { sessions: 1, runs: Number(accepted), enqueues: 1, cancels: 0 });
  });
}

test("lost contact preserves the last snapshot without restarting", () => {
  const db = new Ledger();
  db.enqueue(handoffId, "delivered");
  db.open(owner, running, "import");
  db.service.clear();
  assert.deepEqual(db.reconnect(owner, handoffId), { stale: true, last: { ...running, allowedActions: ["status", "open", "cancel"] } });
  db.service.set(handoffId, sample);
  assert.deepEqual(db.reconnect(owner, handoffId), { stale: false, last: sample });
  assert.deepEqual(db.counts, { sessions: 1, runs: 1, enqueues: 1, cancels: 0 });
});

for (const source of ["watch", "card"]) {
  test(source + " first, one assignee alert and confirmed resolution", () => {
    const db = new Ledger();
    db.observe({ ...sample, logs: "private", decision: { ...decision, logs: "private" } });
    assert.deepEqual(db.view(owner, handoffId), sample);
    assert.deepEqual(db.view(peer, handoffId), peerWaiting);
    assert.equal(db.notify(peer, sample, source), undefined);
    const phone = db.notify(owner, sample, source);
    const desktop = db.notify(owner, sample, source === "watch" ? "card" : "watch");
    assert.deepEqual(phone, desktop);
    assert.equal(phone.resolved, false);
    db.observe({ ...running, revision: 5 });
    assert.equal(db.inbox.get(db.alertKey(sample)).resolved, true);
    for (const client of ["watch", "card"]) {
      assert.equal(db.notify(owner, sample, client), undefined);
    }
    for (const update of [sample, { ...sample, revision: 5 },
      { ...sample, revision: 6, version: 2 }, { ...sample, revision: 6, root: "f".repeat(64) }]) {
      db.observe(update);
    }
    assert.equal(db.view(owner, handoffId).decision, null);
    assert.equal(db.notify(owner, sample, source), undefined);
    assert.equal(db.inbox.size, 1);
    db.members.delete(owner);
    assert.equal(db.view(owner, handoffId), null);
  });
}

test("restoring permission cannot revive a rejected cancellation", () => {
  const db = new Ledger();
  db.enqueue(handoffId, "delivered");
  const target = { action: "cancel", handoffId, runId, revision: 3 };
  const denied = db.confirmCancel(owner, { ...target, key: "denied" });
  const rejection = { key: denied.key, status: "rejected", revision: 3 };
  db.operators.delete(owner);
  const refused = db.submit(owner, denied);
  assert.deepEqual(refused, rejection);
  refused.status = "pending";
  db.operators.add(owner);
  assert.deepEqual(db.submit(owner, denied), rejection);
  assert.equal(db.counts.cancels, 0);

  assert.equal(db.submit(owner, { ...denied, key: "copied" }).status, "rejected");
  const unconfirmed = { ...target, key: "unconfirmed" };
  assert.equal(db.submit(owner, unconfirmed).status, "rejected");
  assert.equal(db.submit(owner, db.confirmCancel(owner, unconfirmed)).status, "rejected");
  assert.equal(db.counts.cancels, 0);

  const fresh = db.confirmCancel(owner, { ...target, key: "fresh" });
  const pending = { key: fresh.key, status: "pending", revision: 3 };
  const initial = db.submit(owner, fresh);
  assert.deepEqual(initial, pending);
  initial.status = "rejected";
  assert.equal(db.counts.cancels, 1);
  db.operators.delete(owner);
  assert.equal(db.submit(owner, fresh).status, "rejected");
  db.operators.add(owner);
  const retained = db.submit(owner, fresh);
  assert.deepEqual(retained, pending);
  const double = db.confirmCancel(owner, { ...target, key: "double" });
  assert.deepEqual(db.submit(owner, double), pending);
  const terminal = { ...running, revision: 4, state: "cancelled" };
  db.confirm(denied.key, terminal);
  assert.equal(db.view(owner, handoffId).state, "running");
  db.operators.delete(owner);
  db.confirm(fresh.key, terminal);
  assert.deepEqual(retained, pending);
  assert.equal(db.submit(owner, fresh).status, "rejected");
  db.operators.add(owner);
  assert.deepEqual(db.submit(owner, fresh), { key: "fresh", status: "confirmed", revision: 4 });
  assert.deepEqual(db.submit(owner, denied), rejection);
  assert.equal(db.counts.cancels, 1);
});

test("cancel requires fresh authority, explicit confirmation and authoritative result", () => {
  const db = new Ledger();
  db.enqueue(handoffId, "delivered");
  const request = db.confirmCancel(owner, { key: "tap", handoffId, runId, revision: 3 });
  const double = db.confirmCancel(owner, { ...request, key: "tap2" });
  const invalid = [{ confirmation: null }, { revision: 2 }, { runId: "other" },
    ...["resume", "approve", "retry"].map(action => ({ action }))];
  for (const [i, change] of invalid.entries()) {
    assert.equal(db.submit(owner, { ...request, key: "invalid-" + i, ...change }).status, "rejected");
  }
  assert.equal(db.counts.cancels, 0);
  assert.equal(db.submit(owner, request).status, "pending");
  assert.deepEqual(db.submit(owner, double), { key: "tap", status: "pending", revision: 3 });
  assert.equal(db.submit(owner, { ...request, action: "retry" }).status, "rejected");
  db.confirm("tap", { ...running, state: "cancelled" });
  assert.equal(db.submit(owner, request).status, "pending");
  assert.equal(db.view(owner, handoffId).state, "running");
  const newer = { ...running, revision: 5 };
  db.observe(newer);
  db.confirm("tap", { ...running, revision: 4, state: "cancelled" });
  assert.equal(db.submit(owner, request).status, "pending");
  assert.equal(db.intents.get(handoffId), newer);
  const terminal = { ...running, revision: 6, state: "cancelled", outcome: "Cancelled" };
  db.observe(terminal);
  db.confirm("tap", { ...terminal, runId: "other" });
  assert.equal(db.submit(owner, request).status, "pending");
  db.confirm("tap", structuredClone(terminal));
  assert.deepEqual(db.submit(owner, double), { key: "tap", status: "confirmed", revision: 6 });
  assert.deepEqual(db.submit(owner, request), { key: "tap", status: "confirmed", revision: 6 });
  assert.equal(db.submit(owner, { ...request, key: "again", revision: 6 }).status, "rejected");
  db.reconcile(handoffId);
  assert.equal(db.view(owner, handoffId).state, "cancelled");
  assert.deepEqual(db.counts, { sessions: 0, runs: 1, enqueues: 1, cancels: 1 });
});

test("verified retry advances the same card without confirming a command or restarting", () => {
  const db = new Ledger();
  db.enqueue(handoffId, "delivered");
  const session = db.open(owner, running, "import");
  const card = join.cards.find(card => card.data.childId === "child-a");
  const request = db.confirmCancel(owner, { key: "stop", handoffId, runId, revision: 3 });
  const pending = db.submit(owner, request);
  assert.equal(pending.status, "pending");
  db.observe(sample);
  db.notify(owner, sample, "card");
  db.observe({ ...running, revision: 5, state: "failed" });
  db.observe({ ...running, revision: 6 });
  assert.equal(db.card(join, card).state, "failed");

  const retry = { ...running, revision: 7, attempt: 2, state: "pending", step: "Queued" };
  assert.equal(db.observe(retry), "refetch");
  db.service.set(handoffId, { ...retry, revision: 4 });
  db.reconcile(handoffId);
  assert.equal(db.card(join, card).state, "failed");
  db.service.set(handoffId, { ...retry, revision: 5 });
  assert.equal(db.reconcile(handoffId), "refetch");
  assert.equal(db.card(join, card).state, "failed");
  db.service.set(handoffId, retry);
  const current = db.reconnect(owner, handoffId).last;
  assert.deepEqual(current, { ...running, revision: 7, state: "pending", step: "Queued" });
  assert.equal(db.reconcile(handoffId), "replay");
  assert.equal(db.open(owner, retry, "attach"), session);
  db.enqueue(handoffId, "delivered");
  db.observe({ ...sample, attempt: 1, revision: 10 });
  for (const attempt of [1, 2]) {
    db.confirm(request.key, { ...running, attempt, revision: 11, state: "cancelled" });
  }
  assert.deepEqual(db.submit(owner, request), pending);
  assert.deepEqual(db.card(join, card), current);
  assert.equal(db.intents.size, 1);
  assert.deepEqual(db.counts, { sessions: 1, runs: 1, enqueues: 1, cancels: 1 });
});

test("retry retires the prior decision ID even after failure clears the question", () => {
  const db = new Ledger();
  const card = join.cards.find(card => card.data.childId === "child-a");
  db.observe(sample);
  db.notify(owner, sample, "watch");
  db.observe({ ...running, state: "failed", revision: 5 });
  assert.equal(db.inbox.get(db.alertKey(sample)).resolved, true);
  const reused = { ...sample, attempt: 2, revision: 6 };
  db.service.set(handoffId, reused);
  db.reconcile(handoffId);
  assert.equal(db.card(join, card).revision, 6);
  assert.equal(db.card(join, card).decision, null);
  assert.equal(db.notify(owner, reused, "card"), undefined);
  assert.equal(db.reconcile(handoffId), "replay");
  const fresh = { ...reused, revision: 7, decision: { ...decision, id: "window-2" } };
  db.observe(fresh);
  assert.deepEqual(db.card(join, card).decision, fresh.decision);
  assert.equal(db.notify(owner, fresh, "card").resolved, false);
  assert.equal(db.inbox.size, 2);
});

test("a missed terminal update cannot carry a decision into the next attempt", () => {
  const db = new Ledger();
  db.observe(sample);
  db.notify(owner, sample, "watch");
  db.service.set(handoffId, { ...sample, attempt: 2, revision: 8, state: "running", blocker: null });
  assert.equal(db.reconnect(owner, handoffId).last.decision, null);
  assert.equal(db.intents.get(handoffId).decision, null);
  assert.equal(db.inbox.get(db.alertKey(sample)).resolved, true);
  assert.equal(db.notify(owner, sample, "card"), undefined);
});

test("bind once, distinguish replay from conflicts and request a refetch", () => {
  const db = new Ledger();
  db.observe({ ...running, state: "pending", revision: 1, runId: null, runLink: null });
  db.observe(running);
  assert.equal(db.view(owner, handoffId).runId, runId);
  assert.equal(db.observe(structuredClone(running)), "replay");
  assert.equal(db.observe({ ...running, step: "Conflict" }), "refetch");
  db.service.set(handoffId, { ...running, step: "Conflict" });
  assert.deepEqual(db.reconnect(owner, handoffId), { stale: true, refetch: true, last: { ...running, allowedActions: ["status", "open", "cancel"] } });
  assert.equal(db.observe({ ...sample, runId: "replacement" }), "refetch");
  assert.equal(db.view(owner, handoffId).runId, runId);
});

test("two independent enqueues retain distinct bindings in one native session", () => {
  const db = new Ledger();
  const ids = [handoffId, "e".repeat(64)];
  for (const id of ids) db.enqueue(id, "delivered");
  const bindings = ids.map(id => db.view(owner, id).runId);
  assert.notEqual(...bindings);
  for (const [i, id] of ids.entries()) {
    db.enqueue(id, "delivered");
    db.reconcile(id);
    const row = db.view(owner, id);
    assert.equal(row.runId, bindings[i]);
    assert.equal(row.runLink, "https://example.invalid/runs/" + bindings[i]);
    assert.equal(db.open(owner, db.service.get(id), "attach"), 1);
  }
  assert.deepEqual(db.counts, { sessions: 1, runs: 2, enqueues: 2, cancels: 0 });
});

test("a second attachment cannot create another cancellation target for one run", () => {
  const db = new Ledger();
  const alias = "e".repeat(64);
  db.open(owner, running, "attach");
  db.open(owner, { ...running, handoffId: alias }, "attach");
  assert.equal(db.view(owner, alias), null);
  const cancel = db.confirmCancel(owner, { key: "first", handoffId, runId, revision: 3 });
  assert.equal(db.submit(owner, cancel).status, "pending");
  assert.equal(db.submit(owner, { ...cancel, handoffId: alias, key: "second" }).status, "rejected");
  assert.deepEqual(db.counts, { sessions: 1, runs: 0, enqueues: 0, cancels: 1 });
});

test("missing or invalid question has no fallback to step or logs", () => {
  for (const question of [undefined, null, 42, " ", "a\nb", "<b>ask</b>", "x".repeat(281)]) {
    const db = new Ledger();
    db.observe({ ...sample, logs: "private", decision: { ...decision, question } });
    const view = db.view(owner, handoffId);
    assert.deepEqual(view.decision, { id: decision.id, assignee: owner });
    assert.deepEqual(view.allowedActions, ["status", "open"]);
  }
});

test("same revision reflects current assignee access, then resolution clears the question", () => {
  const db = new Ledger();
  db.observe(sample);
  assert.deepEqual(db.view(owner, handoffId), sample);
  assert.deepEqual(db.view(peer, handoffId), peerWaiting);
  db.operators.add(peer);
  assert.equal(db.view(peer, handoffId).decision, null);
  db.operators.delete(owner);
  assert.deepEqual(db.view(owner, handoffId), peerWaiting);
  assert.deepEqual(db.reconnect(owner, handoffId).last, peerWaiting);
  assert.equal(db.notify(owner, sample, "watch"), undefined);
  db.operators.add(owner);
  assert.equal(db.view(owner, handoffId).decision.question, decision.question);
  db.observe({ ...running, revision: 5 });
  assert.equal(db.view(owner, handoffId).decision, null);
});

for (const first of ["cards", "snapshots"]) {
  test(first + " first joins same-title v1 cards by scoped child binding", () => {
    const db = new Ledger();
    const cards = [];
    const loadCards = () => cards.push(...join.cards);
    const loadSnapshots = () => [sample, join.secondSnapshot].forEach(row => db.open(owner, row, "attach"));
    if (first === "cards") {
      loadCards();
      assert.deepEqual(cards.map(card => db.card(join, card)), [null, null]);
      loadSnapshots();
    } else {
      loadSnapshots();
      loadCards();
    }
    for (const card of cards) {
      const expected = card.data.childId === "child-a" ? sample : join.secondSnapshot;
      assert.deepEqual(db.card(join, card), expected);
      assert.equal(db.card({ ...join, parentId: "another" }, card), null);
      assert.equal(db.card({ ...join, viewer: peer }, card), null);
      assert.equal(db.card({ ...join, root: "f".repeat(64) }, card), null);
      assert.equal(db.card(join, card, { ...join, bindings: [] }), null);
      assert.equal(db.card(join, card, { ...join, bindings: [...join.bindings, ...join.bindings] }), null);
    }
    db.operators.delete(owner);
    assert.deepEqual(db.card(join, cards.find(card => card.data.childId === "child-a")), peerWaiting);
    assert.deepEqual(db.counts, { sessions: 1, runs: 0, enqueues: 0, cancels: 0 });
  });
}
