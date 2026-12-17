import assert from "node:assert/strict";
import { test } from "node:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { after } from "node:test";
import { approvedIntake, createLificIntake, intakeConfig, hostedConfig, hostedReader, reserveWrite } from "./channels/server/lific-intake.mjs";

const tmp = mkdtempSync(tmpdir() + "/intake-");
after(() => rmSync(tmp, { recursive: true, force: true }));
const owner = "a".repeat(64);
const root = "b".repeat(64);
const eventId = "c".repeat(64);
const channel = "11111111-1111-4111-8111-111111111111";
const handoff = "d".repeat(64);
const nonce = "22222222-2222-4222-8222-222222222222";
const at = 1_800_000_000;
const route = { channel, root };
const backlink = `Buzz thread: buzz://message?channel=${channel}&id=${root}`;
const config = { owner, channel, origin: "https://lific.example.test", keyFile: "/etc/paseo-buzz/credentials/lific/key", project: 7 };
const issue = { id: 24, seq: 15, project_id: 7, identifier: "DEMO-3", description: backlink };
const newInput = (action, extra = {}) => ({
  ...route, action, request: `${action}/${at}/${nonce}`, ...extra,
});

function fixtures(settings = {}) {
  const calls = [];
  const committed = new Map();
  const relay = [];
  const receipts = [];
  const intake = createLificIntake({
    readRun: settings.readRun,
    journal: settings.journal ?? mkdtempSync(tmp + "/requests-"),
    config: settings.disabled ? null : settings.config ?? config,
    now: () => at,
    key: settings.key ?? (async () => "synthetic-fixture"),
    async cli(args, input) {
      if (args.includes("messages")) return { code: 0, stdout: JSON.stringify(settings.messages) };
      relay.push(args);
      if (args.includes("--handoff")) {
        await settings.beforeProof?.();
        return { code: 0, stdout: JSON.stringify({ reference: settings.handoffRef ?? "https://lific.example.test 7 24 15" }) };
      }
      if (args.includes("--receipt")) {
        receipts.push({ args, input });
        return settings.lostReceipt && receipts.length === 1
          ? { code: 1 } : { code: 0, stdout: JSON.stringify({ event_id: eventId }) };
      }
      return { code: settings.denied ? 1 : 0, stdout: '{"allowed":true}' };
    },
    async fetcher(url, options) {
      const parsed = new URL(url);
      const pathname = parsed.pathname;
      calls.push({ pathname, ...options });
      if (settings.missing && pathname.includes("/resolve/")) return new Response("", { status: 404 });
      if (settings.revoke && pathname.endsWith("/my-role")) settings.denied = true;
      let body;
      if (pathname === "/api/instance") body = { web_auto_login: false, capabilities: settings.old ? [] : ["idempotency-key"] };
      else if (pathname === "/api/auth/me") body = { id: settings.account ?? 3 };
      else if (pathname === "/api/projects/7") body = { id: 7, is_public: settings.public ?? false, identifier: settings.project ?? "DEMO" };
      else if (pathname === "/api/projects/7/my-role") body = { role: settings.role ?? "maintainer", is_admin: settings.admin ?? false };
      else if (pathname === "/api/issues/resolve/BUZZ-3" || pathname === "/api/issues/resolve/DEMO-3" || pathname === "/api/issues/24" || pathname === "/api/issues/25") {
        if (settings.revokeOnResolve && pathname.includes("/resolve/")) settings.denied = true;
        body = { ...issue, ...settings.issue };
      } else if (pathname === "/api/plans/resolve/DEMO-PLAN-2" || pathname === "/api/plans/8") {
        body = { id: 8, project_id: 7, identifier: "DEMO-PLAN-2", issue_id: settings.unanchored ? null : (settings.anchor ?? 24) };
      } else if (options.method === "POST") {
        const idempotency = options.headers["Idempotency-Key"];
        assert.match(idempotency, /^buzz-paseo-[0-9a-f]{64}$/);
        const previous = committed.get(idempotency);
        if (previous && previous.request !== options.body) return new Response("", { status: 409 });
        if (pathname === "/api/issues") body = issue;
        else if (pathname === "/api/plans") body = { id: 8, project_id: 7, identifier: "DEMO-PLAN-2" };
        else if (pathname === "/api/issues/24/comments") body = { id: 20, issue_id: 24 };
        else assert.fail(`unexpected write ${pathname}`);
        committed.set(idempotency, { request: options.body });
      } else if (pathname === "/api/issues/24/comments") {
        body = (settings.comments ?? []).slice(Number(parsed.searchParams.get("offset"))).slice(0, 100);
      } else assert.fail(`unexpected call ${pathname}`);
      return Response.json(body);
    },
  });
  return { intake, relay, calls, committed, receipts, writes: () => calls.filter((call) => call.method === "POST") };
}

test("opt-in is explicit and accepts a single configured channel and origin", () => {
  const env = { BUZZ_PASEO_OWNER: owner, BUZZ_LIFIC_INTAKE: "1", BUZZ_LIFIC_CHANNEL: channel,
    BUZZ_LIFIC_URL: config.origin, BUZZ_LIFIC_PROJECT_ID: "7", BUZZ_LIFIC_KEY_FILE: config.keyFile };
  assert.equal(intakeConfig(env), null);
  const local = { ...env, BUZZ_LIFIC_FIXTURE: "1", BUZZ_LIFIC_URL: "http://127.0.0.1:3344" };
  assert.deepEqual(intakeConfig(local), { ...config, origin: local.BUZZ_LIFIC_URL });
  for (const replacement of [{ BUZZ_LIFIC_FIXTURE: "0" }, { KUBERNETES_SERVICE_HOST: "cluster" }, { BUZZ_LIFIC_INTAKE: "0" }, { BUZZ_LIFIC_KEY_FILE: "relative" },
    { BUZZ_LIFIC_URL: "http://remote.example.test" }, { BUZZ_LIFIC_URL: "https://lific.example.test/internal" }]) {
    assert.equal(intakeConfig({ ...local, ...replacement }), null);
  }
});

test("permission denials occur before tracker writes", async () => {
  const create = newInput("create-issue", { title: "Synthetic", text: "Acceptance criterion" });
  for (const flags of [{ disabled: true }, { denied: true }, { role: "viewer" }, { role: "none" },
    { admin: true }, { public: true }, { old: true }]) {
    const world = fixtures(flags);
    await assert.rejects(world.intake.apply(create));
    assert.deepEqual(world.writes(), []);
    assert.deepEqual(world.receipts, []);
    if (flags.disabled || flags.denied) assert.deepEqual(world.calls, []);
  }
  const world = fixtures();
  assert.equal((await world.intake.access({ ...route, channel: nonce })).enabled, false);
  assert.deepEqual(world.calls, []);
});

test("creates backlog issues and plans with criteria and backlinks, using no dispatch path", async () => {
  const world = fixtures();
  const result = await world.intake.apply(newInput("create-issue", { title: "Synthetic", text: "Acceptance criterion" }));
  assert.deepEqual(result, { project: "DEMO", id: 24, identifier: "DEMO-3",
    url: "https://lific.example.test/#/DEMO/issues/DEMO-3", eventId });
  const payload = JSON.parse(world.writes()[0].body);
  assert.equal(payload.status, "backlog");
  assert.equal(payload.description, `## Acceptance criteria\n\nAcceptance criterion\n\n${backlink}`);
  const plan = await world.intake.apply(newInput("create-plan", { title: "Work plan", text: "Tests pass" }));
  assert.equal(plan.url, "https://lific.example.test/#/DEMO/plans/8");
  assert.match(JSON.parse(world.writes()[1].body).steps[0].description, /buzz:\/\/message/);
  assert.deepEqual(world.writes().map((call) => call.pathname), ["/api/issues", "/api/plans"]);
  assert.equal(world.receipts.length, 2);
});

test("a lost receipt replays the same Lific request and signed Buzz reply inputs", async () => {
  const world = fixtures({ lostReceipt: true });
  const input = newInput("create-issue", { title: "Synthetic", text: "Acceptance criterion" });
  await assert.rejects(world.intake.apply(input), /Lific saved the update/);
  await world.intake.apply(input);
  assert.equal(world.committed.size, 1);
  assert.deepEqual(world.receipts[0], world.receipts[1]);
  await assert.rejects(world.intake.apply({ ...input, text: "Changed" }), /request changed/);
  await assert.rejects(world.intake.apply({ ...input, request: `create-issue/${at - 43_201}/${nonce}` }), /expired/);
  assert.equal(world.receipts.length, 2);
});

test("linking an anchored plan records criteria on the issue, across both tools", async () => {
  const world = fixtures({ role: "viewer" });
  await world.intake.apply(newInput("link", { ref: "DEMO-PLAN-2", text: "Exercise the synthetic flow" }));
  assert.equal(world.writes()[0].pathname, "/api/issues/24/comments");
  const { content } = JSON.parse(world.writes()[0].body);
  assert.match(content, /DEMO\/plans\/8/);
  assert.match(content, /Exercise the synthetic flow/);
  assert.ok(content.endsWith(backlink));
  const missing = fixtures({ unanchored: true });
  await assert.rejects(missing.intake.apply(newInput("link", { ref: "DEMO-PLAN-2", text: "link" })), /Anchor the plan/);
  assert.deepEqual(missing.writes(), []);
});

test("handoff binding needs explicit UI invocation and exact verified issue coordinates", async () => {
  const input = newInput("bind-handoff", { ref: "DEMO-3", handoff });
  const world = fixtures();
  await assert.rejects(world.intake.apply(input), /verified Order Up delivery/);
  assert.deepEqual(world.calls, []);
  for (const flags of [{ handoffRef: "https://other.example.test 7 24 15" },
    { handoffRef: "https://lific.example.test 8 24 15" }, { issue: { seq: 16 } },
    { handoffRef: "https://lific.example.test 7 25 15" }, { issue: { project_id: 8 } }, { issue: { description: "unlinked" } }]) {
    const rejected = fixtures(flags);
    await assert.rejects(rejected.intake.apply(input, true));
    assert.deepEqual(rejected.writes(), []);
  }
  await world.intake.apply(input, true);
  assert.deepEqual(world.writes(), []);
  assert.match(world.receipts[0].input, new RegExp(handoff));
});

test("posts decisions, progress, and PR evidence in both places without touching issue status", async () => {
  for (const category of ["decision", "progress", "pr"]) {
    const world = fixtures({ issue: { description: "" }, comments: [{ content: backlink }] });
    const input = newInput("sync", { ref: "DEMO-3", text: "Synthetic result", category,
      pr: "https://github.com/example/demo/pull/7" });
    if (category === "pr") await assert.rejects(world.intake.apply({ ...input, pr: "https://github.com.example/pull/7" }), /GitHub pull request/);
    await world.intake.apply(input);
    const [write] = world.writes();
    assert.equal(write.pathname, "/api/issues/24/comments");
    const comment = JSON.parse(write.body).content;
    assert.match(comment, /Synthetic result/);
    assert.ok(comment.endsWith(backlink));
    assert.match(world.receipts[0].input, /Synthetic result/);
  }
});

test("declining the agent prompt prevents both writes", async () => {
  const world = fixtures();
  const input = newInput("create-issue", { title: "Synthetic", text: "Test approval" });
  const server = { async elicitInput({message}) {
    assert.ok(message.includes(config.origin) && message.includes(input.title) && message.includes(input.text) && message.includes(backlink.slice(13)));
    return { action: "decline" };
  } };
  await assert.rejects(approvedIntake(server, world.intake, config, input), /not approved/);
  assert.equal(world.writes().length + world.receipts.length, 0);
});

test("revocation during lookup and nil nonce fail before writing", async () => {
  const world = fixtures({ revoke: true });
  const input = newInput("create-issue", { title: "Synthetic", text: "Test scope" });
  await assert.rejects(world.intake.apply(input));
  const fresh = fixtures();
  const request = input.request.replace(nonce, "00000000-0000-0000-0000-000000000000");
  await assert.rejects(fresh.intake.apply({ ...input, request }), /Invalid or expired/);
  assert.equal(fresh.relay.length + fresh.calls.length, 0);
  assert.equal(world.writes().length + world.receipts.length, 0);
});

test("retry cannot redirect to a different anchor after a lost receipt", async () => {
  const journal = mkdtempSync(tmp + "/replay-");
  const input = newInput("link", { ref: "DEMO-PLAN-2", text: "Test replay" });
  await assert.rejects(fixtures({ journal, lostReceipt: true }).intake.apply(input), /Lific saved/);
  const changed = fixtures({ journal, anchor: 25, issue: { id: 25, identifier: "DEMO-4" } });
  await assert.rejects(changed.intake.apply(input), /request changed/);
  assert.equal(changed.writes().length, 0);
});

test("a backlink on the second page permits evidence", async () => {
  const comments = [...Array(100).fill({ content: "progress" }), { content: backlink }];
  const world = fixtures({ issue: { description: "" }, comments });
  await world.intake.apply(newInput("sync", { ref: "DEMO-3", category: "decision", text: "Decision" }));
  assert.equal(world.writes().length, 1);
});

test("an interrupted reservation and concurrent retries preserve the first complete digest", async () => {
  const journal = mkdtempSync(tmp + "/atomic-");
  writeFileSync(journal + "/.pending-" + nonce, "partial");
  await Promise.all(Array.from({ length: 8 }, () => reserveWrite(journal, nonce, ["first"])));
  await assert.rejects(reserveWrite(journal, nonce, ["second"]), /request changed/);
});

test("replay preserves the account and thread across credential rotation", async () => {
  const journal = mkdtempSync(tmp + "/identity-");
  const input = newInput("create-issue", { title: "Synthetic", text: "Scope" });
  let reads = 0;
  const first = fixtures({ journal, key: async () => String(++reads) });
  await first.intake.apply(input);
  assert.equal(reads, 1);
  const changed = fixtures({ journal, account: 4 });
  await assert.rejects(changed.intake.apply(input), /request changed/);
  assert.equal(changed.writes().length, 0);
  const rotated = fixtures({ journal });
  await assert.rejects(rotated.intake.apply({ ...input, root: "f".repeat(64) }), /request changed/);
  assert.equal(rotated.writes().length, 0);
  await rotated.intake.apply(input);
});

test("chat drafts one scoped issue from an authorized conversation without writing", async () => {
  const messages = [
    { kind: 9, id: root, tags: [["h", channel]], content: "Restore the attachment" },
    { kind: 9, id: eventId, tags: [["h", channel], ["e", root, "", "root"]], content: "Verify DEMO-3 after restart" },
    { kind: 9, id: handoff, tags: [["h", nonce], ["e", root, "", "root"]], content: "Verify DEMO-99" },
  ];
  const world = fixtures({ messages });
  const result = await world.intake.draft(route);
  assert.equal(result.title, messages[0].content);
  assert.equal(result.text, messages[1].content);
  assert.deepEqual(result.refs, ["DEMO-3"]);
  assert.equal(result.matches[0].ref, "DEMO-3");
  assert.equal(world.writes().length + world.receipts.length, 0);
  await assert.rejects(fixtures({ messages, denied: true }).intake.draft(route));
  await assert.rejects(world.intake.draft({ ...route, channel: nonce }));
});

test("chat confirms save only and replays the original request after an ambiguous reply", async () => {
  const world = fixtures({ lostReceipt: true });
  const input = newInput("create-issue", { title: "Synthetic", text: "Verify after restart" });
  const server = { async elicitInput({ message }) {
    assert.match(message, /Save to backlog/);
    assert.ok(message.includes(backlink.slice(13)) && !message.includes(nonce));
    return { action: "accept", content: { share: true } };
  } };
  await assert.rejects(approvedIntake(server, world.intake, config, input), /Retry unchanged/);
  await approvedIntake(server, world.intake, config, input);
  assert.equal(world.committed.size, 1);
  assert.deepEqual(world.receipts[0], world.receipts[1]);
  assert.ok(world.writes().every((request) => request.pathname === "/api/issues"));
  await assert.rejects(approvedIntake(server, world.intake, config, { ...input, action: "queue" }));
});

test("only current, scoped controller events mirror progress, decisions and PRs", async () => {
  const target = { ...config, repository: "example/demo", branch: "main" };
  const update = { ...target, ...route, ref: "DEMO-3", issue: 24, seq: 15, at, nonce, current: async () => true,
    category: "progress", text: "Tests running" };
  for (const category of ["decision", "pr", "progress"]) {
    const world = fixtures({ config: target });
    const event = { ...update, category, pr: category === "pr" ? "https://github.com/example/demo/pull/1" : undefined };
    await world.intake.onDelivery(event);
    await world.intake.onDelivery(event);
    assert.equal(world.committed.size, 1);
    assert.deepEqual(world.receipts[0], world.receipts[1]);
  }
  for (const override of [{ current: undefined }, { owner: root }, { issue: 25 }, { branch: "other" },
    { seq: 16 }, { current: async () => false }, { category: "pr", pr: "https://github.com/example/other/pull/1" }]) {
    const world = fixtures({ config: target });
    await assert.rejects(world.intake.onDelivery({ ...update, ...override }));
    assert.equal(world.writes().length + world.receipts.length, 0);
  }
});

test("a changed status after reply loss does not change the signed receipt", async () => {
  const settings = { lostReceipt: true, issue: { status: "backlog" } };
  const world = fixtures(settings);
  const input = newInput("create-issue", { title: "Synthetic", text: "Fixture" });
  await assert.rejects(world.intake.apply(input), /Lific saved/);
  settings.issue.status = "active";
  assert.equal((await world.intake.apply(input)).status, "active");
  assert.deepEqual(world.receipts[0], world.receipts[1]);
  assert.equal(world.committed.size, 1);
});

test("the enrolled target appears in the chat preview and concurrent confirmations cannot duplicate it", async () => {
  const settings = { ...config, repository: "example/demo", branch: "release" };
  const world = fixtures({ config: settings });
  const input = newInput("create-issue", { title: "Fixture", text: "Review branch" });
  const preview = { async elicitInput({ message }) {
    assert.ok(message.includes("example/demo") && message.includes("release"));
    return { action: "accept", content: { share: true } };
  } };
  const first = approvedIntake(preview, world.intake, settings, input);
  await assert.rejects(approvedIntake(preview, world.intake, settings, input), /open confirmation/);
  await first;
  assert.equal(world.committed.size, 1);
});

test("oversized chat fields fail before any prompts or reads", async () => {
  const world = fixtures();
  for (const extra of [{ ref: "a".repeat(65) }, { title: "界".repeat(90) }, { pr: "x".repeat(513) }]) {
    const input = newInput("create-issue", { title: "Test", text: "Criteria", ...extra });
    await assert.rejects(approvedIntake({}, world.intake, config, input), /Invalid task fields/);
  }
  assert.equal(world.calls.length + world.relay.length, 0);
});

test("malformed drafts cannot probe another user's thread", async () => {
  const world = fixtures();
  for (const extra of [{ root: [root] }, { channel: nonce }, { ref: "DEMO-3" }, { text: "x".repeat(4001) }]) {
    await assert.rejects(approvedIntake({}, world.intake, config, { ...route, action: "draft", ...extra }));
  }
  assert.equal(world.calls.length + world.relay.length, 0);
});

test("link confirmation names the exact destination and detects a changed issue", async () => {
  const settings = { issue: { id: 24 } };
  const world = fixtures(settings);
  const server = { async elicitInput({ message }) {
    assert.ok(message.includes("https://lific.example.test/#/DEMO/issues/DEMO-3"));
    settings.issue.id = 25;
    return { action: "accept", content: { share: true } };
  } };
  await assert.rejects(approvedIntake(server, world.intake, config, newInput("link", {
    ref: "DEMO-3", text: "Verify" })), /destination changed/);
  assert.equal(world.writes().length, 0);
});

test("a confirmed delivery survives restart and a sequence change without a second comment", async () => {
  const target = { ...config, repository: "example/demo", branch: "main" };
  const event = { ...target, ...route, ref: "DEMO-3", issue: 24, seq: 15, at, nonce,
    current: async () => true, category: "progress", text: "Tests running" };
  const journal = mkdtempSync(tmp + "/restart-");
  const first = fixtures({ config: target, journal, lostReceipt: true });
  await assert.rejects(first.intake.onDelivery(event), /did not confirm/);
  assert.equal(first.writes().length, 1);
  const retry = fixtures({ config: target, journal, issue: { seq: 16 } });
  await retry.intake.onDelivery(event);
  assert.deepEqual(retry.receipts, first.receipts);
  for (const override of [{ text: "Changed" }, { seq: 16 }, { current: async () => false }]) {
    await assert.rejects(retry.intake.onDelivery({ ...event, ...override }));
  }
  assert.equal(retry.writes().length, 0);
  assert.equal(retry.receipts.length, 1);
});

test("invalid update references cannot enter the write path", async () => {
  const world = fixtures({ missing: true });
  const input = newInput("sync", { category: "progress", text: "Checked", ref: "DEMO-3" });
  assert.deepEqual(await world.intake.submit(input), { invalidReference: true });
  await assert.rejects(world.intake.submit({ ...input, ref: "DEMO-PLAN-2" }), /issue ID/);
  assert.equal(world.writes().length, 0);
});

test("backlog retry, owner preview and authenticated Order Up return share one thread", async () => {
  const repository = "voltagecloud/ghost-kitchen";
  const target = { ...config, repository, branch: "main", controllerOwner: "operator" };
  const title = "Document backlog retries";
  const text = "Explain why a lost receipt must reuse the same request.";
  const description = `## Acceptance criteria\n\n${text}\n\n${backlink}`;
  let reads = 0;
  const row = { ...route, owner, target: "ghost-kitchen", branch: "main", repository, handoff,
    origin: config.origin, project: 7, issue: 24, seq: 15, run: nonce, stage: "queued" };
  const settings = { lostReceipt: true, config: target, issue: { title, description, status: "backlog" },
    readRun: async () => { reads++; return row; } };
  const world = fixtures(settings);
  const save = newInput("create-issue", { title, text });
  await assert.rejects(world.intake.submit(save), /did not confirm/);
  await world.intake.submit(save);
  assert.equal(world.committed.size, 1);
  assert.equal(JSON.parse(world.writes()[0].body).description, description);
  const ref = "DEMO-3";
  const task = await world.intake.prepareQueue({ ...route, ref });
  assert.equal(task.instructions, `Lific issue: https://lific.example.test 7 24 15\n${description}`);
  assert.equal(task.operation, "order-up.enqueue.lific.v1");
  assert.equal(reads, 0);
  const request = { handoff, ref, at, nonce };
  await world.intake.returnRun(request);
  assert.equal(world.committed.size, 1);
  Object.assign(row, { stage: "pr_open", head: "f".repeat(40), pr: `https://github.com/${repository}/pull/999999` });
  await assert.rejects(world.intake.returnRun(request), /request changed/);
  request.nonce = crypto.randomUUID();
  row.head = null;
  await assert.rejects(world.intake.returnRun(request), /Missing published/);
  row.head = "f".repeat(40);
  await world.intake.returnRun(request);
  settings.issue.seq = 16;
  await world.intake.returnRun(request);
  assert.equal(world.committed.size, 2);
  assert.deepEqual(world.receipts.at(-1), world.receipts.at(-2));
  assert.ok(world.receipts.at(-1).input.includes(row.pr));
  for (const { args } of world.receipts) {
    assert.equal(args[args.indexOf("--root") + 1], root);
    assert.equal(args[args.indexOf("--channel") + 1], channel);
  }
  for (const change of [{ owner: root }, { handoff: root }, { root: owner }, { issue: 25 }, { seq: 16 },
    { pr: "https://github.com/example/demo/pull/1" }, { branch: "next" }, { head: null }]) {
    const bad = fixtures({ ...settings, readRun: async () => ({ ...row, ...change }) });
    await assert.rejects(bad.intake.returnRun(request));
    assert.equal(bad.writes().length + bad.receipts.length, 0);
  }
  let allowed = true;
  const revoked = fixtures({ ...settings, readRun: async () => {
    if (!allowed) return null;
    allowed = false;
    return row;
  } });
  await assert.rejects(revoked.intake.returnRun(request));
  assert.equal(revoked.writes().length + revoked.receipts.length, 0);
});

test("stalled controller reads leave linked backlog previews available", async () => {
  const target = { ...config, repository: "voltagecloud/ghost-kitchen", branch: "main", controllerOwner: "operator" };
  const world = fixtures({ config: target, readRun: () => new Promise(() => {}),
    issue: { title: "Linked issue", status: "backlog", description: "Existing acceptance criteria" },
    comments: [{ content: backlink }] });
  const ref = "DEMO-3";
  for (let i = 0; i < 2; i++) {
    const controller = new AbortController();
    const result = world.intake.returnRun({ handoff, ref, at, nonce }, controller.signal);
    await Promise.resolve();
    controller.abort();
    await assert.rejects(result, { name: "AbortError" });
  }
  await assert.rejects(world.intake.returnRun({ handoff, ref, at, nonce }), /busy/);
  const task = await world.intake.prepareQueue({ ...route, ref });
  assert.match(task.instructions, /Existing acceptance criteria/);
  assert.equal(world.writes().length, 0);
});

test("slow relay proofs cannot accumulate returns or block backlog access", async () => {
  const target = { ...config, repository: "voltagecloud/ghost-kitchen", branch: "main", controllerOwner: "operator" };
  const waiting = Promise.withResolvers();
  const release = Promise.withResolvers();
  let proofs = 0;
  const world = fixtures({ config: target, issue: { status: "backlog", title: "Test" },
    beforeProof: () => {
      if (++proofs === 2) waiting.resolve();
      return release.promise;
    },
    readRun: async () => ({ ...target, ...route, handoff, target: "ghost-kitchen",
      run: nonce, issue: 24, seq: 15, stage: "queued" }) });
  const ref = "DEMO-3";
  const update = () => world.intake.returnRun({ handoff, ref, at, nonce: crypto.randomUUID() });
  const pending = Promise.all([update(), update()]);
  await waiting.promise;
  await assert.rejects(update(), /busy/);
  await world.intake.prepareQueue({ ...route, ref });
  release.resolve();
  await pending;
  assert.equal(world.receipts.length, 2);
  assert.equal(world.writes().length, 0);
});

test("hosted enrollment stays separate from the loopback fixture and pins the controller", async () => {
  const env = { KUBERNETES_SERVICE_HOST: "cluster", BUZZ_LIFIC_HOSTED: "1", BUZZ_PASEO_OWNER: owner,
    BUZZ_LIFIC_URL: "https://lific.buzz-lific.svc.cluster.local", BUZZ_LIFIC_PROJECT_ID: "7",
    BUZZ_LIFIC_CHANNEL: channel, BUZZ_LIFIC_CONTROLLER_OWNER: "operator", BUZZ_LIFIC_KEY_FILE: "/var/run/ghost-kitchen-lific/key",
    BUZZ_LIFIC_REPOSITORY: "voltagecloud/ghost-kitchen", BUZZ_LIFIC_BRANCH: "main" };
  assert.equal(intakeConfig(env), null);
  assert.equal(hostedConfig(env, 1000), null);
  assert.equal(hostedConfig({ ...env, BUZZ_LIFIC_KEY_FILE: config.keyFile }, 65532), null);
  assert.equal(hostedConfig(env, 65532).hosted, true);
  for (const change of [{ BUZZ_LIFIC_HOSTED: "" }, { BUZZ_LIFIC_FIXTURE: "1" }, { BUZZ_LIFIC_INTAKE: "1" },
    { BUZZ_LIFIC_URL: "http://localhost" }, { BUZZ_LIFIC_URL: "https://untrusted.test" },
    { BUZZ_LIFIC_BRANCH: "other" }, { BUZZ_LIFIC_REPOSITORY: "example/demo" }, { BUZZ_LIFIC_CONTROLLER_OWNER: "" }]) {
    assert.equal(hostedConfig({ ...env, ...change }, 65532), null);
  }
  assert.equal(hostedReader(env), null);
  const enrolled = { ...env, ORDER_UP_SERVER_API: "http://127.0.0.1:8741", ORDER_UP_API_TOKEN: "z".repeat(32) };
  assert.equal(hostedReader({ ...enrolled, ORDER_UP_SERVER_API: "https://other.test" }), null);
  const read = hostedReader(enrolled, async (url, options) => {
    assert.equal(url, "http://127.0.0.1:8741/api/v1/rpc");
    assert.deepEqual(JSON.parse(options.body), { action: "lific_status", root, handoff });
    assert.equal(options.headers["X-Order-Up-Token"], enrolled.ORDER_UP_API_TOKEN);
    assert.equal(options.redirect, "error");
    return Response.json({ stage: "queued" });
  });
  assert.deepEqual(await read(handoff, undefined, root), { stage: "queued" });
  await assert.rejects(read(handoff, undefined, "bad"));
  await assert.rejects(hostedReader(enrolled, async () => new Response(null, { status: 403 }))(handoff, undefined, root));
});

test("hosted return pins the original thread and revision without tracker writes", async () => {
  const repository = "voltagecloud/ghost-kitchen";
  const row = { ...route, owner, target: "ghost-kitchen", branch: "main", repository, handoff,
    origin: config.origin, project: 7, issue: 24, seq: 15, run: nonce, stage: "pr_open",
    head: "f".repeat(40), pr: `https://github.com/${repository}/pull/999999` };
  const settings = { config: { ...config, hosted: true, repository, branch: "main", controllerOwner: "operator" },
    project: "BUZZ", issue: { identifier: "BUZZ-3", title: "Task", status: "backlog" },
    readRun: async () => row, lostReceipt: true };
  const world = fixtures(settings);
  const request = { root, handoff, ref: "BUZZ-3", at, nonce };
  await assert.rejects(world.intake.apply(newInput("create-issue", { title: "Task", text: "Criteria" })), /unavailable/);
  assert.equal((await world.intake.prepareQueue({ ...route, ref: request.ref })).operation, "order-up.enqueue.lific.v1");
  const revoked = fixtures({ ...settings, revokeOnResolve: true });
  await assert.rejects(revoked.intake.prepareQueue({ ...route, ref: request.ref }), /could not verify pilot thread access/);
  assert.equal(revoked.writes().length, 0);
  await assert.rejects(world.intake.returnRun({ ...request, root: eventId }), /binding/);
  await assert.rejects(world.intake.returnRun({ ...request, at: at - 721 }), /Expired/);
  settings.issue.seq = 16;
  await assert.rejects(world.intake.returnRun(request), /Issue changed/);
  settings.issue.seq = 15;
  assert.equal(world.receipts.length, 0);
  await assert.rejects(world.intake.returnRun(request), /Buzz/);
  await world.intake.returnRun(request);
  assert.equal(world.receipts.length, 2);
  assert.deepEqual(world.receipts[0], world.receipts[1]);
  assert.ok(world.receipts[0].args.includes(root));
  assert.ok(world.receipts[0].input.includes(row.pr));
  assert.equal(world.writes().length, 0);
});
