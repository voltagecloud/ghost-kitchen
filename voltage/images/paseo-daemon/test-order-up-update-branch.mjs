import assert from "node:assert/strict";
import http from "node:http";
import test from "node:test";
import { parseConversationOrigin, updateBranchRequest, updateBranchResponse } from "./order-up.mjs";

const runId = "22222222-2222-4222-8222-222222222222";
const upperRunId = "22222222-2222-4222-8222-22222222222A";
const nilRunId = "00000000-0000-0000-0000-000000000000";
const otherRunId = "33333333-3333-4333-8333-333333333333";
const head = "b".repeat(40);
const freshHead = "e".repeat(40);
const thirdHead = "f".repeat(40);
const originContext = Buffer.from(JSON.stringify({
  v: 1,
  owner: "tee8z",
  server_id: "srv_test",
  agent_id: "11111111-1111-4111-8111-111111111111",
})).toString("base64url");
const originProof = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

function updatedPayload(overrides = {}) {
  return {
    ok: true,
    action: "update_branch",
    run_id: runId,
    status: "updated",
    previous_head: head,
    head: freshHead,
    new_head: freshHead,
    is_draft: true,
    confirmed: true,
    changed: true,
    requires_fresh_ci: true,
    requires_fresh_review: true,
    approvals_invalidated: true,
    ...overrides,
  };
}

function pendingPayload(overrides = {}) {
  return {
    ok: true,
    action: "update_branch",
    run_id: runId,
    status: "pending",
    previous_head: head,
    head,
    new_head: null,
    is_draft: true,
    confirmed: false,
    changed: false,
    requires_fresh_ci: true,
    requires_fresh_review: true,
    approvals_invalidated: false,
    ...overrides,
  };
}

function upToDatePayload(overrides = {}) {
  return {
    ok: true,
    action: "update_branch",
    run_id: runId,
    status: "up_to_date",
    head,
    new_head: head,
    is_draft: false,
    confirmed: true,
    changed: false,
    requires_fresh_ci: false,
    requires_fresh_review: false,
    approvals_invalidated: false,
    ...overrides,
  };
}

test("parseConversationOrigin accepts valid v1 origin and rejects missing or malformed proof locally", () => {
  const origin = parseConversationOrigin(originContext, originProof);
  assert.deepEqual(origin, {
    v: 1,
    owner: "tee8z",
    server_id: "srv_test",
    agent_id: "11111111-1111-4111-8111-111111111111",
  });

  const missingOwner = Buffer.from(JSON.stringify({ v: 1, owner: " ", server_id: "srv_test", agent_id: "a" })).toString("base64url");
  const wrongVersion = Buffer.from(JSON.stringify({ v: 2, owner: "tee8z", server_id: "srv_test", agent_id: "a" })).toString("base64url");
  for (const [ctx, proof] of [
    ["", originProof],
    [originContext, ""],
    [originContext, undefined],
    [undefined, originProof],
    [originContext, "0".repeat(63)],
    [originContext, "A".repeat(64)],
    [originContext, "not-hex"],
    ["not-valid-json", originProof],
    [missingOwner, originProof],
    [wrongVersion, originProof],
  ]) {
    assert.throws(
      () => parseConversationOrigin(ctx, proof),
      /Order Up conversation binding unavailable/,
    );
  }
});

test("updateBranchRequest enforces [canonical lowercase non-nil UUID, full lowercase 40-hex SHA] without text or extra args", () => {
  assert.deepEqual(updateBranchRequest([runId, head], undefined), {
    action: "update_branch",
    run_id: runId,
    head,
  });

  for (const [args, text] of [
    [[], undefined],
    [[runId], undefined],
    [["not-a-uuid", head], undefined],
    [["123", head], undefined],
    [[upperRunId, head], undefined],
    [[nilRunId, head], undefined],
    [["AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA", head], undefined],
    [[runId, "abcd"], undefined],
    [[runId, "b".repeat(39)], undefined],
    [[runId, "b".repeat(41)], undefined],
    [[runId, "B".repeat(40)], undefined],
    [[runId, "main"], undefined],
    [[runId, "master"], undefined],
    [[runId, "refs/heads/main"], undefined],
    [[runId, "https://github.com/org/repo/pull/7"], undefined],
    [[runId, head, "org/repo"], undefined],
    [[runId, head, "main"], undefined],
    [[runId, head, "https://github.com/org/repo"], undefined],
    [[runId, head, "force"], undefined],
    [[runId, head], ""],
    [[runId, head], "{}"],
    [[runId, head], '{"branch":"main"}'],
    [[runId, head], '{"owner":"forged"}'],
    [null, undefined],
  ]) {
    assert.throws(
      () => updateBranchRequest(args, text),
      /update_branch requires \[original run UUID, full lowercase commit SHA\] without text/,
    );
  }
});

test("updateBranchResponse validates paired controller contract fail-closed for updated, pending, up_to_date, denied, and contradictory payloads", () => {
  // Positive: confirmed HTTP 200 updated; arbitrary upstream details stripped, safe facts allowlisted.
  const updated = JSON.parse(updateBranchResponse(JSON.stringify(updatedPayload({
    operation: "update_branch",
    state: "updated",
    draft: true,
    pr_url: "https://github.com/voltagecloud/ghost-kitchen/pull/284",
    secret_token: "synthetic-upstream-secret",
    extra_field: "must-not-surface",
  })), 200, head, runId));
  assert.deepEqual(updated, {
    ok: true,
    action: "update_branch",
    run_id: runId,
    status: "updated",
    previous_head: head,
    head: freshHead,
    new_head: freshHead,
    is_draft: true,
    confirmed: true,
    changed: true,
    requires_fresh_ci: true,
    requires_fresh_review: true,
    approvals_invalidated: true,
  });

  // Pending (HTTP 200 and HTTP 202 with complete pending evidence) normalizes with run_pr guidance.
  for (const [status, body] of [
    [200, pendingPayload({ extra: "hidden" })],
    [202, pendingPayload({ is_draft: false, extra: "hidden" })],
  ]) {
    const res = JSON.parse(updateBranchResponse(JSON.stringify(body), status, head, runId));
    assert.deepEqual(res, {
      ok: true,
      action: "update_branch",
      run_id: runId,
      status: "pending",
      previous_head: head,
      head,
      new_head: null,
      is_draft: body.is_draft,
      confirmed: false,
      changed: false,
      requires_fresh_ci: true,
      requires_fresh_review: true,
      approvals_invalidated: false,
      message: "Update branch request accepted and pending; recheck run_pr to confirm the branch head.",
    });
  }

  // No-op: already up to date with original head and previous_head omitted.
  const noop = JSON.parse(updateBranchResponse(JSON.stringify(upToDatePayload({
    internal: "strip-me",
  })), 200, head, runId));
  assert.deepEqual(noop, {
    ok: true,
    action: "update_branch",
    run_id: runId,
    status: "up_to_date",
    head,
    new_head: head,
    is_draft: false,
    confirmed: true,
    changed: false,
    requires_fresh_ci: false,
    requires_fresh_review: false,
    approvals_invalidated: false,
  });

  // Denied / explicit failures in 2xx JSON fail closed with sanitized error messages.
  for (const body of [
    { ok: false, error: "PR has merge conflicts secret=synthetic-leak-1" },
    { error: "Unknown inbox action: update_branch secret=synthetic-leak-2" },
    { error: { message: "Forbidden", secret: "synthetic-leak-3" } },
    { ok: true, errors: ["synthetic-leak-4"] },
  ]) {
    assert.throws(
      () => updateBranchResponse(JSON.stringify(body), 200, head, runId),
      (err) => {
        assert.match(err.message, /Order Up update_branch refused\. Recheck run_pr before retrying\./);
        assert.ok(!err.message.includes("synthetic-leak"));
        return true;
      },
    );
  }

  const without = (obj, key) => {
    const copy = { ...obj };
    delete copy[key];
    return copy;
  };

  // Missing evidence, contradictory confirmed/changed/head/approval fields, HTTP 202 completion claims,
  // inconsistent aliases, bad UUIDs, and malformed payloads all fail closed.
  for (const [raw, status] of [
    // Exact regression: HTTP 200 status updated with confirmed:false and a changed head
    [JSON.stringify(updatedPayload({ confirmed: false })), 200],
    // Other contradictory updated payloads
    [JSON.stringify(updatedPayload({ changed: false })), 200],
    [JSON.stringify(updatedPayload({ previous_head: freshHead })), 200],
    [JSON.stringify(without(updatedPayload(), "previous_head")), 200],
    [JSON.stringify(updatedPayload({ head, new_head: head })), 200],
    [JSON.stringify(updatedPayload({ new_head: null })), 200],
    [JSON.stringify(updatedPayload({ new_head: head })), 200],
    [JSON.stringify(updatedPayload({ new_head: thirdHead })), 200],
    [JSON.stringify(updatedPayload({ requires_fresh_ci: false })), 200],
    [JSON.stringify(updatedPayload({ requires_fresh_review: false })), 200],
    [JSON.stringify(updatedPayload({ approvals_invalidated: false })), 200],
    [JSON.stringify(without(updatedPayload(), "is_draft")), 200],
    [JSON.stringify(updatedPayload({ is_draft: "true" })), 200],
    // Contradictory pending payloads (pending may never claim completion or invalidation)
    [JSON.stringify(pendingPayload({ confirmed: true })), 200],
    [JSON.stringify(pendingPayload({ changed: true })), 200],
    [JSON.stringify(pendingPayload({ previous_head: freshHead })), 200],
    [JSON.stringify(without(pendingPayload(), "previous_head")), 200],
    [JSON.stringify(pendingPayload({ head: freshHead })), 200],
    [JSON.stringify(pendingPayload({ new_head: head })), 200],
    [JSON.stringify(pendingPayload({ new_head: freshHead })), 200],
    [JSON.stringify(without(pendingPayload(), "new_head")), 200],
    [JSON.stringify(pendingPayload({ requires_fresh_ci: false })), 200],
    [JSON.stringify(pendingPayload({ requires_fresh_review: false })), 200],
    [JSON.stringify(pendingPayload({ approvals_invalidated: true })), 200],
    [JSON.stringify(without(pendingPayload(), "is_draft")), 200],
    // Contradictory up_to_date payloads
    [JSON.stringify(upToDatePayload({ confirmed: false })), 200],
    [JSON.stringify(upToDatePayload({ changed: true })), 200],
    [JSON.stringify(upToDatePayload({ previous_head: head })), 200],
    [JSON.stringify(upToDatePayload({ previous_head: null })), 200],
    [JSON.stringify(upToDatePayload({ head: freshHead, new_head: freshHead })), 200],
    [JSON.stringify(upToDatePayload({ new_head: freshHead })), 200],
    [JSON.stringify(upToDatePayload({ new_head: null })), 200],
    [JSON.stringify(upToDatePayload({ requires_fresh_ci: true })), 200],
    [JSON.stringify(upToDatePayload({ requires_fresh_review: true })), 200],
    [JSON.stringify(upToDatePayload({ approvals_invalidated: true })), 200],
    [JSON.stringify(without(upToDatePayload(), "is_draft")), 200],
    // HTTP 202 never allowed to claim completion or omit required pending evidence
    [JSON.stringify(updatedPayload()), 202],
    [JSON.stringify(upToDatePayload()), 202],
    [JSON.stringify(pendingPayload({ confirmed: true })), 202],
    [JSON.stringify(pendingPayload({ head: freshHead })), 202],
    [JSON.stringify(pendingPayload({ new_head: freshHead })), 202],
    [JSON.stringify({ ok: true, action: "update_branch" }), 202],
    [JSON.stringify({ ok: true, action: "update_branch", status: "accepted", head }), 202],
    // Inconsistent aliases
    [JSON.stringify(updatedPayload({ operation: "publish_pr" })), 200],
    [JSON.stringify(pendingPayload({ state: "updated" })), 200],
    [JSON.stringify(updatedPayload({ state: "pending" })), 200],
    [JSON.stringify(updatedPayload({ draft: false })), 200],
    [JSON.stringify(updatedPayload({ draft: "yes" })), 200],
    // Missing required envelope / identity / UUID checks
    [JSON.stringify(without(updatedPayload(), "ok")), 200],
    [JSON.stringify(without(updatedPayload(), "action")), 200],
    [JSON.stringify(without(updatedPayload(), "run_id")), 200],
    [JSON.stringify(updatedPayload({ action: "merge_pr" })), 200],
    [JSON.stringify(updatedPayload({ run_id: otherRunId })), 200],
    [JSON.stringify(updatedPayload({ run_id: upperRunId })), 200],
    [JSON.stringify(updatedPayload({ run_id: nilRunId })), 200],
    // Empty / unknown / unsupported 2xx JSON and non-200/202 status
    ["{}", 200],
    ["{}", 202],
    [JSON.stringify({ foo: "bar" }), 200],
    [JSON.stringify({ foo: "bar" }), 202],
    [JSON.stringify({ ok: true }), 200],
    [JSON.stringify({ ok: true, action: "update_branch" }), 200],
    [JSON.stringify({ ok: true, action: "update_branch", status: "completed", head: freshHead }), 200],
    [JSON.stringify({ ok: true, action: "update_branch", status: "accepted", head }), 200],
    [JSON.stringify(updatedPayload()), 201],
    // Malformed / non-object / bad SHA
    ["", 200],
    ["", 204],
    ["<html>502</html>", 200],
    ["null", 200],
    ["[]", 200],
    ['"ok"', 200],
    [JSON.stringify(updatedPayload({ head: "not-a-sha", new_head: "not-a-sha" })), 200],
    [JSON.stringify(updatedPayload({ head: "E".repeat(40), new_head: "E".repeat(40) })), 200],
  ]) {
    assert.throws(
      () => updateBranchResponse(raw, status, head, runId),
      /Invalid update_branch response/,
      `expected rejection for status=${status} raw=${raw}`,
    );
  }

  // Missing or non-canonical expectedHead / expectedRunId fails closed.
  for (const [expHead, expRunId] of [
    [undefined, runId],
    ["B".repeat(40), runId],
    [head, undefined],
    [head, upperRunId],
    [head, nilRunId],
  ]) {
    assert.throws(
      () => updateBranchResponse(JSON.stringify(updatedPayload()), 200, expHead, expRunId),
      /Invalid update_branch response/,
    );
  }
});

test("synthetic loopback RPC transport exercises positive, pending, no-op, denied, stale, contradictory, UUID, and ambiguous outcomes", async () => {
  let responder = () => ({ status: 200, body: { ok: true } });
  const seen = [];
  const server = http.createServer((req, res) => {
    const chunks = [];
    req.on("data", chunk => chunks.push(chunk));
    req.on("end", () => {
      seen.push({
        method: req.method,
        url: req.url,
        originContext: req.headers["x-order-up-origin-context"],
        originProof: req.headers["x-order-up-origin-proof"],
        local: req.headers["x-order-up-local"],
        body: JSON.parse(Buffer.concat(chunks).toString("utf8")),
      });
      const reply = responder();
      res.writeHead(reply.status, { "Content-Type": reply.contentType ?? "application/json" });
      res.end(reply.raw ?? JSON.stringify(reply.body));
    });
  });
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  const baseUrl = `http://127.0.0.1:${port}`;

  async function invoke(args, { context = originContext, proof = originProof } = {}) {
    parseConversationOrigin(context, proof);
    const body = updateBranchRequest(args, undefined);
    const res = await fetch(`${baseUrl}/api/v1/rpc`, {
      method: "POST",
      headers: {
        Accept: "application/json",
        "Content-Type": "application/json",
        "X-Order-Up-Local": "1",
        "X-Order-Up-Origin-Context": context,
        "X-Order-Up-Origin-Proof": proof,
      },
      body: JSON.stringify(body),
      redirect: "error",
    });
    const raw = await res.text();
    if (!res.ok) throw new Error(`Order Up update_branch refused (HTTP ${res.status}). Recheck run_pr before retrying.`);
    return JSON.parse(updateBranchResponse(raw, res.status, body.head, body.run_id));
  }

  try {
    // Missing proof and uppercase/nil UUID fail locally with zero HTTP requests.
    await assert.rejects(() => invoke([runId, head], { proof: "" }), /conversation binding unavailable/);
    await assert.rejects(() => invoke([upperRunId, head]), /update_branch requires/);
    await assert.rejects(() => invoke([nilRunId, head]), /update_branch requires/);
    assert.equal(seen.length, 0);

    // Positive (200 updated); arbitrary upstream secret stripped, full paired facts surfaced.
    responder = () => ({ status: 200, body: updatedPayload({ leaked: "secret-val" }) });
    const pos = await invoke([runId, head]);
    assert.deepEqual(pos, {
      ok: true,
      action: "update_branch",
      run_id: runId,
      status: "updated",
      previous_head: head,
      head: freshHead,
      new_head: freshHead,
      is_draft: true,
      confirmed: true,
      changed: true,
      requires_fresh_ci: true,
      requires_fresh_review: true,
      approvals_invalidated: true,
    });
    assert.equal(seen.at(-1).originContext, originContext);
    assert.equal(seen.at(-1).originProof, originProof);
    assert.deepEqual(seen.at(-1).body, { action: "update_branch", run_id: runId, head });

    // Pending (200 and 202 with complete pending evidence).
    for (const status of [200, 202]) {
      responder = () => ({ status, body: pendingPayload({ leaked: "secret-val" }) });
      const pending = await invoke([runId, head]);
      assert.equal(pending.status, "pending");
      assert.equal(pending.confirmed, false);
      assert.equal(pending.changed, false);
      assert.equal(pending.new_head, null);
      assert.equal(pending.is_draft, true);
      assert.equal(pending.requires_fresh_ci, true);
      assert.equal(pending.requires_fresh_review, true);
      assert.equal(pending.approvals_invalidated, false);
      assert.equal(pending.leaked, undefined);
      assert.match(pending.message, /run_pr/);
    }

    // 202 with explicit completion is rejected fail-closed with zero retries.
    const before202 = seen.length;
    responder = () => ({ status: 202, body: updatedPayload() });
    await assert.rejects(() => invoke([runId, head]), /Invalid update_branch response/);
    assert.equal(seen.length, before202 + 1);

    // No-op (already up to date).
    responder = () => ({ status: 200, body: upToDatePayload({ leaked: "secret-val" }) });
    const noop = await invoke([runId, head]);
    assert.deepEqual(noop, {
      ok: true,
      action: "update_branch",
      run_id: runId,
      status: "up_to_date",
      head,
      new_head: head,
      is_draft: false,
      confirmed: true,
      changed: false,
      requires_fresh_ci: false,
      requires_fresh_review: false,
      approvals_invalidated: false,
    });

    // Denied (unsupported controller / policy / fork / hold / pinned parent / conflict) with sanitized errors.
    for (const [status, error] of [
      [400, "Unknown inbox action: update_branch secret-a"],
      [403, "Refused: hold active or unauthorized secret-b"],
      [403, "Refused: fork PRs cannot be updated secret-c"],
      [422, "Refused: merge conflict with enrolled default base secret-d"],
    ]) {
      const beforeDenied = seen.length;
      responder = () => ({ status, body: { error, secret: "synthetic-secret" } });
      await assert.rejects(
        () => invoke([runId, head]),
        (err) => {
          assert.match(err.message, new RegExp(`HTTP ${status}`));
          assert.ok(!err.message.includes("synthetic-secret"));
          assert.ok(!err.message.includes("secret-"));
          return true;
        },
      );
      assert.equal(seen.length, beforeDenied + 1);
    }

    // Stale (changed head / ref moved).
    responder = () => ({ status: 409, body: { error: "Stale head", current_head: freshHead } });
    await assert.rejects(() => invoke([runId, head]), /HTTP 409/);

    // Ambiguous / contradictory / malformed responses fail closed with zero retries.
    responder = () => ({ status: 503, body: { error: "Unknown PR state" } });
    await assert.rejects(() => invoke([runId, head]), /HTTP 503/);
    for (const reply of [
      { status: 200, raw: "", contentType: "text/plain" },
      { status: 200, body: {} },
      { status: 200, body: updatedPayload({ confirmed: false }) },
      { status: 200, body: updatedPayload({ approvals_invalidated: false }) },
      { status: 200, body: pendingPayload({ confirmed: true }) },
      { status: 200, body: upToDatePayload({ previous_head: head }) },
      { status: 200, body: updatedPayload({ run_id: upperRunId }) },
      { status: 200, body: updatedPayload({ run_id: nilRunId }) },
    ]) {
      const beforeBad = seen.length;
      responder = () => reply;
      await assert.rejects(() => invoke([runId, head]), /Invalid update_branch response/);
      assert.equal(seen.length, beforeBad + 1);
    }
  } finally {
    server.close();
  }
});
