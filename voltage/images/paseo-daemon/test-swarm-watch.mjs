import assert from "node:assert/strict";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";
import {
  createSwarmWatch,
  extractSwarmsFromTimeline,
  formatSwarmWakeup,
  parseState,
  RESEND_AFTER_SECS,
} from "./channels/server/swarm-watch.mjs";

const OWNER = "0".repeat(63) + "1";
const PARENT_ID = "11111111-1111-4111-8111-111111111111";
const SWARM_ID = "22222222-2222-4222-8222-222222222222";
const CHANNEL_ID = "33333333-3333-4333-8333-333333333333";

function swarmDetail(overrides = {}) {
  return {
    swarm_id: SWARM_ID,
    channel_id: CHANNEL_ID,
    parent_thread_root: "a".repeat(64),
    title: "Coordinate team work X",
    state: "active",
    cancel_requested: false,
    max_concurrency: 4,
    notify_mode: "all",
    created_at: 1000,
    updated_at: 1010,
    parent_summary_event_id: null,
    workers: [
      {
        roster_name: "bob-1",
        state: "running",
        thread_root: "b".repeat(64),
        link: `buzz://message?channel=${CHANNEL_ID}&id=${"b".repeat(64)}`,
        summary_excerpt: null,
        last_error_code: null,
      },
      {
        roster_name: "charlie-1",
        state: "running",
        thread_root: "c".repeat(64),
        link: `buzz://message?channel=${CHANNEL_ID}&id=${"c".repeat(64)}`,
        summary_excerpt: null,
        last_error_code: null,
      },
    ],
    ...overrides,
  };
}

test("extractSwarmsFromTimeline finds buzz_write swarm_create and swarm_add outputs", () => {
  const detail = swarmDetail();
  const items = [
    { type: "assistant_message", text: "starting swarm" },
    {
      type: "tool_call",
      name: "mcp__buzz__buzz_write",
      status: "completed",
      input: { operation: "message" },
      output: JSON.stringify(detail),
    },
    {
      type: "tool_call",
      name: "mcp__buzz__buzz_write",
      status: "completed",
      input: { operation: "swarm_create" },
      output: JSON.stringify({ ok: true, swarm: detail }),
    },
  ];
  const found = extractSwarmsFromTimeline(items);
  assert.equal(found.length, 1);
  assert.equal(found[0].swarmId, SWARM_ID);
  assert.equal(found[0].workerCount, 2);
});

test("formatSwarmWakeup renders completed and partial_failed summaries clearly", () => {
  const msg = formatSwarmWakeup(swarmDetail({
    state: "partial_failed",
    workers: [
      {
        roster_name: "bob-1",
        state: "completed",
        link: `buzz://message?channel=${CHANNEL_ID}&id=${"b".repeat(64)}`,
        summary_excerpt: "Implemented API handler",
      },
      {
        roster_name: "charlie-1",
        state: "failed",
        link: `buzz://message?channel=${CHANNEL_ID}&id=${"c".repeat(64)}`,
        last_error_code: "exit_137",
      },
    ],
  }));
  assert.match(msg, /\[Buzz swarm\] Coordinate team work X .* finished with failures \(2 workers\)/);
  assert.match(msg, /\[bob-1\] completed: Implemented API handler/);
  assert.match(msg, /\[charlie-1\] failed: error: exit_137/);
  assert.match(msg, /Action:/);
});

test("swarm watch wakes parent once on terminal fan-in and re-wakes on swarm_add expansion", async () => {
  const dir = await mkdtemp(path.join(tmpdir(), "swarm-watch-"));
  try {
    const stateFile = path.join(dir, "buzz-swarm-watch.json");
    const queueFile = path.join(dir, "buzz-swarm-watch-queue.jsonl");
    let nowMs = 1_700_000_000_000;
    let currentDetail = swarmDetail();
    const sent = [];
    const notifications = [];

    const exec = async (cmd, args) => {
      if (cmd === "buzz" && args.includes("status")) {
        return { code: 0, stdout: JSON.stringify({ ok: true, swarm: currentDetail }), stderr: "" };
      }
      throw new Error(`unexpected exec: ${cmd} ${args.join(" ")}`);
    };
    const cli = {
      async inspect(id) { return { id, status: "idle", archived: false, title: "PA" }; },
      async logs() { return []; },
      async sendParent(parent, text) { sent.push({ parent, text }); },
    };

    const watch = createSwarmWatch({
      owner: OWNER,
      stateFile,
      queueFile,
      exec,
      cli,
      notifications: { send: async (n) => notifications.push(n) },
      now: () => nowMs,
    });

    // Queue file written by tools.mjs when PA called swarm_create
    await writeFile(queueFile, `${JSON.stringify({
      swarm_id: SWARM_ID,
      parent: PARENT_ID,
      title: "Coordinate team work X",
      worker_count: 2,
      at: 1000,
    })}\n`);

    // Tick 1: still active -> no wakeup yet
    await watch.tick();
    assert.equal(sent.length, 0);

    // Workers complete -> Tick 2 wakes PA once
    currentDetail = swarmDetail({
      state: "completed",
      updated_at: 1050,
      parent_summary_event_id: "d".repeat(64),
      workers: [
        { roster_name: "bob-1", state: "completed", summary_excerpt: "Backend ready" },
        { roster_name: "charlie-1", state: "completed", summary_excerpt: "Tests green" },
      ],
    });
    await watch.tick();
    assert.equal(sent.length, 1);
    assert.equal(sent[0].parent, PARENT_ID);
    assert.match(sent[0].text, /\[Buzz swarm\] Coordinate team work X .* completed \(2 workers\)/);
    assert.match(sent[0].text, /Backend ready/);
    assert.equal(notifications.length, 1);

    // Tick 3: already notified -> no duplicate wakeup
    await watch.tick();
    assert.equal(sent.length, 1);

    // PA calls swarm_add with a 3rd worker -> reopens tracking!
    await writeFile(queueFile, `${JSON.stringify({
      swarm_id: SWARM_ID,
      parent: PARENT_ID,
      title: "Coordinate team work X",
      worker_count: 3,
      at: 1100,
    })}\n`);
    currentDetail = swarmDetail({
      state: "completed",
      updated_at: 1150,
      parent_summary_event_id: "e".repeat(64),
      workers: [
        { roster_name: "bob-1", state: "completed", summary_excerpt: "Backend ready" },
        { roster_name: "charlie-1", state: "completed", summary_excerpt: "Tests green" },
        { roster_name: "alice-2", state: "completed", summary_excerpt: "Docs polished" },
      ],
    });
    await watch.tick();
    assert.equal(sent.length, 2);
    assert.match(sent[1].text, /3 workers/);
    assert.match(sent[1].text, /Docs polished/);

    // State persisted cleanly
    const saved = parseState(await readFile(stateFile, "utf8"));
    assert.equal(saved.swarms[SWARM_ID].workerCount, 3);
    assert.ok(saved.swarms[SWARM_ID].lastNotifiedWave);

    await watch.close();
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("swarm watch retries transient send failures and drops archived parents", async () => {
  const dir = await mkdtemp(path.join(tmpdir(), "swarm-watch-retry-"));
  try {
    const stateFile = path.join(dir, "buzz-swarm-watch.json");
    const queueFile = path.join(dir, "buzz-swarm-watch-queue.jsonl");
    let nowMs = 1_700_000_000_000;
    let failSend = true;
    let archived = false;
    const sent = [];

    const watch = createSwarmWatch({
      owner: OWNER,
      stateFile,
      queueFile,
      exec: async () => ({
        code: 0,
        stdout: JSON.stringify(swarmDetail({ state: "partial_failed", updated_at: 1099 })),
        stderr: "",
      }),
      cli: {
        async inspect(id) { return { id, status: "idle", archived, title: "PA" }; },
        async logs() { return []; },
        async sendParent(parent, text) {
          if (failSend) throw new Error("daemon busy");
          sent.push({ parent, text });
        },
      },
      now: () => nowMs,
    });

    await watch.trackSwarm({ swarmId: SWARM_ID, parent: PARENT_ID, title: "Retry test", workerCount: 2 });
    await watch.tick();
    assert.equal(sent.length, 0);

    // Before backoff elapses, do not hammer sendParent
    nowMs += 30_000;
    await watch.tick();
    assert.equal(sent.length, 0);

    // After backoff elapses, send succeeds
    failSend = false;
    nowMs += RESEND_AFTER_SECS * 1000;
    await watch.tick();
    assert.equal(sent.length, 1);

    // Archiving parent removes its entries
    archived = true;
    await watch.forgetParent({ id: PARENT_ID });
    const saved = parseState(await readFile(stateFile, "utf8"));
    assert.deepEqual(saved.swarms, {});
    await watch.close();
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});
