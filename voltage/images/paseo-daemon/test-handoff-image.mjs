import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { pathToFileURL } from "node:url";
import { watchHandoff } from "/opt/paseo-buzz/channels/client/handoff-watch.mjs";
import { BLOCKER_KEY, PULLS_KEY, THREAD_KEY, summarizeHandoff } from "/opt/paseo-buzz/channels/shared/handoffs.mjs";

const require = createRequire("/usr/local/lib/node_modules/@getpaseo/server/package.json");
const { createPaseoClient } = await import(pathToFileURL(require.resolve("@getpaseo/client")));
const WebSocket = require("ws");
const parentId = process.argv[2];
const client = createPaseoClient({
  url: "ws://127.0.0.1:6767/ws",
  password: process.env.PASEO_PASSWORD,
  webSocketFactory: (url, options) => new WebSocket(url, options?.protocols, { headers: options?.headers }),
  reconnect: { enabled: false },
});
const until = async (what, read) => {
  const deadline = Date.now() + 10_000;
  for (;;) {
    const value = await read();
    if (value) return value;
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${what}`);
    await new Promise((resolve) => setTimeout(resolve, 200));
  }
};
const thread = `buzz://message?channel=12345678-1234-1234-1234-123456789abc&id=${"a".repeat(64)}`;
const pull = "https://github.com/example/project/pull/12";
await client.connect();
try {
  const child = await client.agents.create({
    config: { provider: "brokkr/buzz" },
    cwd: "/home/paseo/assistant",
    title: "Handoff contract",
    parent: parentId,
  });
  const parent = client.agents.ref(parentId);
  const cards = await until("the handoff card", async () => {
    const page = await parent.timeline.refetch({ direction: "tail", limit: 20 });
    assert.equal(page.error, null);
    const found = page.entries.map(({ item }) => item).filter((item) =>
      item.type === "plugin" && item.pluginId === "buzz-channels" && item.kind === "buzz-handoff");
    return found.length > 0 && found;
  });
  assert.equal(cards.length, 1);
  assert.deepEqual(cards[0].data, { childId: child.id, label: "Brokkr", title: "Handoff contract" });
  const childHandle = client.agents.ref(child.id);
  await childHandle.run("Check the link contract", { timeoutMs: 10_000 });
  const childPage = await childHandle.timeline.refetch({ direction: "tail", limit: 30 });
  assert.equal(childPage.error, null);
  assert.equal(childPage.agent.labels["paseo.parent-agent-id"], parentId);
  const summary = summarizeHandoff(childPage.agent, childPage.entries);
  assert.equal(summary.status, "Turn completed");
  assert.equal(summary.thread, thread);
  assert.deepEqual(summary.pulls, [pull]);
  console.log("PASS: the parent has a handoff card with the finished child and its links");

  // The daemon records the turn's links on the child after the turn ends.
  const recorded = await until("the recorded links", async () => {
    const metadata = (await childHandle.refresh())?.agent?.metadata;
    return metadata?.[THREAD_KEY] === thread && metadata?.[PULLS_KEY]?.length > 0 && metadata;
  });
  assert.deepEqual(recorded[PULLS_KEY], [pull]);
  // A long turn pushes every link out of the rows a card reads; a card that
  // mounts now still opens the thread and the reported pull request.
  await childHandle.run("Run a long turn", { timeoutMs: 20_000 });
  const tail = await childHandle.timeline.refetch({ direction: "tail", limit: 120 });
  assert.equal(tail.error, null);
  assert.ok(tail.hasOlder, "the long turn fills more than the card's window");
  assert.equal(tail.entries.some(({ item }) => item.type === "tool_call" && item.metadata?.title === "Buzz thread"), false);
  assert.equal(tail.entries.some(({ item }) => item.type === "assistant_message" && item.text?.includes(pull)), false);
  const states = [];
  const stop = watchHandoff(client, child.id, parentId, (state) => states.push(state), { delayMs: 10 });
  try {
    const shown = await until("the cold card", async () => states.at(-1)?.progress);
    assert.equal(shown.thread, thread);
    assert.deepEqual(shown.pulls, [pull]);
    assert.equal(states.at(-1).error, null);
  } finally {
    stop();
  }
  console.log("PASS: a card mounted after a long turn still links the Buzz thread and the reported pull request");

  // A session nobody delegated records its thread while its first turn still
  // runs, which places it on its workspace's board, and records the blocker
  // its turn reported once that turn ends.
  const solo = client.agents.ref((await client.agents.create({
    config: { provider: "brokkr/buzz" },
    cwd: "/home/paseo/assistant",
    title: "Workspace status contract",
  })).id);
  const holding = solo.run("Hold the turn", { timeoutMs: 20_000 });
  const early = await until("the first turn's link", async () => {
    const agent = (await solo.refresh())?.agent;
    return agent?.metadata?.[THREAD_KEY] === thread && agent;
  });
  assert.equal(early.status, "running", "the link is recorded before the first turn ends");
  await holding;
  await solo.run("Report a blocker", { timeoutMs: 10_000 });
  const blocker = await until("the recorded blocker", async () => (await solo.refresh())?.agent?.metadata?.[BLOCKER_KEY]);
  assert.equal(blocker, "Blocked: fixture credentials expired");
  console.log("PASS: an undelegated session records its thread during its first turn and its reported blocker after it");
} finally {
  await client.close();
}
