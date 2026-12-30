import assert from "node:assert/strict";
import http from "node:http";
import test from "node:test";
import { parseConversationOrigin, updateBranchRequest, updateBranchResponse } from "./order-up.mjs";

const runId = "22222222-2222-4222-8222-222222222222";
const head = "b".repeat(40);
const freshHead = "e".repeat(40);
const originContext = Buffer.from(JSON.stringify({
  v: 1,
  owner: "tee8z",
  server_id: "srv_test",
  agent_id: "11111111-1111-4111-8111-111111111111",
})).toString("base64url");
const originProof = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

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

test("updateBranchRequest enforces [original run UUID, full lowercase 40-hex SHA] without text or extra args", () => {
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

test("updateBranchResponse handles positive, pending, no-op, denied, and ambiguous payloads fail-closed", () => {
  // Positive: fresh head returned.
  const updated = JSON.parse(updateBranchResponse(JSON.stringify({
    ok: true, action: "update_branch", status: "updated", head: freshHead, draft: true,
  }), 200));
  assert.equal(updated.status, "updated");
  assert.equal(updated.head, freshHead);
  assert.equal(updated.draft, true);

  // Accepted for processing (HTTP 202) without explicit status becomes pending.
  const pending202 = JSON.parse(updateBranchResponse(JSON.stringify({
    ok: true, action: "update_branch",
  }), 202));
  assert.equal(pending202.status, "pending");

  // Accepted for processing with explicit status is preserved.
  const accepted202 = JSON.parse(updateBranchResponse(JSON.stringify({
    ok: true, action: "update_branch", status: "accepted",
  }), 202));
  assert.equal(accepted202.status, "accepted");

  // No-op: already up to date with enrolled default base.
  const noop = JSON.parse(updateBranchResponse(JSON.stringify({
    ok: true, action: "update_branch", status: "up_to_date", head,
  }), 200));
  assert.equal(noop.status, "up_to_date");
  assert.equal(noop.head, head);

  // Denied / refused in 200 JSON fails closed.
  assert.throws(
    () => updateBranchResponse(JSON.stringify({ ok: false, error: "PR has merge conflicts" }), 200),
    /Order Up update_branch refused: PR has merge conflicts/,
  );
  assert.throws(
    () => updateBranchResponse(JSON.stringify({ error: "Unknown inbox action: update_branch" }), 200),
    /Order Up update_branch refused: Unknown inbox action: update_branch/,
  );

  // Ambiguous / malformed / empty / corrupted head fails closed.
  for (const [raw, status] of [
    ["", 200],
    ["", 204],
    ["<html>502</html>", 200],
    ["null", 200],
    ["[]", 200],
    ['"ok"', 200],
    [JSON.stringify({ ok: true, head: "not-a-sha" }), 200],
    [JSON.stringify({ ok: true, head: "E".repeat(40) }), 200],
  ]) {
    assert.throws(
      () => updateBranchResponse(raw, status),
      /Invalid update_branch response/,
    );
  }
});

test("synthetic loopback RPC transport exercises positive, no-op, denied, stale, and ambiguous outcomes", async () => {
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
    if (!res.ok) throw new Error(`order_up HTTP ${res.status}: ${raw}`);
    return JSON.parse(updateBranchResponse(raw, res.status));
  }

  try {
    // Missing proof fails locally with zero HTTP requests.
    await assert.rejects(() => invoke([runId, head], { proof: "" }), /conversation binding unavailable/);
    assert.equal(seen.length, 0);

    // Positive (200 updated).
    responder = () => ({ status: 200, body: { ok: true, action: "update_branch", status: "updated", head: freshHead } });
    const pos = await invoke([runId, head]);
    assert.equal(pos.status, "updated");
    assert.equal(pos.head, freshHead);
    assert.equal(seen.at(-1).originContext, originContext);
    assert.equal(seen.at(-1).originProof, originProof);
    assert.deepEqual(seen.at(-1).body, { action: "update_branch", run_id: runId, head });

    // Accepted for processing (202 pending).
    responder = () => ({ status: 202, body: { ok: true, action: "update_branch" } });
    const pending = await invoke([runId, head]);
    assert.equal(pending.status, "pending");

    // No-op (already up to date).
    responder = () => ({ status: 200, body: { ok: true, action: "update_branch", status: "up_to_date", head } });
    const noop = await invoke([runId, head]);
    assert.equal(noop.status, "up_to_date");

    // Denied (unsupported controller / policy / fork / hold / pinned parent / conflict).
    for (const [status, error] of [
      [400, "Unknown inbox action: update_branch"],
      [403, "Refused: hold active or unauthorized"],
      [403, "Refused: fork PRs cannot be updated"],
      [422, "Refused: merge conflict with enrolled default base"],
    ]) {
      responder = () => ({ status, body: { error } });
      await assert.rejects(() => invoke([runId, head]), new RegExp(`HTTP ${status}`));
    }

    // Stale (changed head / ref moved).
    responder = () => ({ status: 409, body: { error: "Stale head", current_head: freshHead } });
    await assert.rejects(() => invoke([runId, head]), /HTTP 409/);

    // Ambiguous (503 or malformed 200).
    responder = () => ({ status: 503, body: { error: "Unknown PR state" } });
    await assert.rejects(() => invoke([runId, head]), /HTTP 503/);
    responder = () => ({ status: 200, raw: "", contentType: "text/plain" });
    await assert.rejects(() => invoke([runId, head]), /Invalid update_branch response/);
  } finally {
    server.close();
  }
});
