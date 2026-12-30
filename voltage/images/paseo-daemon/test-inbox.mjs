import { EventEmitter } from "node:events";
import { PassThrough } from "node:stream";
import assert from "node:assert/strict";
import { mkdtemp, mkdir, writeFile, readFile, appendFile, chmod, rm } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { createInbox, createInboxPush } from "./channels/server/inbox.mjs";
import { MAX_BRIDGES } from "./channels/server/bridge-capacity.mjs";
import { createThreads } from "./channels/server/threads.mjs";
import { createInboxActions } from "./channels/server/inbox-actions.mjs";

const hex = (n) => n.toString(16).padStart(64, "0");
const channel = "6f1c1b2e-3d4a-4b5c-8d9e-0f1a2b3c4d5e";
const threadAgentId = "d04eebc2-82dc-4099-8354-02dca80c2c14";
const agentId = "c04eebc2-82dc-4099-8354-02dca80c2c14";
const item = { type: "thread", channel, root_id: hex(1), latest_event_id: hex(2),
  latest_event_time: Math.floor(Date.now() / 1000), mentioning_author: hex(3), mentioned_key: hex(4), preview: "Please check this", unread: true };
const fixture = await mkdtemp(path.join(os.tmpdir(), "buzz-inbox-test-"));
const oldPath = process.env.PATH;
const oldFixture = process.env.INBOX_FIXTURE;
const feeds = [];
const until = async (predicate) => {
  for (let n = 0; n < 300; n++) { if (await predicate()) return; await delay(10); }
  throw new Error("fixture did not reach expected state");
};
try {
  process.env.PATH = `${fixture}:${oldPath}`;
  process.env.INBOX_FIXTURE = fixture;
  await writeFile(path.join(fixture, "lines"), "");
  await writeFile(path.join(fixture, "calls"), "");
  const source = `#!/usr/bin/env node
import fs from 'node:fs';
const home=process.env.INBOX_FIXTURE, args=process.argv.slice(2), name=process.argv[1].split('/').pop();
fs.appendFileSync(home+'/calls',JSON.stringify({name,args,pid:process.pid})+'\\n');
if(args.includes('--help')) { if(fs.existsSync(home+'/unsupported')) process.exit(1);console.log('--watch read');process.exit(0); }
if(name==='paseo') {
  if(args.includes('ls')) console.log(JSON.stringify(fs.existsSync(home+'/session')?[{id:fs.readFileSync(home+'/session','utf8'),provider:'buzz-threads'}]:[]));
  else if(args[0]==='import') { if(args.at(-1)==='buzz-inbox'){if(!fs.existsSync(home+'/session')) fs.writeFileSync(home+'/session', '${agentId}'); console.log(JSON.stringify({agentId:fs.readFileSync(home+'/session','utf8')}));}else console.log(JSON.stringify({agentId:'${threadAgentId}'})); }
  else if(args.includes('send')) console.log('{}');
  else if(args.includes('run')) console.log(JSON.stringify({agentId:'${agentId}'}));
} else if(args.includes('read')) { process.exit(fs.existsSync(home+'/fail-read')?2:0); }
else if(args.includes('messages')) console.log(JSON.stringify([{id:'${item.root_id}',kind:9,pubkey:'${hex(5)}',tags:[['h','${channel}']]}]));
else if(args.includes('workspace')) console.log(JSON.stringify([{directory:'team',channel:'${channel}'}]));
else {
  if(fs.existsSync(home+'/exit')) process.exit(2);
  if(fs.existsSync(home+'/degraded')) { console.log(JSON.stringify({type:'status',status:'connected',message:''}));setTimeout(()=>{console.log(JSON.stringify({type:'status',status:'degraded',message:'fixture degraded'}));console.log(JSON.stringify({...${JSON.stringify({ ...item, unread: false })},latest_event_id:process.pid.toString(16).padStart(64,'0')}));},2);setTimeout(()=>process.exit(2),50); } else {
  let offset=0;
  setInterval(()=>{const text=fs.readFileSync(home+'/lines','utf8'); process.stdout.write(text.slice(offset));offset=text.length;},10);
  }
}
`;
  for (const command of ["buzz", "paseo"]) { await writeFile(path.join(fixture, command), source); await chmod(path.join(fixture, command), 0o755); }
  const calls = async () => (await readFile(path.join(fixture, "calls"), "utf8")).trim().split("\n").filter(Boolean).map(JSON.parse);
  const sends = async () => (await calls()).filter((c) => c.name === "paseo" && c.args.includes("send"));
  const line = (value) => appendFile(path.join(fixture, "lines"), `${JSON.stringify(value)}\n`);
  const feed = createInbox({ owner: hex(5), notify: createInboxPush({ home: fixture, delays: [1, 2] }) }); feeds.push(feed);
  // The stream starts with no app subscription. Status/activity alone never push.
  await line({ type: "status", status: "connected", message: "" });
  await until(() => feed.current().status === "live");
  assert.equal((await sends()).length, 0);
  await line({ ...item, unread: false });
  await until(() => feed.current().items.length === 1);
  assert.equal((await sends()).length, 0, "a read mention must stay silent");
  await line(item);
  await until(async () => (await sends()).length === 1);
  await line(item);
  await line({ ...item, latest_event_id: hex(6) });
  await until(async () => (await sends()).length === 2);
  const snapshots = []; const stop = feed.subscribe((snapshot) => snapshots.push(snapshot));
  assert.equal(snapshots.at(-1).items[0].latest_event_id, hex(6));
  await line(item); // stale same-second row can replay but must never push the old event twice.
  await delay(50);
  assert.equal((await sends()).length, 2);
  assert.equal((await calls()).filter((c) => c.name === "paseo" && c.args[0] === "import").length, 1);
  await writeFile(path.join(fixture, "fail-read"), "");
  await assert.rejects(feed.markRead(item.root_id), /Could not mark/);
  assert.equal(feed.current().items[0].unread, true);
  await rm(path.join(fixture, "fail-read"));
  assert.deepEqual(await feed.markRead(item.root_id), { ok: true });
  await line({ ...item, latest_event_id: hex(6), unread: false });
  await until(() => !feed.current().items[0].unread);
  stop();
  const actions = createInboxActions({ inbox: feed, home: fixture, paseoHome: fixture });
  const threads = createThreads({ owner: hex(5), home: fixture });
  const metadata = [];
  const paseo = { agents: {
    list: async () => ({ entries: [], pageInfo: {} }),
    ref: (id) => ({ setMetadata: async (value) => { metadata.push({ id, value }); } }),
  } };
  assert.deepEqual(await threads.open({ channel, root: item.root_id }, paseo), { agentId: threadAgentId, imported: true });
  // The inbox's Open thread records the session's thread, so its workspace board shows it.
  assert.deepEqual(metadata, [{ id: threadAgentId, value: {
    "buzz-channels.channel": channel, "buzz-channels.thread": `buzz://message?channel=${channel}&id=${item.root_id}`,
  } }]);
  await assert.rejects(threads.open({ channel, root: hex(99) }, paseo), /not a thread root/);
  threads.close();
  const importedThread = (await calls()).find((call) => call.name === "paseo" && call.args[0] === "import" && call.args.at(-1) === item.root_id);
  assert.deepEqual(importedThread.args, ["import", "--json", "--provider", "buzz-threads", "--cwd", path.join(fixture, "workspaces", "team"), "--", item.root_id]);
  await writeFile(path.join(fixture, "config.json"), JSON.stringify({ agents: { providers: { codex: { enabled: true } } } }));
  assert.deepEqual(await actions.assist({ channel, root: item.root_id }), { agentId });
  const assisted = (await calls()).find((call) => call.args.includes("run"));
  assert.equal(assisted.args[assisted.args.indexOf("--provider") + 1], "buzz-assistant");
  assert.ok(assisted.args.at(-1).includes(`buzz://message?channel=${channel}&id=${item.root_id}`));
  // Work-account-only launches also go through daemon admission.
  const account = `wa-${"a".repeat(26)}`;
  await writeFile(path.join(fixture, "config.json"), JSON.stringify({ agents: { providers: {
    codex: { enabled: false }, "wa-user": { enabled: true }, [`wa-${"b".repeat(26)}`]: { enabled: false }, [account]: { enabled: true },
  } } }));
  assert.deepEqual(await actions.assist({ channel, root: item.root_id }), { agentId });
  const accountRun = (await calls()).filter((call) => call.args.includes("run")).at(-1);
  assert.equal(accountRun.args[accountRun.args.indexOf("--provider") + 1], "buzz-assistant");
  const reset = "Personal Assistant quota exhausted. Earliest reset 2030-02-01T12:00:00.000Z";
  for (const stream of ["stdout", "stderr"]) {
    let message = reset;
    const denied = createInboxActions({ inbox: feed, home: fixture, paseoHome: fixture,
      exec: async () => ({ code: 1, [stream]: JSON.stringify({ error: "private prefix " + message + " private suffix" }) }) });
    const handoff = () => denied.assist({ channel, root: item.root_id });
    await assert.rejects(handoff(), { message: reset });
    for (message of [reset.replace("02-01", "02-31"), "other private error"]) {
      await assert.rejects(handoff(), { message: "Could not open the Paseo session; try again" });
    }
    await denied.close();
  }
  await writeFile(path.join(fixture, "config.json"), JSON.stringify({ agents: { providers: {
    [account]: { enabled: true, extends: "acp", command: ["buzz", "acp-bridge", "--agent", hex(1)] },
    worker: { enabled: true, label: "Personal Assistant" }, "buzz-threads": { enabled: true },
  } } }));
  await assert.rejects(actions.assist({ channel, root: item.root_id }), /No personal assistant provider/);
  await actions.close();
  for (const listed of (await calls()).filter((call) => call.name === "paseo" && call.args.includes("ls"))) {
    assert.equal(listed.args[listed.args.indexOf("--label") + 1], "buzz.inbox=1");
  }
  // Recreating the adapter finds the same native session through Paseo import.
  await createInboxPush({ home: fixture, delays: [] })({ ...item, latest_event_id: hex(7) });
  assert.equal(await readFile(path.join(fixture, "session"), "utf8"), agentId);
  await feed.close();
  // A native inbox notification uses the plugin category and opens the inbox on tap.
  await writeFile(path.join(fixture, "lines"), "");
  const nativeAttempts = [];
  const native = createInbox({
    owner: hex(5),
    delays: [1, 2],
    notifications: {
      async send(payload) {
        nativeAttempts.push(payload);
        return { status: nativeAttempts.length === 1 ? "rate_limited" : "deduplicated" };
      },
    },
  });
  feeds.push(native);
  const priorSends = (await sends()).length;
  await line({ type: "status", status: "connected", message: "" });
  await line(item);
  await until(async () => nativeAttempts.length === 2 || (await sends()).length !== priorSends);
  assert.equal((await sends()).length, priorSends, "native pushes must not start /sync turns");
  const notification = {
    title: "Buzz mention",
    body: item.preview,
    key: item.latest_event_id,
    open: { type: "screen", screenId: "inbox" }, data: { kind: "buzz-screen", screenId: "inbox" },
  };
  assert.deepEqual(nativeAttempts, [notification, notification]);
  await line(item);
  await delay(50);
  assert.equal(nativeAttempts.length, 2, "replay must not send a second notification");
  assert.equal(native.current().error, null);
  await native.close();
  // An unanswered native call must leave the queue and must not hold shutdown open.
  await writeFile(path.join(fixture, "lines"), "");
  const stalledKeys = [];
  let releaseNative;
  const pendingNative = new Promise((resolve) => { releaseNative = resolve; });
  const next = { ...item, root_id: hex(40), latest_event_id: hex(41) };
  const last = { ...item, root_id: hex(42), latest_event_id: hex(43) };
  const stalled = createInbox({
    owner: hex(5),
    nativeTimeoutMs: 500,
    delays: [1, 2],
    notifications: { async send({ key }) {
      stalledKeys.push(key);
      return key === next.latest_event_id ? { status: "sent" } : pendingNative;
    } },
  });
  feeds.push(stalled);
  try {
    await line({ type: "status", status: "connected", message: "" });
    await line(item);
    await until(() => stalled.current().error?.includes("could not be confirmed"));
    await line(next);
    await until(() => stalledKeys.includes(next.latest_event_id));
    await line(last);
    await until(() => stalledKeys.includes(last.latest_event_id));
    assert.deepEqual(stalledKeys, [item.latest_event_id, next.latest_event_id, last.latest_event_id]);
    const closed = await Promise.race([stalled.close().then(() => true), delay(150, false)]);
    assert.equal(closed, true, "shutdown must abort the wait for a pending native send");
  } finally {
    releaseNative({ status: "sent" });
  }
  // A superseded in-flight outcome leaves the failure budget and the next unread item alone.
  for (const [transition, outcome] of [
    ["read", "timeout"], ["replace", "timeout"], ["remove", "timeout"],
    ["read", "sent"], ["replace", "sent"],
  ]) {
    const stream = Object.assign(new EventEmitter(), { stdout: new PassThrough(), stderr: new PassThrough() });
    const emitRow = (row) => stream.stdout.write(JSON.stringify(row) + "\n");
    const attempted = [], errors = [];
    const active = { ...item, root_id: hex(62), latest_event_id: hex(62) };
    const unread = { ...item, root_id: transition === "replace" ? active.root_id : hex(63), latest_event_id: hex(63) };
    let finishActive, finishUnread;
    const inFlight = createInbox({
      owner: hex(5), nativeTimeoutMs: 200, delays: [], log: (error) => errors.push(error),
      spawnWatch: () => stream, exec: async () => ({ code: 0, stdout: "--watch read" }),
      notifications: { async send({ key }) {
        attempted.push(key);
        if (key === active.latest_event_id) return new Promise((resolve) => { finishActive = resolve; });
        if (key === unread.latest_event_id) return new Promise((resolve) => { finishUnread = resolve; });
        throw new Error("synthetic host failure");
      } },
    });
    try {
      await until(() => inFlight.current().supported === true);
      emitRow({ type: "status", status: "connected", message: "" });
      emitRow({ ...item, root_id: hex(60), latest_event_id: hex(60) });
      emitRow({ ...item, root_id: hex(61), latest_event_id: hex(61) });
      await until(() => errors.length === 2);
      emitRow(active);
      await until(() => finishActive !== undefined);
      if (transition === "read") {
        emitRow({ ...active, unread: false });
        if (outcome === "sent") emitRow(active);
      }
      if (transition === "remove") {
        emitRow({ type: "remove", channel, root_id: active.root_id });
        emitRow(active);
      }
      emitRow(unread);
      if (outcome === "sent") finishActive({ status: "sent" });
      await until(() => finishUnread !== undefined || errors.length > 2);
      assert.equal(errors.length, 2, `${transition}: stale completion must not consume the failure budget`);
      if (outcome === "timeout") {
        finishActive({ status: "sent" });
        await new Promise((resolve) => setImmediate(resolve));
      }
      assert.deepEqual(attempted, [60, 61, 62, 63].map(hex), `${transition}: the next unread mention must dispatch`);
      assert.match(inFlight.current().error, /failed after retries/, "only a current success clears the last failure");
      finishUnread({ status: "sent" });
      await until(() => inFlight.current().error === null);
    } finally {
      await inFlight.close();
      finishActive?.({ status: "sent" });
      finishUnread?.({ status: "sent" });
    }
  }
  // A full host delays unread mentions without consuming the delivery failure budget.
  const capWatch = Object.assign(new EventEmitter(), { stdout: new PassThrough(), stderr: new PassThrough() });
  const emitCapped = (row) => capWatch.stdout.write(JSON.stringify(row) + "\n");
  const cappedKeys = [], releaseSlots = [];
  const capItem = (id) => ({ ...item, root_id: hex(id), latest_event_id: hex(id) });
  const capped = createInbox({
    owner: hex(5), nativeTimeoutMs: 100, delays: [5, 10],
    spawnWatch: () => capWatch, exec: async () => ({ code: 0, stdout: "--watch read" }),
    notifications: { async send({ key }) {
      cappedKeys.push(key);
      if ([50, 51, 52].map(hex).includes(key)) await new Promise((resolve) => releaseSlots.push(resolve));
      return { status: "sent" };
    } },
  });
  try {
    await until(() => capped.current().supported === true);
    emitCapped({ type: "status", status: "connected", message: "" });
    for (const id of [50, 51, 52]) {
      emitCapped(capItem(id));
      await until(() => cappedKeys.includes(hex(id)));
      emitCapped({ ...capItem(id), unread: false });
    }
    for (const id of [55, 56, 57]) emitCapped(capItem(id));
    await delay(300);
    assert.equal(releaseSlots.length, 3);
    assert.deepEqual(cappedKeys, [50, 51, 52].map(hex));
    assert.equal(capped.current().error, null, "waiting for host capacity must not exhaust retries");

    emitCapped({ ...capItem(55), unread: false });
    emitCapped({ ...capItem(56), latest_event_id: hex(58) });
    releaseSlots[0]();
    await until(() => cappedKeys.includes(hex(57)));
    assert.deepEqual(cappedKeys, [50, 51, 52, 58, 57].map(hex), "a free slot must resume delivery of current unread mentions");
    assert.equal(capped.current().error, null);
  } finally {
    await capped.close();
    for (const release of releaseSlots) release();
  }
  // Saturation is not a delivery failure. Replay must not duplicate queued sends.
  await writeFile(path.join(fixture, "lines"), "");
  let free = 0, probes = 0, launches = 0, contention = channel;
  const records = path.join(fixture, "agents");
  await mkdir(records);
  await Promise.all(Array.from({ length: 10001 }, (_, i) =>
    writeFile(path.join(records, i + ".json"), JSON.stringify({ provider: "native" }))));
  const delivered = [];
  const fallback = createInboxPush({ admission: true, paseoHome: fixture, delays: [], exec: async (cmd, args) => {
    if (cmd === "buzz") {
      probes++;
      return { code: 0, stdout: JSON.stringify({ limit: MAX_BRIDGES, free, contention }) };
    }
    if (args.includes("ls")) return { code: 0, stdout: "[]" };
    if (args[0] === "import") {
      launches++;
      if (launches <= 3) {
        // A competing launch already exited by the time we recheck.
        contention = contention === channel ? agentId : channel;
        return { code: 1 };
      }
      return { code: 0, stdout: JSON.stringify({ agentId }) };
    }
    delivered.push(args.at(-1).split(": ").at(-1));
    return { code: 0 };
  } });
  const waiting = createInbox({ owner: hex(5), notify: fallback, delays: [], admissionRetryMs: 10 });
  feeds.push(waiting);
  await line({ type: "status", status: "connected", message: "" });
  const backlog = [71, 72, 73].map(n => ({ ...item, root_id: hex(n), latest_event_id: hex(n), preview: String(n) }));
  for (const row of backlog) await line(row);
  await until(() => probes >= 3 && waiting.current().items.length === 3);
  assert.equal(waiting.current().error, null);
  assert.equal(launches, 0);
  for (const row of backlog) await line(row);
  const beforeOverflow = probes;
  free = 1;
  await until(() => probes >= beforeOverflow + 4);
  assert.equal(waiting.current().error, null);
  assert.equal(launches, 0);
  free = 0;
  const beforeCleanup = probes;
  await until(() => probes > beforeCleanup);
  await rm(records, { recursive: true });
  free = 1;
  await until(() => delivered.length === 3);
  await waiting.close();
  assert.deepEqual(delivered, ["71", "72", "73"]);
  assert.equal(launches, 4);

  // A transient send retries the same event, but replay never starts a second notification.
  await writeFile(path.join(fixture, "lines"), "");
  let pushAttempts = 0, notifications = 0;
  const recovering = createInbox({ owner: hex(5), delays: [1, 2], notify: async () => {
    if (++pushAttempts === 1) throw new Error("transient send failure");
    notifications++;
  } }); feeds.push(recovering);
  await line({ type: "status", status: "connected", message: "" });
  await line(item);
  await until(() => notifications === 1);
  await line(item); await delay(50);
  assert.equal(pushAttempts, 2);
  assert.equal(notifications, 1);
  assert.equal(recovering.current().error, null);
  await recovering.close();
  await writeFile(path.join(fixture, "lines"), "");
  pushAttempts = 0;
  const brokenPush = createInbox({ owner: hex(5), delays: [1, 2], notify: async () => { pushAttempts++; throw new Error("fixture failure"); } });
  feeds.push(brokenPush);
  await line({ type: "status", status: "connected", message: "" });
  for (let n = 0; n < 3; n++) {
    await line({ ...item, latest_event_id: hex(8 + n) });
    await until(() => pushAttempts === (n + 1) * 3 && brokenPush.current().error?.includes(n === 2 ? "stopped" : "after retries"));
  }
  assert.equal(brokenPush.current().status, "live", "push failures must not disable the inbox stream");
  await line({ ...item, latest_event_id: hex(11) });
  await until(() => brokenPush.current().items[0].latest_event_id === hex(11));
  assert.equal(pushAttempts, 9, "three exhausted items stop further sends");
  assert.equal(brokenPush.current().items[0].unread, true);
  assert.deepEqual(await brokenPush.markRead(item.root_id), { ok: true });
  await brokenPush.close();
  // Seed rows are a silent baseline; only events after connected notify.
  await writeFile(path.join(fixture, "lines"), "");
  let livePushes = 0;
  const seeded = createInbox({ owner: hex(5), notify: async () => { livePushes++; } }); feeds.push(seeded);
  await line(item);
  await until(() => seeded.current().items.length === 1);
  await line({ type: "status", status: "connected", message: "" });
  await until(() => seeded.current().status === "live");
  assert.equal(livePushes, 0);
  await line(item); await delay(30);
  assert.equal(livePushes, 0);
  await line({ ...item, latest_event_id: hex(12) });
  await until(() => livePushes === 1);
  await seeded.close();
  // More than 10,000 notifications and a full thread queue never disable push.
  let virtualTime = item.latest_event_time * 1000, stressPushes = 0, hold;
  const watch = Object.assign(new EventEmitter(), { stdout: new PassThrough(), stderr: new PassThrough() });
  const stress = createInbox({ owner: hex(5), now: () => virtualTime, windowSecs: 10,
    spawnWatch: () => watch, exec: async () => ({ code: 0, stdout: "--watch read" }),
    notify: async () => { stressPushes++; if (hold) await hold; } }); feeds.push(stress);
  await until(() => stress.current().supported === true);
  const emit = (value) => watch.stdout.write(JSON.stringify(value) + "\n");
  emit({ type: "status", status: "connected", message: "" });
  for (let n = 0; n < 10_001; n++) {
    emit({ ...item, latest_event_id: hex(1000 + n) });
    await new Promise((resolve) => setImmediate(resolve));
  }
  assert.equal(stressPushes, 10_001);
  let release;
  hold = new Promise((resolve) => { release = resolve; });
  emit({ ...item, latest_event_id: hex(12000) });
  const priority = { ...item, root_id: hex(20000), latest_event_id: hex(20000), latest_event_time: item.latest_event_time - 1,
    owner_mention: { event_id: hex(20000), event_time: item.latest_event_time - 1, author: hex(3), preview: "Can you check?", unread: true } };
  emit(priority);
  for (let n = 1; n < 250; n++) emit({ ...item, root_id: hex(20000 + n), latest_event_id: hex(20000 + n) });
  assert.equal(stress.current().items.length, 100);
  assert.ok(stress.current().items.some((row) => row.root_id === priority.root_id));
  assert.equal(stress.current().error, null);
  hold = null; release();
  await until(() => stressPushes === 10_102);
  // Expired dedupe IDs are pruned; a fresh row with the ID is no longer suppressed.
  virtualTime += 11_000;
  emit({ type: "status", status: "connected", message: "" });
  emit({ ...item, latest_event_id: hex(1000), latest_event_time: virtualTime / 1000 });
  await until(() => stressPushes === 10_103);
  assert.equal(stress.current().error, null);
  await stress.close();
  // Superseded queued rows must not consume capacity after their deadline.
  await writeFile(path.join(fixture, "lines"), "");
  const base = Math.floor(Date.now() / 1000); let clock = base * 1000, failSend, releaseSend, pauseSend = true;
  const pushed = [];
  const queued = createInbox({ owner: hex(5), windowSecs: 10, now: () => clock,
    async notify(row) {
      pushed.push(row.latest_event_id);
      if (pauseSend) {
        pauseSend = false;
        await new Promise((resolve, reject) => { releaseSend = resolve; failSend = reject; });
      }
    },
  });
  feeds.push(queued);
  await line({ type: "status", status: "connected", message: "" });
  const running = { ...item, root_id: hex(20), latest_event_id: hex(20), latest_event_time: base + 3 };
  await line(running);
  await until(() => pushed.length === 1);
  await line({ ...item, root_id: hex(21), latest_event_id: hex(21), latest_event_time: base });
  await line({ ...item, root_id: hex(21), latest_event_id: hex(22), latest_event_time: base + 5 });
  await until(() => queued.current().items.some((row) => row.latest_event_id === hex(22)));
  const removed = { ...item, root_id: hex(24), latest_event_id: hex(24), latest_event_time: base + 5 };
  await line(removed);
  await until(() => queued.current().items.some((row) => row.root_id === removed.root_id));
  await line({ type: "remove", channel, root_id: removed.root_id });
  await until(() => !queued.current().items.some((row) => row.root_id === removed.root_id));
  const newer = { ...running, latest_event_id: hex(26), latest_event_time: base + 4 };
  await line(newer);
  await until(() => queued.current().items.some((row) => row.latest_event_id === newer.latest_event_id));
  await line({ type: "remove", channel, root_id: hex(20) });
  await until(() => !queued.current().items.some((row) => row.root_id === hex(20)));
  await line(running);
  clock = (base + 11) * 1000;
  await line({ ...item, root_id: hex(23), latest_event_id: hex(23), latest_event_time: base + 11 });
  await until(() => queued.current().items.some((row) => row.latest_event_id === hex(23)));
  assert.equal(queued.current().error, null);
  failSend(new Error("superseded send"));
  await until(() => pushed.length >= 3 && pushed.includes(hex(23)));
  assert.equal(pushed.length, 4, "a restored event must dispatch after its superseded send fails");
  assert.deepEqual(pushed, [hex(20), hex(22), hex(20), hex(23)], "the returned event is queued when received");
  await line(removed);
  await until(() => pushed.length === 5);
  assert.deepEqual(pushed, [hex(20), hex(22), hex(20), hex(23), hex(24)]);
  assert.equal(queued.current().error, null);

  // Scope can shrink to an older eligible mention, then grow to show this
  // event again. Removal allows the older upsert without resetting push dedupe.
  await line({ type: "remove", channel, root_id: hex(23) });
  await line({ ...item, root_id: hex(23), latest_event_id: hex(25), latest_event_time: base + 10, unread: false });
  await until(() => queued.current().items.some((row) => row.latest_event_id === hex(25)));
  await line({ ...item, root_id: hex(23), latest_event_id: hex(23), latest_event_time: base + 11 });
  await until(() => queued.current().items.some((row) => row.latest_event_id === hex(23)));
  assert.deepEqual(pushed, [hex(20), hex(22), hex(20), hex(23), hex(24)]);
  // A replay of an already-notified event supersedes a queued entry without marking the queued event sent.
  pauseSend = true;
  await line({ ...item, root_id: hex(27), latest_event_id: hex(27), latest_event_time: base + 11 });
  await until(() => pushed.includes(hex(27)));
  const unreadOlder = { ...item, root_id: hex(23), latest_event_id: hex(28), latest_event_time: base + 10 };
  try {
    await line({ type: "remove", channel, root_id: unreadOlder.root_id });
    await line(unreadOlder);
    await until(() => queued.current().items.some((row) => row.latest_event_id === unreadOlder.latest_event_id));
    await line({ ...unreadOlder, latest_event_id: hex(23), latest_event_time: base + 11 });
    await until(() => queued.current().items.some((row) => row.latest_event_id === hex(23) && row.unread));
  } finally {
    releaseSend();
  }
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(pushed, [20, 22, 20, 23, 24, 27].map(hex));
  await line({ type: "remove", channel, root_id: unreadOlder.root_id });
  await line(unreadOlder);
  await until(() => pushed.includes(hex(28)));
  assert.deepEqual(pushed, [20, 22, 20, 23, 24, 27, 28].map(hex));
  await queued.close();
  // Read requests share action slots, deduplicate a thread, and settle on shutdown.
  let readStarts = 0;
  const readActions = createInboxActions({ home: fixture, paseoHome: fixture,
    inbox: { current: () => ({ items: [item] }), markRead: () => { readStarts++; return new Promise(() => {}); } } });
  const pendingReads = [];
  for (let n = 0; n < 8; n++) pendingReads.push(readActions.read(hex(100 + n)));
  assert.equal(readActions.read(hex(100)), pendingReads[0]);
  assert.equal(readStarts, 8);
  assert.throws(() => readActions.read(hex(108)), /busy/);
  const settledReads = Promise.allSettled(pendingReads);
  await readActions.close();
  assert.ok((await settledReads).every((result) => result.status === "rejected"));
  assert.throws(() => readActions.read(hex(100)), /aborted/i);
  let commandReadStarts = 0;
  const readFeed = createInbox({ owner: hex(5), exec: async (_command, args, _timeout, signal) => {
    if (args.includes("--help")) return { code: 0, stdout: "--watch read" };
    commandReadStarts++;
    return new Promise((resolve) => signal.addEventListener("abort", () => resolve({ code: -1 }), { once: true }));
  } }); feeds.push(readFeed);
  await until(() => readFeed.current().supported === true);
  const marker = readFeed.markRead(item.root_id);
  assert.equal(marker, readFeed.markRead(item.root_id));
  const markerRejected = assert.rejects(marker, /Could not mark/);
  await readFeed.close(); await markerRejected;
  assert.equal(commandReadStarts, 1);
  await assert.rejects(readFeed.markRead(item.root_id), /closed/);
  // Rows expire without another relay event, and expired replay never pushes.
  await writeFile(path.join(fixture, "lines"), "");
  let expirationPushes = 0;
  // Keep the second fixed while the watcher reads the row. A real clock can
  // tick between writing it and receiving it, making the fresh event stale.
  const expirySecond = Math.floor(Date.now() / 1000);
  let expiryClock = (expirySecond + 1) * 1000 - 100;
  const expiring = createInbox({ owner: hex(5), windowSecs: 0, now: () => expiryClock,
    notify: async () => { expirationPushes++; } }); feeds.push(expiring);
  await line({ type: "status", status: "connected", message: "" });
  await line({ ...item, latest_event_time: expirySecond - 2 });
  await until(() => expiring.current().status === "live");
  assert.equal(expirationPushes, 0); assert.equal(expiring.current().items.length, 0);
  await line({ ...item, latest_event_id: hex(9), latest_event_time: expirySecond });
  await until(() => expirationPushes === 1);
  assert.equal(expiring.current().items.length, 1);
  expiryClock += 100;
  await until(() => expiring.current().items.length === 0);
  await expiring.close();
  // An older direct mention drops out on its own while the newer thread stays.
  await writeFile(path.join(fixture, "lines"), "");
  const currentSecond = Math.floor(Date.now() / 1000);
  let attentionClock = (currentSecond + 2) * 1000 - 200;
  const attention = createInbox({ owner: hex(5), windowSecs: 10, now: () => attentionClock, notify: async () => {} });
  feeds.push(attention);
  await line({ ...item, latest_event_time: currentSecond + 1,
    owner_mention: { event_id: hex(12), event_time: currentSecond - 9, author: hex(3), preview: "Can you check?", unread: true } });
  await until(() => attention.current().items[0]?.owner_mention?.unread === true);
  attentionClock += 200;
  await until(() => attention.current().items[0]?.owner_mention === undefined);
  assert.equal(attention.current().items.length, 1);
  await attention.close();
  // Old packaged CLIs preserve the activity surface instead of retrying a missing command.
  await writeFile(path.join(fixture, "unsupported"), "");
  const unsupported = createInbox({ owner: hex(5), spawnWatch: () => { throw new Error("must not launch"); } }); feeds.push(unsupported);
  await until(() => unsupported.current().supported === false);
  assert.match(unsupported.current().error, /unavailable/);
  await unsupported.close(); await rm(path.join(fixture, "unsupported"));
  await writeFile(path.join(fixture, "exit"), "");
  const before = (await calls()).filter((c) => c.name === "buzz" && c.args.includes("--watch")).length;
  const failing = createInbox({ owner: hex(5), delays: [5, 10], stableMs: 60_000 }); feeds.push(failing);
  await until(() => failing.current().error?.includes("stopped after repeated failures"));
  await delay(60);
  assert.equal((await calls()).filter((c) => c.name === "buzz" && c.args.includes("--watch")).length - before, 3);
  assert.equal(failing.current().status, "stale");
  await failing.close(); await rm(path.join(fixture, "exit"));
  await writeFile(path.join(fixture, "degraded"), "");
  const degradedBefore = (await calls()).filter((c) => c.name === "buzz" && c.args.includes("--watch")).length;
  const degradedFeed = createInbox({ owner: hex(5), delays: [1, 1], stableMs: 20 }); feeds.push(degradedFeed);
  const degradedStates = []; let lastDegradedId = null;
  degradedFeed.subscribe((snapshot) => {
    const row = snapshot.items.find((row) => row.root_id === item.root_id);
    if (row && row.latest_event_id !== lastDegradedId) { lastDegradedId = row.latest_event_id; degradedStates.push(snapshot.status); }
  });
  await until(() => degradedFeed.current().error?.includes("stopped after repeated failures"));
  assert.equal(degradedFeed.current().status, "stale");
  assert.ok(degradedStates.length >= 3 && degradedStates.every((status) => status === "stale"), "upserts cannot clear degraded status");
  assert.equal((await calls()).filter((c) => c.name === "buzz" && c.args.includes("--watch")).length - degradedBefore, 3,
    "degraded uptime longer than stableMs must not reset failure budget");
  console.log("test-inbox: ok");
} finally {
  await Promise.all(feeds.map((feed) => feed.close()));
  process.env.PATH = oldPath;
  if (oldFixture === undefined) delete process.env.INBOX_FIXTURE; else process.env.INBOX_FIXTURE = oldFixture;
  await rm(fixture, { recursive: true, force: true });
}
