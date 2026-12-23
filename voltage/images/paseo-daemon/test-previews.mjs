import assert from "node:assert/strict";
import { createHash, createHmac } from "node:crypto";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { readPreview, writePreview } from "./channels/server/previews.mjs";
import { previewItems } from "./channels/shared/previews.mjs";

test("signed hosted share, authorized media, replacement and exact feedback", async t => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "preview-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  // A synthetic layout with a narrow and a wide bar. Never contact a relay.
  const pair = [
    "iVBORw0KGgoAAAANSUhEUgAAAAgAAAAGCAAAAADbboAnAAAAFElEQVR4nGO4AwUMCIaGBk4GFAAA8sclCe2e270AAAAASUVORK5CYII=",
    "iVBORw0KGgoAAAANSUhEUgAAAAgAAAAGCAAAAADbboAnAAAAFElEQVR4nGO4AwUMCIYGGGBlQAEAPV8cmYgstvcAAAAASUVORK5CYII=",
  ];
  async function store(bytes) {
    const digest = createHash("sha256").update(bytes).digest("hex");
    await writeFile(path.join(dir, digest), bytes);
    return digest;
  }
  const files = await Promise.all(pair.map(png => store(Buffer.from(png, "base64"))));
  await writeFile(path.join(dir, "buzz"), `#!/usr/bin/env node
const args = process.argv.slice(2);
if (args.length !== 3 || args[0] !== "media" || args[1] !== "get" || !/^[0-9a-f]{64}$/.test(args[2]) ||
    process.env.ORDER_UP_API_TOKEN || process.env.BUZZ_AUTH_TAG !== "fixture") process.exit(1);
process.stdout.write(require("node:fs").readFileSync(process.env.HOME + "/" + args[2]));`, { mode: 0o700 });

  const run_id = "11111111-1111-4111-8111-111111111111";
  const agentId = "22222222-2222-4222-8222-222222222222";
  const origin = { v: 1, owner: "owner", server_id: "srv", agent_id: agentId, workspace_id: null };
  const context = Buffer.from(JSON.stringify(origin)).toString("base64url");
  const sign = value => createHmac("sha256", "synthetic-key").update(value).digest("hex");
  const env = { ORDER_UP_SERVER_API: "http://127.0.0.1:8741", ORDER_UP_API_TOKEN: "token",
    ORDER_UP_ORIGIN_CONTEXT: context, ORDER_UP_ORIGIN_PROOF: sign(context),
    PATH: dir + ":" + process.env.PATH, HOME: dir, BUZZ_AUTH_TAG: "fixture" };
  const binding = { parent_unavailable: false, run_id, owner: origin.owner, paseo_server_id: origin.server_id, conversation_agent_id: agentId };
  const run = { binding, attempt: 1, run_id, pending_question: { prompt: "Still here?" } };
  let writes = 0, withdraw = false;
  t.mock.method(globalThis, "fetch", async (url, { headers, method, body, redirect }) => {
    assert.equal(redirect, "error");
    assert.equal(headers["X-Order-Up-Token"], "token");
    assert.equal(headers["X-Order-Up-Local"], "1");
    const base = env.ORDER_UP_SERVER_API + "/api/v1/";
    if (url === base + "kitchen") return Response.json(binding);
    if (method === "GET") {
      assert.equal(url, base + "paseo/threads/runs/" + run_id + "?after_seq=" + Number.MAX_SAFE_INTEGER);
      const response = Response.json(run);
      if (withdraw) run.shares = [];
      return response;
    }
    writes++;
    const input = JSON.parse(body);
    assert.equal(input.recipient, origin.owner);
    if (url === base + "runs/" + run_id + "/shares") {
      assert.equal(input.conversation_agent_id, undefined);
      assert.ok(headers["X-Order-Up-Submission-Id"]);
      if (headers["X-Order-Up-Origin-Proof"] !== sign(headers["X-Order-Up-Origin-Context"])) {
        return new Response(null, { status: 403 });
      }
      const old = run.shares[0];
      if (!old || input.revision > old.revision) {
        run.shares = [{ ...input, run_id, conversation_agent_id: agentId, options: [], created: new Date().toISOString() }];
      }
    } else {
      assert.equal(url, base + "runs/" + run_id + "/reply");
      assert.deepEqual(input, { ...key, recipient: origin.owner, conversation_agent_id: agentId, answer: "Wider" });
      run.shares[0].answer = input.answer;
    }
    return Response.json(run.shares[0]);
  });
  const key = { attempt: 1, item_id: "layout", revision: 1 };
  const expires = Math.floor(Date.now() / 1000) + 300;
  const input = { ...key, summary: "Width", question: "Which?", artifact_ref: ["buzz-v1", "pair", expires, ...files].join(":") };
  const publish = data => writePreview(env, origin, "share_result", run_id, data);
  const reply = () => writePreview(env, origin, "reply_share", run_id, { ...key, answer: "Wider" });
  await assert.rejects(publish(input), /unavailable/);
  assert.equal(writes, 0);
  run.shares = [];
  await assert.rejects(publish({ ...input, recipient: "other" }));
  await assert.rejects(writePreview({ ...env, ORDER_UP_ORIGIN_PROOF: "0".repeat(64) }, origin, "share_result", run_id, input));
  const text = await publish(input);
  assert.equal(await publish(input), text);
  const msg = { type: "assistant_message", text };
  for (const other of [{ text: "Which?" }, { hidden: true }, { messageId: "buzz-event:" + "a".repeat(64) }]) {
    assert.equal(previewItems({ ...msg, ...other }, "complete"), undefined);
  }
  const { text: fallback, ...target } = previewItems(msg, "complete").items[0].data;
  assert.equal(fallback, "Width\nWhich?");
  const read = (extra = {}) => readPreview({ ...target, agentId, ...extra }, env);
  assert.deepEqual((await read()).content, pair.map(data => "data:image/png;base64," + data));
  await assert.rejects(read({ agentId: run_id }));
  await assert.rejects(read({ attempt: 2 }));
  for (const field of ["recipient", "conversation_agent_id", "run_id", "attempt"]) {
    const old = run.shares[0][field];
    run.shares[0][field] = "other";
    await assert.rejects(read());
    await assert.rejects(reply());
    run.shares[0][field] = old;
  }
  for (const [object, field, value] of [[binding, "parent_unavailable", true], [run, "superseded_by", agentId]]) {
    const old = object[field];
    object[field] = value;
    const previous = writes;
    await assert.rejects(read(), /unavailable/);
    await assert.rejects(reply(), /unavailable/);
    await assert.rejects(publish(input), /unavailable/);
    assert.equal(writes, previous);
    assert.equal(previewItems(msg, "complete").items[0].data.text, fallback);
    object[field] = old;
  }
  run.shares[0].artifact_ref = input.artifact_ref.replace(String(expires), "1000000000");
  await assert.rejects(reply(), /unavailable/);
  run.shares[0].artifact_ref = input.artifact_ref;
  assert.equal(await reply(), "Feedback recorded.");
  assert.equal(await reply(), "Feedback recorded.");
  assert.equal((await read()).answered, true);
  const report = "Synthetic report";
  const ref = "buzz-v1:report:" + expires + ":";
  await publish({ ...input, revision: 2, artifact_ref: ref + await store(report) });
  const before = writes;
  await assert.rejects(reply());
  assert.equal(writes, before);
  await assert.rejects(read());
  const replacement = () => read({ revision: 2 });
  assert.equal((await replacement()).answered, false);
  assert.deepEqual((await replacement()).content, [report]);
  const valid = run.shares[0].artifact_ref;
  for (const bad of [undefined, "http://localhost", ref + files[0], ref + "0".repeat(64),
    ref + await store("a".repeat(32769)), valid.replace(String(expires), "1000000000"),
    input.artifact_ref.replace(files[0], await store("wrong type"))]) {
    run.shares[0].artifact_ref = bad;
    await assert.rejects(replacement(), /Preview unavailable/);
  }
  run.shares[0].artifact_ref = valid;
  withdraw = true;
  await assert.rejects(replacement());
  await assert.rejects(replacement());
  withdraw = false;
  const { artifact_ref, ...plain } = input;
  run.shares = [{ ...plain, run_id, author_agent_id: agentId, recipient: origin.owner, conversation_agent_id: agentId }];
  await assert.rejects(read());
  assert.equal(await reply(), "Feedback recorded.");
  assert.equal(run.pending_question.prompt, "Still here?");
});
