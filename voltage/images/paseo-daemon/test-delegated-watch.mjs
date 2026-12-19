// Delegated watch: a worker's question, lost contact or confirmed end reaches
// the assistant that delegated it, once, and stays visible until resolved.
import assert from "node:assert/strict";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import {
  CONFIRM_SECS, ESCALATE_SECS, MAX_ATTEMPTS, QUIET_SECS, RESEND_AFTER_SECS, SKEW_SECS, VANISH_SECS,
  asksQuestion, createDelegatedWatch, managerNotice, marker, openQuestion, parseState, paseoCli,
} from "./channels/server/delegated-watch.mjs";
import { createThreads } from "./channels/server/threads.mjs";
import { THREAD_KEY, WAITING_KEY, summarizeHandoff } from "./channels/shared/handoffs.mjs";

const OWNER = "0".repeat(63) + "1";
const AGENT = "a".repeat(64);
const OTHER_AGENT = "b".repeat(64);
const TEAMMATE = "c".repeat(64);
const CHANNEL = "12345678-1234-1234-1234-123456789abc";
const ROOT = "d".repeat(64);
const THREAD = `buzz://message?channel=${CHANNEL}&id=${ROOT}`;
const PARENT = "11111111-1111-4111-8111-111111111111";
const CHILD = "22222222-2222-4222-8222-222222222222";
const T0 = 1_800_000_000;

let serial = 0;
const id = () => (++serial).toString(16).padStart(64, "e");
const post = (pubkey, at, content, extra = []) => ({
  id: id(), pubkey, kind: 9, created_at: at, content,
  tags: [["h", CHANNEL], ["e", ROOT, "", "reply"], ...extra],
});
/** A Sandbox manager notice: signed with the agent key, replying to the prompt it answers. */
const notice = (at, content, prompt) => ({ ...post(AGENT, at, content), tags: [["h", CHANNEL], ["e", ROOT, "", "root"], ["e", prompt.id, "", "reply"]] });
const ENDED = "This thread's agent session ended. My owner, or a gateway they delegated, can restore its last checkpoint by mentioning me here; otherwise mention me in a new thread.";
const GATEWAY = "f".repeat(64);
const progress = (pubkey, at, state, content) => post(pubkey, at, content, [["buzz-progress", "1", state, ""], ["auth", OWNER, "", ""]]);
const linkItem = (prompt) => ({ type: "tool_call", callId: prompt ? `buzz-thread:${ROOT}:${prompt}` : `buzz-thread:${ROOT}`,
  name: "other", status: "completed", metadata: { kind: "other", title: "Buzz thread" }, detail: { type: "unknown", input: null, output: { url: THREAD } } });
/** What `buzz agents turn` returns for a transcript: times in seconds relative to the clock. */
const transcriptOf = (started, ended, stopReason = "end_turn") => ({ status: "completed",
  turn: { started_at: new Date(started * 1000).toISOString(), ended_at: new Date(ended * 1000).toISOString(), stop_reason: stopReason } });
const userMessage = (text) => ({ type: "user_message", text });
const assistant = (text) => ({ type: "assistant_message", text });
/** Paseo's notifyOnFinish callback about `child` in the parent's timeline, quoting the turn's last message. */
/** Timeline items of the `start` turn (`T0` to `T0 + 10`): inside it, and just after its end. */
const inTurn = (item) => ({ ...item, at: (T0 + 5) * 1000 });
const afterTurn = (item) => ({ ...item, at: (T0 + 10) * 1000 + 100 });
const finished = (text, child = CHILD, title = "Fix flaky test") => ({ type: "tool_call", callId: `paseo-agent-message:${child}`, name: "agent_finished",
  status: "completed", error: null,
  detail: { type: "plain_text", label: title, text: `Agent ${child} (${title}) finished.\n\n<agent-response>\n${text}\n</agent-response>`, icon: "bot" } });

// --- The rules ---------------------------------------------------------------

assert.ok(asksQuestion("Pushed the branch.\nShould I also update the docs?"));
assert.ok(asksQuestion("**Should I keep the old flag?**"));
assert.ok(asksQuestion("Blocked: the staging token is missing."));
assert.ok(!asksQuestion("Pushed the branch; tests pass."), "routine progress is not a question");
assert.ok(!asksQuestion("See https://example.com/search?"), "a URL is not a question");
assert.ok(!asksQuestion("```\nwhat?\n```\nDone."), "code is not a question");
assert.ok(!asksQuestion("> Can you check this?\nChecked, it passes."), "a quoted question is not the worker's");
{
  const rule = { agent: AGENT, owner: OWNER, after: T0 };
  const question = post(AGENT, T0 + 30, "Which base branch should the fix target?");
  assert.equal(openQuestion([post(OWNER, T0 - 100, "brief"), question], rule).id, question.id, "a plain reply with no mention");
  assert.equal(openQuestion([question], { ...rule, shown: (text) => text.startsWith("Which base") }), null,
    "a post the turn's timeline showed reached the callback");
  assert.equal(openQuestion([post(AGENT, T0 + 30, "Opened the PR, CI is running.")], rule), null, "chatter is not a wait");
  assert.equal(openQuestion([question, post(AGENT, T0 + 40, "Never mind, using main.")], rule), null);
  assert.equal(openQuestion([post(OTHER_AGENT, T0 + 10, "Which base?")], rule), null, "only the delegated worker counts");
  assert.equal(openQuestion([question, post(TEAMMATE, T0 + 40, "main")], rule).answered, true);
  const needs = progress(AGENT, T0 + 40, "needs-you", "needs a decision on the base");
  assert.equal(openQuestion([question, needs], rule).needsYou, true);
  assert.equal(openQuestion([question, needs], rule).id, question.id, "a waiting summary points at the question before it");
  const control = post(AGENT, T0 + 50, "stop", [["buzz-thread-control", "1", "stop"]]);
  assert.equal(openQuestion([question, control], rule)?.id, question.id, "a control event is not something the worker said");
  const prompt = post(GATEWAY, T0 + 5, "@Brokkr continue");
  const ended = notice(T0 + 60, ENDED, prompt);
  assert.equal(managerNotice([prompt, ended], { agent: AGENT }), null, "without a signed prompt there is no match");
  assert.equal(managerNotice([prompt, question, ended], { agent: AGENT, promptId: prompt.id }).id, ended.id);
  assert.equal(managerNotice([prompt, question, ended], { agent: AGENT, promptId: prompt.id }).confirmed, true);
  const older = post(GATEWAY, T0 - 50, "@Brokkr earlier task");
  assert.equal(managerNotice([older, prompt, notice(T0 + 60, ENDED, older)], { agent: AGENT, promptId: prompt.id }), null,
    "a delayed refusal of an earlier prompt does not end the current one");
  assert.equal(managerNotice([prompt, { ...ended, pubkey: TEAMMATE }], { agent: AGENT, promptId: prompt.id }), null, "only the worker's key counts");
  assert.equal(managerNotice([prompt, notice(T0 + 60, "Agent startup could not be confirmed. Mention me again to retry.", prompt)],
    { agent: AGENT, promptId: prompt.id }).confirmed, false, "an unconfirmed launch is not a confirmed end");
  assert.equal(openQuestion([ended], rule), null, "a manager notice is not a question");
  const shownQuestion = post(AGENT, T0 + 30, "Should the limit be 3 or 5?");
  assert.equal(openQuestion([shownQuestion, progress(AGENT, T0 + 40, "waiting", "waiting on the limit")],
    { ...rule, shown: (text) => text.startsWith("Should the limit") }), null,
    "a question the timeline showed is not sent again because a waiting summary followed it");
}

// --- The watcher against scripted Paseo, relay and notifications -------------

const providers = async () => ({
  brokkr: { extends: "acp", label: "Brokkr", command: ["buzz", "acp-bridge", "--agent", AGENT, "--owner", OWNER] },
  threads: { extends: "acp", label: "Buzz threads", command: ["buzz", "acp-bridge", "--threads", "--owner", OWNER] },
  foreign: { extends: "acp", label: "Other", command: ["buzz", "acp-bridge", "--agent", OTHER_AGENT, "--owner", TEAMMATE] },
  claude: { label: "Claude" },
});

function fakeWorld() {
  const world = {
    clock: T0 * 1000, thread: [], reads: 0, readFails: false, readGate: null, turnResult: { status: "pending" },
    pushes: [], pushResults: [], sends: [], sendFails: 0, metadataFails: 0, metadata: {}, agents: new Map(), logReads: [],
    threadFails: 0,
  };
  world.agents.set(PARENT, { status: "idle", archived: false, logs: [] });
  world.agents.set(CHILD, { status: "idle", archived: false, logs: [userMessage("Fix the flaky test"), linkItem()] });
  world.parent = world.agents.get(PARENT);
  world.child = world.agents.get(CHILD);
  world.cli = {
    async inspect(agentId) {
      if (agentId === PARENT) await world.onParentInspect?.();
      const agent = world.agents.get(agentId);
      return agent ? { id: agentId, status: agent.status, archived: agent.archived, title: null } : null;
    },
    async logs(agentId, _signal, since) {
      world.logReads.push({ agentId, since });
      if (agentId === PARENT) await world.onParentLogs?.({ since });
      // As Paseo: `since` (ms) keeps the items timestamped at or after it. `at` stands in for
      // an item's timestamp; an item without one is older than any turn here.
      return structuredClone((world.agents.get(agentId)?.logs ?? []).filter((item) => since === undefined || (item.at ?? 0) >= since));
    },
    async send(parent, child, text) {
      if (world.sendFails > 0) { world.sendFails -= 1; throw new Error("daemon unavailable"); }
      world.sends.push({ parent, child, text });
      const agent = world.agents.get(parent);
      // A queued message reaches the timeline when the parent's turn ends.
      (agent.status === "running" ? (agent.queued ??= []) : agent.logs).push({ type: "tool_call", name: "agent_message",
        agentMessage: { event: "message", sender: { id: child }, text }, at: world.clock });
    },
  };
  world.exec = async (command, args) => {
    assert.equal(command, "buzz");
    if (args[2] === "messages") {
      assert.deepEqual(args.slice(3, 8), ["thread", "--channel", CHANNEL, "--event", world.root ?? ROOT]);
      world.reads += 1;
      if (world.readGate) await world.readGate;
      if (world.threadFails > 0) { world.threadFails -= 1; return { code: 2, stdout: "", stderr: "" }; }
      if (world.readFails) return { code: 2, stdout: "", stderr: "" };
      return { code: 0, stdout: JSON.stringify(world.thread), stderr: "" };
    }
    assert.deepEqual(args.slice(2, 4), ["agents", "turn"]);
    world.turnArgs = args;
    if (world.turnFails > 0) { world.turnFails -= 1; return { code: 2, stdout: "", stderr: "" }; }
    if (world.turnReadFails) return { code: 2, stdout: "", stderr: "" };
    return { code: 0, stdout: JSON.stringify(world.turnResult), stderr: "" };
  };
  world.notifications = { send: async (input) => {
    world.pushes.push(input);
    const next = world.pushResults.shift() ?? { status: "sent", notificationId: "n" };
    if (next instanceof Error) throw next;
    return next;
  } };
  world.api = { agents: { ref: (agentId) => ({ async setMetadata(patch) {
    if (world.metadataFails > 0) { world.metadataFails -= 1; throw new Error("no metadata"); }
    world.metadata[agentId] = { ...world.metadata[agentId], ...patch };
  } }) } };
  world.now = () => world.clock;
  world.at = (secs) => { world.clock = secs * 1000; };
  return world;
}

const dir = await mkdtemp(path.join(tmpdir(), "delegated-watch-"));
let files = 0;
const fresh = () => path.join(dir, `state-${++files}.json`);
const watcher = (world, stateFile, extra = {}) => createDelegatedWatch({
  owner: OWNER, stateFile, notifications: world.notifications, exec: world.exec, cli: world.cli, providers,
  now: world.now, intervalMs: 3_600_000, ...extra,
});
const hookAgent = { id: CHILD, parentAgentId: PARENT, provider: "brokkr", title: "Fix flaky test", metadata: { [THREAD_KEY]: THREAD } };
/** A watcher whose child had one turn: started at `T0`, ended at `T0 + 10` with `outcome`. */
const start = async (world, { stateFile = fresh(), outcome = { kind: "completed" }, api = true } = {}) => {
  const watch = watcher(world, stateFile);
  if (api) watch.attach(world.api);
  world.at(T0);
  await watch.turnStarted(hookAgent);
  if (outcome) { world.at(T0 + 10); await watch.turnEnded(hookAgent, outcome); }
  return { watch, stateFile };
};
const tickAt = async (watch, world, secs) => { world.at(secs); await watch.tick(); };
const lastSend = (world) => world.sends.at(-1)?.text ?? "";

try {
  // The reported case: a plain thread reply after the worker's turn ended.
  {
    const world = fakeWorld();
    const { watch, stateFile } = await start(world);
    const question = post(AGENT, T0 + 120, "Which base branch should the fix target?");
    world.thread = [post(OWNER, T0 - 600, "brief"), question];
    await tickAt(watch, world, T0 + 120 + QUIET_SECS - 1);
    assert.equal(world.sends.length, 0, "a worker that may still be typing is not reported");
    await tickAt(watch, world, T0 + 120 + QUIET_SECS);
    assert.equal(world.sends.length, 1);
    const [{ parent, child, text }] = world.sends;
    assert.equal(parent, PARENT);
    assert.equal(child, CHILD, "the notice is a message from the worker's session");
    assert.match(text, /^\[Buzz worker\] Brokkr: Waiting on an answer$/m);
    assert.match(text, /^Task: Fix flaky test$/m);
    assert.match(text, /Which base branch should the fix target\?/);
    assert.match(text, /Open worker chat/);
    assert.doesNotMatch(text, /buzz:\/\//);
    assert.match(text, /^Action: Answer the worker/m);
    assert.ok(text.includes(marker(`question:${question.id}`)));
    assert.equal(world.metadata[CHILD][WAITING_KEY].kind, "question");
    const card = summarizeHandoff({ id: CHILD, status: "idle", metadata: world.metadata[CHILD], lastUserMessageAt: "x" }, []);
    assert.equal(card.status, "Waiting on an answer");
    assert.equal(card.detail, "Asks: Which base branch should the fix target?");
    assert.equal(world.pushes.length, 0, "the assistant can answer; the owner is not paged yet");

    // No duplicate on later ticks, nor after a restart that replays the thread.
    await tickAt(watch, world, T0 + 300);
    await watch.close();
    const again = watcher(world, stateFile);
    again.attach(world.api);
    await again.tick();
    assert.equal(world.sends.length, 1, "a restart does not deliver the question again");

    // Still unanswered after the window: the owner is told once, with the link.
    await tickAt(again, world, T0 + 300 + ESCALATE_SECS);
    await tickAt(again, world, T0 + 360 + ESCALATE_SECS);
    assert.equal(world.pushes.length, 1);
    assert.equal(world.pushes[0].open.agentId, PARENT);
    assert.doesNotMatch(world.pushes[0].body, /buzz:\/\/|[0-9a-f]{64}/);

    // A reply resolves it; a deleted reply does not reopen a handled question.
    world.thread.push(post(OWNER, T0 + 2000, "Target main."));
    await tickAt(again, world, T0 + 2100);
    assert.equal(world.metadata[CHILD][WAITING_KEY], null, "the card stops waiting once answered");
    world.thread.pop();
    await tickAt(again, world, T0 + 2200);
    assert.equal(world.metadata[CHILD][WAITING_KEY], null);
    assert.equal(world.sends.length, 1);
    await again.close();
    assert.equal(parseState(await readFile(stateFile, "utf8")).children[CHILD].alert, null);
  }

  // A linked OrderUp decision already pushed for this child. No signal ties a thread question
  // to it, so the question's owner push is held, not dropped: still open after the decision
  // resolves, it pushes once, across a restart; answered meanwhile, it never pushes.
  for (const answered of [false, true]) {
    const world = fakeWorld();
    const stateFile = fresh();
    let covered = true;
    const coveredBy = (childId) => covered && childId === CHILD;
    let watch = watcher(world, stateFile, { coveredBy });
    watch.attach(world.api);
    world.at(T0);
    await watch.turnStarted(hookAgent);
    world.at(T0 + 10);
    await watch.turnEnded(hookAgent, { kind: "completed" });
    world.thread = [post(OWNER, T0 - 600, "brief"), post(AGENT, T0 + 120, "Which base branch should the fix target?")];
    await tickAt(watch, world, T0 + 120 + QUIET_SECS);
    assert.equal(world.sends.length, 1, "the parent still hears the question");
    // Held for more passes than MAX_ATTEMPTS, and through a restart, without using up attempts.
    for (let i = 0; i <= MAX_ATTEMPTS; i++) await tickAt(watch, world, T0 + 300 + ESCALATE_SECS + i * 60);
    await watch.close();
    watch = watcher(world, stateFile, { coveredBy });
    watch.attach(world.api);
    await tickAt(watch, world, T0 + 900 + ESCALATE_SECS);
    assert.equal(world.pushes.length, 0, "no owner push beside the open decision notice");
    if (answered) {
      world.thread.push(post(OWNER, T0 + 1000 + ESCALATE_SECS, "Target main."));
      await tickAt(watch, world, T0 + 1060 + ESCALATE_SECS);
    }
    covered = false; // The decision resolved.
    await tickAt(watch, world, T0 + 1120 + ESCALATE_SECS);
    await tickAt(watch, world, T0 + 1180 + ESCALATE_SECS);
    assert.equal(world.pushes.length, answered ? 0 : 1, answered ? "an answered question never pushes" : "a still-open question pushes once");
    if (!answered) assert.match(world.pushes[0].title, /Waiting on an answer/);
    await watch.close();
  }

  // A question the turn's timeline carried reached the callback; a new prompt answers an open one.
  {
    const world = fakeWorld();
    const { watch } = await start(world);
    world.child.logs.push(inTurn(assistant("Which region should I deploy to?")));
    world.parent.logs.push(afterTurn(finished("Which region should I deploy to?")));
    world.thread = [post(AGENT, T0 + 5, "Which region should I deploy to?")];
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.sends.length, 0, "the completion callback already carried this question");
    world.thread.push(post(AGENT, T0 + 400, "CI found a second failure. Fix it here or open an issue?"));
    await tickAt(watch, world, T0 + 500);
    assert.equal(world.sends.length, 1);
    world.at(T0 + 520);
    await watch.turnStarted(hookAgent);
    assert.equal(world.metadata[CHILD][WAITING_KEY], null, "a new prompt clears the card at once");
    await watch.close();
  }

  // The bridge forwards a reply posted after the turn ended into the child's timeline,
  // outside any turn: no completion callback carried it, so the parent is still told.
  // Timestamps do not decide: the post is dated inside the turn here. A callback about
  // another child, or the parent's own prompt quoting the text, is no evidence either.
  {
    const world = fakeWorld();
    const { watch } = await start(world);
    const text = "Which colour should the test card use?";
    world.child.logs.push(inTurn(assistant("Armed")), { ...assistant(text), at: (T0 + 12) * 1000 });
    world.parent.logs.push(assistant(`Delegating: post exactly '${text}'`), afterTurn(finished("Armed", CHILD, `Ask '${text}'`)),
      afterTurn(finished(text, "99999999-9999-4999-8999-999999999999")));
    world.thread = [post(AGENT, T0 + 5, text)];
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.sends.length, 1, "only the response of the parent's callback about this child counts as carried");
    assert.match(world.sends[0].text, /: Waiting on an answer\n/);
    assert.ok(world.logReads.some(({ agentId, since }) => agentId === PARENT && since === T0 * 1000),
      "the callbacks are read from the parent's timeline since the prompt");
    await watch.close();
  }

  // A callback names no turn. It proves the parent was told only when this turn's own output
  // (between its start and end) shows the question, no earlier output does, and a callback
  // since the turn's start quotes it. Otherwise the notice is sent, at worst twice.
  const turnAt = (startMs, endMs) => async (watch, world) => {
    world.clock = startMs;
    await watch.turnStarted(hookAgent);
    world.clock = endMs;
    await watch.turnEnded(hookAgent, { kind: "completed" });
  };
  const REGION = "Which region should I deploy to?";
  // Normal dedup, across a restart: the first turn's own callback carried its question, even
  // when turn, output and callback all fall in one second.
  {
    const world = fakeWorld();
    const stateFile = fresh();
    const watch = watcher(world, stateFile);
    watch.attach(world.api);
    await turnAt(T0 * 1000 + 100, T0 * 1000 + 400)(watch, world);
    world.child.logs.push({ ...assistant(REGION), at: T0 * 1000 + 300 });
    world.parent.logs.push({ ...finished(REGION), at: T0 * 1000 + 500 });
    world.thread = [post(AGENT, T0, REGION)];
    await watch.close();
    const again = watcher(world, stateFile);
    again.attach(world.api);
    await tickAt(again, world, T0 + 300);
    assert.equal(world.sends.length, 0, "this turn's own callback carried it");
    await again.close();
  }
  // The queued repeat: the previous turn asked the same, its callback was queued behind a busy
  // parent and lands after the next prompt, in the same second; the new turn has no callback.
  for (const lateMs of [50, 2000]) {
    const world = fakeWorld();
    const { watch } = await start(world);
    world.child.logs.push(inTurn(assistant(REGION)));
    await turnAt((T0 + 20) * 1000 + 100, (T0 + 20) * 1000 + 600)(watch, world);
    world.child.logs.push({ ...assistant(REGION), at: (T0 + 20) * 1000 + 300 });
    world.parent.logs.push({ ...finished(REGION), at: (T0 + 20) * 1000 + 100 + lateMs });
    world.thread = [post(AGENT, T0 + 5, REGION), post(AGENT, T0 + 20, REGION)];
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.sends.length, 1, "an earlier turn's late callback is no proof for the repeat");
    await watch.close();
  }
  // Forseti's reproduction on #440: turn N's callback carrying Q lands during turn N+1 (T0+25)
  // or after it ended (T0+45); N+1's own callback says something else; Q is asked again later.
  for (const lateAt of [T0 + 25, T0 + 45]) {
    const world = fakeWorld();
    const { watch } = await start(world);
    world.child.logs.push(inTurn(assistant(REGION)));
    await turnAt((T0 + 20) * 1000, (T0 + 40) * 1000)(watch, world);
    world.child.logs.push({ ...assistant("Pushed the branch."), at: (T0 + 30) * 1000 });
    world.parent.logs.push({ ...finished(REGION), at: lateAt * 1000 }, { ...finished("Pushed the branch."), at: (T0 + 40) * 1000 + 100 });
    world.child.logs.push({ ...assistant(REGION), at: (T0 + 60) * 1000 });
    world.thread = [post(AGENT, T0 + 5, REGION), post(AGENT, T0 + 60, REGION)];
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.sends.length, 1, `turn N's callback at +${lateAt - T0}s is no proof for N+1`);
    await watch.close();
  }
  // Ambiguous history: output from before the watch (or several queued turns back) shows the
  // question, so even a callback after this turn's end may be an earlier turn's.
  {
    const world = fakeWorld();
    world.child.logs.push({ ...assistant(`Earlier: ${REGION}`), at: (T0 - 3600) * 1000 });
    const { watch } = await start(world);
    world.child.logs.push(inTurn(assistant(REGION)));
    world.parent.logs.push(afterTurn(finished(REGION)));
    world.thread = [post(AGENT, T0 + 5, REGION)];
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.sends.length, 1, "unwatched earlier output leaves the callback unattributed");
    await watch.close();
  }
  // No output in the turn itself (the question was only forwarded after it): a callback quoting
  // the text is an earlier turn's, not proof.
  {
    const world = fakeWorld();
    const { watch } = await start(world);
    world.child.logs.push({ ...assistant(REGION), at: (T0 + 30) * 1000 });
    world.parent.logs.push(afterTurn(finished(REGION)));
    world.thread = [post(AGENT, T0 + 30, REGION)];
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.sends.length, 1);
    await watch.close();
  }

  // A turn saved without its millisecond times (before they were kept, or a vanished one) proves nothing.
  {
    const world = fakeWorld();
    const stateFile = fresh();
    await writeFile(stateFile, JSON.stringify({ version: 2, children: { [CHILD]: {
      parent: PARENT, agent: AGENT, label: "Brokkr", link: THREAD, trackedAt: T0, turn: { startedAt: T0, endedAt: T0 + 10, outcome: "completed" },
      outbox: [], handled: [],
    } } }));
    world.child.logs.push(inTurn(assistant(REGION)));
    world.parent.logs.push(afterTurn(finished(REGION)));
    const watch = watcher(world, stateFile);
    world.thread = [post(AGENT, T0 + 5, REGION)];
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.sends.length, 1);
    assert.ok(!world.logReads.some(({ since }) => since === 0), "an untimed turn reads no history");
    await watch.close();
  }

  // A failed read of the parent's callbacks is no evidence the parent was told: the
  // question is raised, and a session-ended notice still replaces it and is sent.
  {
    const world = fakeWorld();
    const { watch } = await start(world);
    world.parent.logs.push(finished("Which base branch should the fix target?"));
    const logs = world.cli.logs;
    world.cli.logs = async (agentId, signal, since) => {
      if (agentId === PARENT && since !== undefined) throw new Error("paseo agent logs failed");
      return logs(agentId, signal, since);
    };
    const prompt = post(GATEWAY, T0 + 1, "@Brokkr current task");
    world.child.logs.push(inTurn(linkItem(prompt.id)));
    world.thread = [prompt, post(AGENT, T0 + 30, "Which base branch should the fix target?")];
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.metadata[CHILD][WAITING_KEY].kind, "question", "an unreadable parent timeline does not hide the question");
    world.thread.push(notice(T0 + 400, ENDED, prompt));
    await tickAt(watch, world, T0 + 500);
    assert.equal(world.metadata[CHILD][WAITING_KEY].kind, "ended");
    assert.deepEqual(world.sends.map(({ text }) => text.split("\n")[0].split(": ").at(-1)), ["Waiting on an answer", "Ended (confirmed)"]);
    await watch.close();
  }

  // A parent that is gone was told nothing: the question is raised and the owner is told it could not be delivered.
  {
    const world = fakeWorld();
    const { watch } = await start(world);
    world.agents.delete(PARENT);
    world.cli.logs = async () => { const error = new Error("paseo agent logs failed"); error.missing = true; throw error; };
    world.thread = [post(AGENT, T0 + 30, "Which base branch should the fix target?")];
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.metadata[CHILD][WAITING_KEY].kind, "question");
    assert.equal(world.pushes.length, 1, "the owner hears of a question no parent can take");
    await watch.close();
  }

  // Routine chatter, a completed turn and a canceled turn raise nothing.
  for (const outcome of [{ kind: "completed" }, { kind: "canceled", reason: "stopped" }]) {
    const world = fakeWorld();
    const { watch } = await start(world, { outcome });
    world.thread = [post(AGENT, T0 + 60, "Pushed the branch."), post(AGENT, T0 + 90, "CI is green.")];
    await tickAt(watch, world, T0 + 600);
    await tickAt(watch, world, T0 + 600 + CONFIRM_SECS);
    assert.equal(world.sends.length, 0, `${outcome.kind}: nothing to report`);
    assert.equal(world.pushes.length, 0);
    await watch.close();
  }

  // A teammate's exhaustion cannot fail a completed turn, even without a link.
  for (const linked of [true, false]) {
    const world = fakeWorld();
    const prompt = post(GATEWAY, T0 + 1, "Original request");
    const other = post(TEAMMATE, T0 + 15, "Unrelated");
    if (linked) world.child.logs.push(inTurn(linkItem(prompt.id)));
    world.thread = [prompt, other, notice(T0 + 30, "⚠️ I couldn't process the last request after multiple retries.", other)];
    const { watch } = await start(world);
    await tickAt(watch, world, T0 + 60);
    assert.equal(world.sends.length, 0);
    await watch.close();
  }

  // A retry merged with another prompt has one exhaustion reply per trigger.
  // A later startup notice for the other prompt must not override our result.
  {
    const world = fakeWorld();
    const prompt = post(GATEWAY, T0 + 1, "Original request");
    const other = post(TEAMMATE, T0 + 15, "Separate request");
    world.child.logs.push(inTurn(linkItem(prompt.id)));
    const { watch, stateFile } = await start(world, { outcome: { kind: "failed", error: { message: "Retry queued" } } });
    world.thread = [prompt, other, notice(T0 + 25, "I did not start: refused", other)];
    await tickAt(watch, world, T0 + 60);
    assert.match(lastSend(world), /Lost contact/);
    await watch.close();
    world.child.logs = [];
    const again = watcher(world, stateFile);
    const exhausted = "⚠️ I couldn't process the last request after multiple retries.";
    const ours = notice(T0 + 70, exhausted, prompt);
    world.thread.push(ours, notice(T0 + 71, exhausted, other),
      notice(T0 + 72, "Agent startup could not be confirmed. Mention me again to retry.", other));
    await tickAt(again, world, T0 + 100);
    await tickAt(again, world, T0 + 200);
    assert.equal(world.sends.length, 2);
    assert.match(lastSend(world), /retries exhausted/);
    assert.ok(lastSend(world).includes(ours.id));
    await again.close();
  }

  // After a missed start hook and restart, only the bridge ID identifies our turn.
  for (const exhausted of [true, false]) {
    const world = fakeWorld();
    const prompt = post(GATEWAY, T0 + 1, "Original request");
    const other = post(TEAMMATE, T0 + 15, "Separate request");
    const stateFile = fresh();
    const watch = watcher(world, stateFile);
    world.at(T0 + 10);
    await watch.turnEnded(hookAgent, { kind: "failed", error: { message: `Automatic retry queued. Buzz prompt ${prompt.id}` } });
    await watch.close();
    world.child.logs.push(inTurn(linkItem(prompt.id)));
    world.thread = [prompt, other, notice(T0 + 25, "I did not start: refused", other)];
    if (exhausted) world.thread.push(notice(T0 + 20, "⚠️ I couldn't process the last request after multiple retries.", prompt));
    world.turnResult = transcriptOf(T0 + 25, T0 + 30);
    world.turnResult.turn.triggering_event_ids = [other.id];
    const again = watcher(world, stateFile);
    await tickAt(again, world, T0 + 60);
    assert.match(lastSend(world), exhausted ? /retries exhausted/ : /Lost contact/);
    if (!exhausted) assert.deepEqual(world.turnArgs.slice(-2), ["--trigger", prompt.id]);
    await again.close();
  }

  // Missing a second start must not reuse the previous turn's timing or link.
  for (const scenario of ["unknown", "visible", "outside window", "closed"]) {
    const identified = scenario !== "unknown";
    const world = fakeWorld();
    const previous = post(GATEWAY, T0 + 1, "Previous request");
    const prompt = post(GATEWAY, T0 + 30, "Next request");
    world.thread = scenario === "outside window" ? [] : [previous, prompt];
    world.child.logs.push(inTurn(linkItem(previous.id)));
    const { watch, stateFile } = await start(world);
    world.at(T0 + 150);
    if (identified) world.child.logs.push(inTurn(linkItem(prompt.id)));
    const message = identified ? `Lost contact. Buzz prompt ${prompt.id}` : "Lost contact";
    await watch.turnEnded(hookAgent, { kind: "failed", error: { message } });
    await watch.close();
    const again = watcher(world, stateFile);
    if (scenario === "closed") world.thread.push(notice(T0 + 160, ENDED, prompt));
    // The matching turn completed before the bridge timed out.
    world.turnResult = identified ? transcriptOf(T0 + 31, T0 + 40) : transcriptOf(T0 + 2, T0 + 9);
    world.turnResult.turn.triggering_event_ids = [identified ? prompt.id : previous.id];
    await tickAt(again, world, T0 + 200);
    assert.match(lastSend(world), scenario === "closed" ? /Completed \(session closed\)/ : identified ? /Contact restored/ : /Lost contact/);
    await again.close();
  }

  // A later successful turn in the same thread can belong to a teammate.
  {
    const world = fakeWorld();
    const prompt = post(GATEWAY, T0 + 1, "Original request");
    const other = post(TEAMMATE, T0 + 15, "Separate request");
    const { watch } = await start(world, { outcome: { kind: "failed", error: { message: `Automatic retry queued. Buzz prompt ${prompt.id}` } } });
    world.child.logs.push(inTurn(linkItem(prompt.id)));
    world.thread = [prompt, other, notice(T0 + 20, "⚠️ I couldn't process the last request after multiple retries.", other)];
    world.turnResult = transcriptOf(T0 + 25, T0 + 30);
    world.turnResult.turn.triggering_event_ids = [other.id];
    await tickAt(watch, world, T0 + 60);
    assert.match(lastSend(world), /Lost contact/);
    assert.deepEqual(world.turnArgs.slice(-2), ["--trigger", prompt.id]);
    world.turnResult.turn.triggering_event_ids = [prompt.id];
    await tickAt(watch, world, T0 + 120);
    assert.match(lastSend(world), /Contact restored/);
    await watch.close();
  }

  // A legacy link cannot identify a failed prompt. Retry lookup after restart.
  {
    const world = fakeWorld();
    const prompt = post(GATEWAY, T0 + 1, "Original request");
    const other = post(TEAMMATE, T0 + 15, "Separate request");
    world.child.logs.push(inTurn(linkItem()));
    const { watch, stateFile } = await start(world, { outcome: { kind: "failed", error: { message: "lost contact" } } });
    await tickAt(watch, world, T0 + 60);
    await watch.close();
    const again = watcher(world, stateFile);
    world.turnResult = transcriptOf(T0 + 65, T0 + 80);
    world.turnResult.turn.triggering_event_ids = [other.id];
    await tickAt(again, world, T0 + 100);
    assert.match(lastSend(world), /Lost contact/);
    world.child.logs.push(inTurn(linkItem(prompt.id)));
    await tickAt(again, world, T0 + 150);
    assert.deepEqual(world.turnArgs.slice(-2), ["--trigger", prompt.id]);
    assert.match(lastSend(world), /Lost contact/);
    world.turnResult.turn.triggering_event_ids = [prompt.id];
    await tickAt(again, world, T0 + 200);
    assert.match(lastSend(world), /Contact restored/);
    assert.equal(world.sends.length, 2);
    await again.close();
  }

  // The retry may post before the watch ever reads the failed turn.
  for (const scenario of ["post then success", "post then exhaustion", "exhaustion alone", "success before first tick"]) {
    const world = fakeWorld();
    const { watch } = await start(world, { outcome: { kind: "failed", error: { message: "Automatic retry queued." } } });
    const prompt = post(GATEWAY, T0 + 1, "Please fix it");
    world.thread = [prompt];
    if (scenario.startsWith("post")) {
      world.thread.push(post(AGENT, T0 + 15, "Working on it"));
      world.turnResult = transcriptOf(T0 + 1, T0 + 10, "error");
      await tickAt(watch, world, T0 + 60);
      assert.match(lastSend(world), /Lost contact/);
    }
    world.child.logs.push(inTurn(linkItem(prompt.id)));
    if (scenario.includes("exhaustion")) {
      world.thread.push(notice(T0 + 85, "⚠️ I couldn't process the last request after multiple retries (private detail).", prompt));
    } else {
      world.turnResult = transcriptOf(T0 + 15, T0 + 80);
      world.turnResult.turn.triggering_event_ids = [prompt.id];
    }
    await tickAt(watch, world, T0 + 100);
    await tickAt(watch, world, T0 + 200);
    assert.equal(world.sends.length, scenario.startsWith("post") ? 2 : 1, scenario);
    assert.match(lastSend(world), scenario.includes("exhaustion") ? /retries exhausted/i : /Contact restored/);
    assert.doesNotMatch(lastSend(world), /private detail/);
    await watch.close();
  }

  // A failed turn (the bridge's silence timeout) is lost contact, not failure.
  // Without news the owner hears once; a completed transcript restores contact.
  {
    const world = fakeWorld();
    const error = "lost contact with the agent's turn: no activity for 120s. It may still be running; check the thread in Buzz.";
    world.child.status = "error";
    const { watch } = await start(world, { outcome: { kind: "failed", error: { message: error } } });
    await tickAt(watch, world, T0 + 60);
    assert.equal(world.sends.length, 1);
    assert.match(lastSend(world), /: Lost contact \(unconfirmed\)$/m);
    assert.ok(lastSend(world).includes(error));
    assert.match(lastSend(world), /^Action: Do not restart it yet/m);
    assert.match(lastSend(world), /Thread: unknown/);
    const card = summarizeHandoff({ id: CHILD, status: "error", metadata: world.metadata[CHILD], lastUserMessageAt: "x" }, []);
    assert.equal(card.status, "Lost contact", "the card names lost contact, not a generic error");
    await tickAt(watch, world, T0 + 60 + CONFIRM_SECS - 1);
    assert.equal(world.pushes.length, 0, "no page while recovery may still come");
    await tickAt(watch, world, T0 + 60 + CONFIRM_SECS);
    await tickAt(watch, world, T0 + 120 + CONFIRM_SECS);
    assert.equal(world.pushes.length, 1);
    assert.match(world.pushes[0].title, /Lost contact/);
    world.turnResult = transcriptOf(T0 + 1, T0 + 2000);
    world.child.logs.push(inTurn(linkItem(ROOT)));
    world.turnResult.turn.triggering_event_ids = [ROOT];
    await tickAt(watch, world, T0 + 2100);
    assert.equal(world.sends.length, 2);
    assert.match(lastSend(world), /: Contact restored$/m);
    assert.equal(world.metadata[CHILD][WAITING_KEY], null);
    await tickAt(watch, world, T0 + 2200);
    assert.equal(world.sends.length, 2, "neither the failure nor the recovery repeats");
    await watch.close();
  }

  // Routine posts from before the failure are no proof of life afterwards.
  {
    const world = fakeWorld();
    world.thread = [post(AGENT, T0 + 9, "Pushed the branch; CI is running.")];
    const { watch } = await start(world, { outcome: { kind: "failed", error: { message: "lost contact" } } });
    await tickAt(watch, world, T0 + 60);
    await tickAt(watch, world, T0 + 120);
    assert.deepEqual(world.sends.map(({ text }) => text.split("\n")[0].split(": ").at(-1)), ["Lost contact (unconfirmed)"]);
    await watch.close();
  }

  // A retry question is reported when the retry completes.
  {
    const world = fakeWorld();
    const { watch } = await start(world, { outcome: { kind: "failed", error: { message: "lost contact" } } });
    world.thread = [post(AGENT, T0 + 12, "Tests fail on main too. Should I fix main first?")];
    world.turnResult = transcriptOf(T0 + 11, T0 + 13);
    world.child.logs.push(inTurn(linkItem(ROOT)));
    world.turnResult.turn.triggering_event_ids = [ROOT];
    await tickAt(watch, world, T0 + 12 + QUIET_SECS);
    await tickAt(watch, world, T0 + 120 + QUIET_SECS);
    assert.deepEqual(world.sends.map(({ text }) => text.split("\n")[0].split(": ").at(-1)), ["Contact restored", "Waiting on an answer"]);
    await watch.close();
  }

  // A lost turn stays visible across restart and escalates until both sides identify it.
  for (const scenario of ["missing prompt", "invalid prompt", "missing triggers", "invalid triggers", "mismatch", "vanished", "startup"]) {
    const world = fakeWorld();
    const prompt = post(GATEWAY, T0 + 1, "Our request");
    const other = post(TEAMMATE, T0 + 20, "Another request");
    const unknown = ["missing prompt", "invalid prompt", "vanished"].includes(scenario);
    const message = scenario === "invalid prompt" ? `Buzz prompt ${prompt.id}f` : "Retry queued";
    const outcome = scenario === "vanished" ? null : scenario === "startup" ? { kind: "completed" } : { kind: "failed", error: { message } };
    const { watch, stateFile } = await start(world, { outcome });
    if (!unknown) world.child.logs.push(inTurn(linkItem(prompt.id)));
    world.thread = [prompt, other];
    if (scenario === "startup") world.thread.push(notice(T0 + 25, "Agent startup could not be confirmed. Mention me again to retry.", prompt));
    world.turnResult = transcriptOf(T0 + 30, T0 + 50);
    const ids = scenario === "missing triggers" ? undefined : scenario === "invalid triggers" ? [prompt.id + "f"] :
      unknown ? [prompt.id] : [other.id];
    world.turnResult.turn.triggering_event_ids = ids;
    await tickAt(watch, world, T0 + VANISH_SECS);
    assert.match(lastSend(world), /Lost contact/, scenario);
    await watch.close();
    const again = watcher(world, stateFile);
    world.thread.push(post(AGENT, T0 + VANISH_SECS + 1, "Working on another request"));
    if (scenario === "vanished") world.thread.push(notice(T0 + VANISH_SECS + 2, ENDED, other));
    await tickAt(again, world, T0 + VANISH_SECS + CONFIRM_SECS);
    assert.equal(world.sends.length, 1, scenario);
    assert.equal(world.pushes.length, 1, scenario);
    if (unknown) assert.equal(world.turnArgs, undefined);
    assert.match(world.pushes[0].title, /Lost contact/, scenario);
    world.child.logs.push(inTurn(linkItem(prompt.id)));
    world.turnResult.turn.triggering_event_ids = [other.id, prompt.id];
    await tickAt(again, world, T0 + VANISH_SECS + CONFIRM_SECS + 60);
    assert.deepEqual(world.turnArgs.slice(-2), ["--trigger", prompt.id]);
    assert.equal(world.sends.length, 2, scenario);
    assert.match(lastSend(world), /Contact restored/, scenario);
    await again.close();
  }

  // /fresh can leave the old root in metadata. Neither a failed lookup nor
  // a missed start hook permits a read or a notice against that root.
  for (const withStart of [true, false]) {
    const world = fakeWorld();
    const root = id();
    const queries = [];
    const exec = world.exec;
    world.exec = (command, args) => {
      queries.push(args);
      return exec(command, args);
    };
    const stateFile = fresh();
    const watch = watcher(world, stateFile);
    watch.attach(world.api);
    if (withStart) await watch.turnStarted(hookAgent);
    world.at(T0 + 10);
    await watch.turnEnded(hookAgent, { kind: "failed", error: { message: `Buzz prompt ${root}` } });
    const logs = world.cli.logs;
    world.cli.logs = async () => { throw new Error("timeline unavailable"); };
    await tickAt(watch, world, T0 + 60);
    assert.match(lastSend(world), /Lost contact/);
    await watch.close();
    assert.equal(queries.length, 0);
    world.cli.logs = logs;
    world.root = root;
    world.child.logs.push(inTurn(linkItem(id())));
    const again = watcher(world, stateFile);
    await tickAt(again, world, T0 + 120);
    const unresolved = queries.length;
    world.child.logs.push(inTurn({ type: "tool_call", status: "completed", metadata: { title: "Buzz prompt signed" },
      callId: `buzz-thread:signed:${CHANNEL}:${root}:${root}` }));
    await tickAt(again, world, T0 + 180);
    await again.close();
    world.child.logs = [];
    world.turnResult = transcriptOf(T0 + 2, T0 + 40);
    world.turnResult.turn.triggering_event_ids = [root];
    const resumed = watcher(world, stateFile);
    await tickAt(resumed, world, T0 + 240);
    await tickAt(resumed, world, T0 + 300);
    assert.match(lastSend(world), /Contact restored/);
    assert.equal(world.sends.length, 2);
    assert.match(world.sends[0].text, /Thread: unknown/);
    assert.equal(world.metadata[CHILD][WAITING_KEY].link, null);
    assert.equal(unresolved, 0);
    assert.ok(queries.every((args) => args.includes(root) && !args.includes(ROOT)));
    assert.ok(world.sends.every(({ text }) => !text.includes(THREAD)));
    assert.match(lastSend(world), /Open worker chat/);
    assert.deepEqual(world.turnArgs.slice(-5), ["--thread", root, AGENT, "--trigger", root]);
    await resumed.close();
  }

  // An older watcher may already have queued the stale URL for a busy parent.
  {
    const world = fakeWorld();
    const { watch, stateFile } = await start(world, { outcome: { kind: "failed", error: { message: `Buzz prompt ${id()}` } } });
    world.parent.archived = true;
    await tickAt(watch, world, T0 + 60);
    await watch.close();
    const saved = JSON.parse(await readFile(stateFile, "utf8"));
    const child = saved.children[CHILD];
    child.link = THREAD;
    child.outbox[0].text = child.outbox[0].text.replace("Thread: unknown", `Thread: ${THREAD}`);
    await writeFile(stateFile, JSON.stringify(saved));
    world.parent.archived = false;
    const again = watcher(world, stateFile);
    await tickAt(again, world, T0 + 120);
    assert.match(lastSend(world), /Thread: unknown/);
    assert.equal(world.reads, 0);
    await again.close();
  }

  // /fresh changes the root. Either reserved update identifies the new thread
  // even if the daemon dies before the end hook updates the old metadata.
  for (const signed of [true, false]) {
    const world = fakeWorld();
    const { watch, stateFile } = await start(world, { outcome: null });
    await watch.close();
    const root = id();
    world.root = root;
    const item = linkItem(root);
    item.callId = signed ? `buzz-thread:signed:${CHANNEL}:${root}:${root}` : `buzz-thread:${root}:${root}`;
    item.metadata.title = signed ? "Buzz prompt signed" : "Buzz thread";
    item.detail.output = signed ? null : { url: THREAD.replace(ROOT, root) };
    world.child.logs.push(inTurn(item));
    const again = watcher(world, stateFile);
    await tickAt(again, world, T0 + VANISH_SECS);
    assert.deepEqual(world.turnArgs.slice(-5), ["--thread", root, AGENT, "--trigger", root]);
    await again.close();
    world.child.logs = [];
    const resumed = watcher(world, stateFile);
    world.turnResult = transcriptOf(T0 + 2, T0 + 40);
    world.turnResult.turn.triggering_event_ids = [root];
    await tickAt(resumed, world, T0 + VANISH_SECS + 60);
    assert.match(lastSend(world), /Contact restored/);
    assert.match(lastSend(world), /Open worker chat/);
    await resumed.close();
  }

  // A turn that vanished (bridge or daemon restart): found from the saved turn
  // after a restart, unless a transcript shows it completed after the prompt.
  // The bridge's turn-ending link is no proof: its error path reports it too.
  for (const completed of [false, true]) {
    const world = fakeWorld();
    const { watch, stateFile } = await start(world, { outcome: null });
    world.child.status = "running";
    await tickAt(watch, world, T0 + 30);
    await watch.close();
    world.child.status = "idle";
    world.child.logs.push(inTurn(linkItem(ROOT)));
    // The thread read fails, so only the transcript speaks for the turn.
    world.threadFails = 100;
    if (completed) {
      world.turnResult = transcriptOf(T0 + 2, T0 + 40);
      world.turnResult.turn.triggering_event_ids = [ROOT];
    }
    const again = watcher(world, stateFile);
    await tickAt(again, world, T0 + VANISH_SECS - 1);
    assert.equal(world.sends.length, 0, "a young turn may not show as running yet");
    await tickAt(again, world, T0 + VANISH_SECS);
    assert.equal(world.sends.length, completed ? 0 : 1);
    if (!completed) assert.match(lastSend(world), /without a result or a completion callback/);
    await again.close();
  }
  {
    // A transcript of an earlier turn is no proof the vanished one completed.
    const world = fakeWorld();
    const { watch } = await start(world, { outcome: null });
    world.child.status = "idle";
    world.turnResult = transcriptOf(T0 - 700, T0 - 600);
    world.child.logs.push(inTurn(linkItem(ROOT)));
    world.turnResult.turn.triggering_event_ids = [ROOT];
    await tickAt(watch, world, T0 + VANISH_SECS);
    assert.equal(world.sends.length, 1);
    await watch.close();
  }

  {
    const world = fakeWorld();
    const { watch } = await start(world, { outcome: null });
    world.child.status = "idle";
    world.child.logs.push(inTurn(linkItem(ROOT)));
    world.readFails = world.turnReadFails = true;
    await tickAt(watch, world, T0 + VANISH_SECS);
    assert.match(lastSend(world), /Lost contact/);
    world.turnReadFails = false;
    world.turnResult = transcriptOf(T0 + 2, T0 + 40);
    world.turnResult.turn.triggering_event_ids = [ROOT];
    await tickAt(watch, world, T0 + VANISH_SECS + 60);
    assert.match(lastSend(world), /Contact restored/);
    await watch.close();
  }

  // The thread is readable and already shows closure. A transient transcript
  // failure must not turn into an independent restoration before replay.
  for (const scenario of ["normal", "offline", "repeated", "late", "new turn"]) {
    const world = fakeWorld();
    const { watch, stateFile } = await start(world, { outcome: null });
    const prompt = post(GATEWAY, T0 + 1, "Run tests");
    const vanishedAt = T0 + VANISH_SECS;
    world.child.status = "idle";
    world.child.logs.push(inTurn(linkItem(prompt.id)));
    world.thread = [prompt];
    await tickAt(watch, world, vanishedAt);
    assert.match(lastSend(world), /Lost contact/);

    const late = scenario === "late";
    const end = notice(vanishedAt + 20, late
      ? "This thread's agent session ended without a saved checkpoint, so it cannot be restored."
      : ENDED, prompt);
    world.thread.push(end);
    world.turnResult = transcriptOf(T0 + 2, late ? end.created_at + 1 : T0 + 40);
    world.turnResult.turn.triggering_event_ids = [prompt.id];
    world.turnFails = 1;
    await tickAt(watch, world, vanishedAt + 60);
    assert.equal(world.turnFails, 0);
    assert.equal(world.sends.length, 1, "leave the failed lookup for the next poll");
    assert.equal(world.metadata[CHILD][WAITING_KEY].kind, "lost");
    await watch.close();

    world.child.logs = []; // Only the saved watch can identify the prompt now.
    const replay = watcher(world, stateFile);
    replay.attach(world.api);
    if (scenario === "new turn") {
      const next = vanishedAt + 120;
      world.at(next);
      await replay.turnStarted(hookAgent);
      const newer = post(GATEWAY, next + 1, "Run again");
      world.child.logs.push({ ...linkItem(newer.id), at: (next + 2) * 1000 });
      world.thread.push(newer);
      world.threadFails = 2;
      await tickAt(replay, world, next + VANISH_SECS);
      assert.match(lastSend(world), /Lost contact/);
      world.turnResult = transcriptOf(next + 2, next + 30);
      world.turnResult.turn.triggering_event_ids = [newer.id];
      await tickAt(replay, world, next + VANISH_SECS + 60);
      assert.match(lastSend(world), /Contact restored/);
      await tickAt(replay, world, next + VANISH_SECS + 120);
      assert.equal(world.sends.length, 3, "the old closure cannot resolve the new prompt");
      await replay.close();
      continue;
    }
    world.threadFails = scenario === "normal" ? 0 : scenario === "repeated" ? 3 : 1;
    if (scenario === "repeated") {
      world.turnFails = 2;
      await tickAt(replay, world, vanishedAt + 80);
      await tickAt(replay, world, vanishedAt + 100);
      assert.equal(world.sends.length, 1);
    }
    await tickAt(replay, world, vanishedAt + 120);
    assert.ok(lastSend(world).includes(end.id));
    if (late) {
      assert.match(lastSend(world), /Ended \(confirmed\)/);
      assert.match(lastSend(world), /Action: .*\/fresh/);
    } else {
      assert.match(lastSend(world), /Completed \(session closed\)/);
      assert.doesNotMatch(lastSend(world), /restore|recover|fresh/i);
      assert.equal(world.metadata[CHILD][WAITING_KEY], null);
      assert.equal(world.pushes.length, 0);
    }
    await tickAt(replay, world, vanishedAt + 180);
    await replay.close();
    assert.equal(world.sends.length, 2, "one loss and one closure across restart and replay");
  }

  // A running worker is never called lost for being quiet, with or without
  // visible output: heartbeats reach the bridge, not the timeline.
  for (const output of [false, true]) {
    const world = fakeWorld();
    const { watch } = await start(world, { outcome: null });
    world.child.status = "running";
    if (output) world.child.logs.push({ type: "tool_call", callId: "c1", name: "bash", status: "running" });
    for (const minutes of [5, 20, 60, 240]) await tickAt(watch, world, T0 + minutes * 60);
    assert.equal(world.sends.length, 0);
    assert.equal(world.reads, 0, "a running worker's thread is not read without cause");
    await watch.close();
  }

  // A session can close after the worker returned its result. Only the
  // matching transcript proves completion, even across a daemon restart.
  {
    const world = fakeWorld();
    const { watch, stateFile } = await start(world);
    const prompt = post(GATEWAY, T0 + 1, "Run tests");
    const answer = post(AGENT, T0 + 6, "All tests passed.");
    world.child.logs.push(inTurn(linkItem(prompt.id)), inTurn(assistant(answer.content)));
    world.turnResult = transcriptOf(T0 + 2, T0 + 8);
    world.turnResult.turn.triggering_event_ids = [prompt.id];
    world.thread = [prompt, answer, notice(T0 + 100, ENDED, prompt)];
    world.turnReadFails = true;
    await tickAt(watch, world, T0 + 120);
    assert.equal(world.sends.length, 0, "a failed lookup leaves the notice for replay");
    world.turnReadFails = false;
    await tickAt(watch, world, T0 + 200);
    assert.equal(world.sends.length, 1);
    assert.match(lastSend(world), /Completed \(session closed\)/);
    assert.doesNotMatch(lastSend(world), /restore|delegate again|recover|fresh/i);
    const agent = { ...hookAgent, status: "idle", attentionReason: "finished", lastUserMessageAt: "x", metadata: world.metadata[CHILD] };
    const rows = [{ item: assistant(answer.content), turnId: "first" }];
    assert.equal(summarizeHandoff(agent, rows).status, "Finished");
    assert.equal(summarizeHandoff(agent, rows).detail, answer.content);
    assert.equal(summarizeHandoff({ ...agent, status: "error" }, rows).status, "Blocked");
    assert.equal(summarizeHandoff({ ...agent, pendingPermissions: [{}] }, rows).detail, "Waiting for approval");
    await watch.close();

    const replay = watcher(world, stateFile);
    replay.attach(world.api);
    await tickAt(replay, world, T0 + 300);
    assert.equal(world.sends.length, 1);
    assert.equal(world.pushes.length, 0);
    await replay.turnStarted(hookAgent);
    const newer = post(GATEWAY, T0 + 302, "Run again");
    world.child.logs.push({ ...linkItem(newer.id), at: (T0 + 303) * 1000 });
    world.at(T0 + 310);
    await replay.turnEnded(hookAgent, { kind: "completed" });
    world.thread.push(newer, notice(T0 + 320, ENDED, newer));
    world.turnResult = transcriptOf(T0 + 303, T0 + 305);
    world.turnResult.turn.triggering_event_ids = [prompt.id];
    await tickAt(replay, world, T0 + 400);
    assert.equal(world.sends.length, 2);
    assert.match(lastSend(world), /Ended \(confirmed\)/);
    assert.match(lastSend(world), /Action: .*restoring/);
    assert.equal(world.metadata[CHILD][WAITING_KEY].kind, "ended");
    await replay.close();
  }

  for (const reason of ["refusal", "max_tokens", "error", "end_turn"]) {
    const world = fakeWorld();
    const { watch } = await start(world, { outcome: { kind: "failed", error: { message: "bridge timeout" } } });
    const prompt = post(GATEWAY, T0 + 1, "Check tests");
    world.child.logs.push(inTurn(linkItem(prompt.id)));
    world.thread = [prompt];
    await tickAt(watch, world, T0 + 60);
    assert.match(lastSend(world), /Lost contact/);
    world.turnResult = transcriptOf(T0 + 2, T0 + 90, reason);
    world.turnResult.turn.triggering_event_ids = [prompt.id];
    if (reason !== "end_turn") {
      await tickAt(watch, world, T0 + 95);
      assert.equal(world.metadata[CHILD][WAITING_KEY].kind, "lost");
    }
    world.thread.push(notice(T0 + 100, ENDED, prompt));
    await tickAt(watch, world, T0 + 200);
    const completed = reason === "end_turn";
    assert.match(lastSend(world), completed ? /Completed \(session closed\)/ : /Ended \(confirmed\)/);
    assert.equal(world.metadata[CHILD][WAITING_KEY]?.kind, completed ? undefined : "ended");
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.sends.length, 2);
    await watch.close();
  }

  // A manager notice replying to the current prompt is a confirmed end; it supersedes lost contact.
  {
    const world = fakeWorld();
    const { watch } = await start(world, { outcome: { kind: "failed", error: { message: "relay unreachable" } } });
    await tickAt(watch, world, T0 + 60);
    const prompt = post(GATEWAY, T0 + 1, "@Brokkr fix the flaky test");
    world.child.logs.push(inTurn(linkItem(prompt.id)));
    const ended = notice(T0 + 100, "This thread's agent session ended without a saved checkpoint, so it cannot be restored. Mention me in a new thread.", prompt);
    world.thread = [prompt, ended];
    await tickAt(watch, world, T0 + 200);
    assert.equal(world.sends.length, 2);
    assert.match(lastSend(world), /: Ended \(confirmed\)$/m);
    assert.ok(lastSend(world).includes("without a saved checkpoint"));
    assert.match(lastSend(world), /Action: .*\/fresh/);
    assert.doesNotMatch(lastSend(world), /Action: .*(restore|recover)/);
    assert.ok(lastSend(world).includes(ended.id));
    assert.equal(summarizeHandoff({ id: CHILD, status: "idle", metadata: world.metadata[CHILD], lastUserMessageAt: "x" }, []).status, "Ended");
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.sends.length, 2);
    await watch.close();
  }
  {
    // A delayed refusal of the previous prompt does not end the current one.
    const world = fakeWorld();
    const { watch } = await start(world);
    const earlier = post(GATEWAY, T0 - 300, "@Brokkr earlier task");
    world.thread = [earlier, post(GATEWAY, T0 + 1, "@Brokkr current task"), notice(T0 + 100, ENDED, earlier)];
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.sends.length, 0);
    await watch.close();
  }
  // Only a confirmed capacity refusal gives the parent a bounded reassignment.
  for (const busy of [true, false]) {
    const world = fakeWorld();
    const { watch } = await start(world);
    const prompt = post(GATEWAY, T0 + 1, "@Brokkr current task");
    world.child.logs.push(inTurn(linkItem(prompt.id)));
    const reason = busy ? "I did not start: Another thread has reserved this worker's Claude subscription. Wait for it to finish or choose another available worker."
      : "I did not start: This work account was revoked.";
    world.thread = [prompt, notice(T0 + 100, reason, prompt)];
    await tickAt(watch, world, T0 + 200);
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.sends.length, 1);
    assert.ok(lastSend(world).includes(reason));
    assert.equal(lastSend(world).includes("reassign once"), busy);
    await watch.close();
  }
  {
    // A launch the manager could not confirm is lost contact, not an end.
    const world = fakeWorld();
    const { watch } = await start(world);
    const prompt = post(GATEWAY, T0 + 1, "@Brokkr current task");
    world.child.logs.push(inTurn(linkItem(prompt.id)));
    world.thread = [prompt, notice(T0 + 100, "Agent startup could not be confirmed. Mention me again to retry.", prompt)];
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.sends.length, 1);
    assert.match(lastSend(world), /: Lost contact \(unconfirmed\)$/m);
    assert.match(lastSend(world), /could not confirm the worker started/);
    assert.doesNotMatch(lastSend(world), /reassign once/);
    await watch.close();
  }

  // An unknown send outcome: found in the parent's timeline, it is not resent;
  // while the parent runs it waits; once idle without it, it is sent again.
  for (const already of [true, false]) {
    const world = fakeWorld();
    const question = post(AGENT, T0 + 100, "Which region?");
    world.thread = [question];
    const key = `question:${question.id}`;
    const stateFile = fresh();
    await writeFile(stateFile, JSON.stringify({ version: 2, children: { [CHILD]: {
      parent: PARENT, agent: AGENT, label: "Brokkr", link: THREAD, trackedAt: T0, turn: { startedAt: T0, endedAt: T0 + 10, outcome: "completed" },
      alert: { kind: "question", key, since: T0 + 200, text: "Which region?", id: question.id, at: T0 + 100, needsYou: false, notify: "no", notifyAttempts: 0 },
      outbox: [{ key, text: `old ${marker(key)}`, state: "attempted", attemptedAt: T0 + 200, failures: 0 }], handled: [key],
    } } }));
    if (already) world.parent.logs.push({ type: "tool_call", agentMessage: { event: "message", text: `old ${marker(key)}` }, at: (T0 + 200) * 1000 });
    world.parent.status = "running";
    const watch = watcher(world, stateFile);
    await tickAt(watch, world, T0 + 200 + RESEND_AFTER_SECS + 10);
    assert.equal(world.sends.length, 0, "a running parent may still hold it in its queue");
    world.parent.status = "idle";
    await tickAt(watch, world, T0 + 200 + RESEND_AFTER_SECS + 70);
    assert.equal(world.sends.length, already ? 0 : 1);
    await tickAt(watch, world, T0 + 200 + RESEND_AFTER_SECS + 130);
    assert.equal(world.sends.length, already ? 0 : 1);
    assert.ok(world.logReads.some(({ agentId, since }) => agentId === PARENT && since === (T0 + 200 - 60) * 1000),
      "the lookup reads everything since the attempt, not only the newest items");
    await watch.close();
  }

  // The owner is paged when the worker needs their decision, also when the
  // summary comes after the question was already delivered.
  {
    const world = fakeWorld();
    const { watch } = await start(world);
    const question = post(AGENT, T0 + 100, "Should the limit be 3 or 5?");
    world.thread = [question];
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.pushes.length, 0);
    world.thread.push(progress(AGENT, T0 + 310, "needs-you", "needs a decision on the limit"));
    await tickAt(watch, world, T0 + 400);
    assert.equal(world.sends.length, 1, "the same question is not delivered twice");
    assert.equal(world.pushes.length, 1);
    assert.match(world.pushes[0].body, /3 or 5/);
    await watch.close();
  }
  // With the parent archived, the owner is paged and the push opens the worker.
  {
    const world = fakeWorld();
    world.parent.archived = true;
    const { watch } = await start(world);
    world.thread = [post(AGENT, T0 + 100, "Which region?")];
    await tickAt(watch, world, T0 + 300);
    await tickAt(watch, world, T0 + 400);
    assert.equal(world.sends.length, 0);
    assert.equal(world.pushes.length, 1);
    assert.equal(world.pushes[0].open.agentId, CHILD);
    await watch.close();
  }
  // Failed sends page the owner after the budget; a rejected push is retried, then stops.
  {
    const world = fakeWorld();
    world.sendFails = MAX_ATTEMPTS;
    world.pushResults = [new Error("host unavailable"), { status: "rate_limited" }];
    const { watch } = await start(world);
    world.thread = [post(AGENT, T0 + 100, "Which region?")];
    for (let n = 0; n < MAX_ATTEMPTS; n++) await tickAt(watch, world, T0 + 300 + n * 60);
    assert.equal(world.sends.length, 0);
    assert.equal(world.pushes.length, 1, "the first push was rejected");
    await tickAt(watch, world, T0 + 700);
    await tickAt(watch, world, T0 + 760);
    await tickAt(watch, world, T0 + 820);
    assert.equal(world.pushes.length, 3, "rejected, then rate limited, then sent");
    await watch.close();
  }

  // Archiving clears the card durably, retrying a failed clear.
  {
    const world = fakeWorld();
    const { watch, stateFile } = await start(world);
    world.thread = [post(AGENT, T0 + 100, "Which region?")];
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.metadata[CHILD][WAITING_KEY].kind, "question");
    world.child.archived = true;
    world.metadataFails = 1;
    await tickAt(watch, world, T0 + 400);
    assert.ok(parseState(await readFile(stateFile, "utf8")).children[CHILD], "kept until its card is cleared");
    await tickAt(watch, world, T0 + 500);
    assert.equal(world.metadata[CHILD][WAITING_KEY], null);
    assert.equal(parseState(await readFile(stateFile, "utf8")).children[CHILD], undefined);
    await watch.close();
  }

  // A revived worker can start a new turn while its archive cleanup waits.
  {
    const world = fakeWorld();
    const { watch, stateFile } = await start(world);
    world.thread = [post(AGENT, T0 + 100, "Which region?")];
    await tickAt(watch, world, T0 + 300);
    world.child.archived = true;
    const ref = world.api.agents.ref;
    let release;
    const clearing = new Promise(resolve => {
      world.api.agents.ref = id => ({ async setMetadata(patch) {
        if (!release) await new Promise(done => { release = done; resolve(); });
        await ref(id).setMetadata(patch);
      } });
    });
    const archived = tickAt(watch, world, T0 + 400);
    await clearing;
    world.child.archived = false;
    world.at(T0 + 401);
    await watch.turnStarted(hookAgent);
    release();
    await archived;
    await watch.close();
    assert.equal(parseState(await readFile(stateFile, "utf8")).children[CHILD]?.turn.startedAt, T0 + 401);
  }

  // A card that cannot be updated never holds up delivery.
  {
    const world = fakeWorld();
    world.metadataFails = 100;
    const { watch } = await start(world);
    world.thread = [post(AGENT, T0 + 100, "Which region?")];
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.sends.length, 1);
    await watch.close();
  }

  // Closing while a read is pending starts no further side effect.
  {
    const world = fakeWorld();
    const { watch } = await start(world);
    world.thread = [post(AGENT, T0 + 100, "Which region?")];
    let release;
    world.readGate = new Promise((resolve) => { release = resolve; });
    world.at(T0 + 300);
    const pending = watch.tick();
    await new Promise((resolve) => setTimeout(resolve, 20));
    const closing = watch.close();
    release();
    await Promise.all([pending, closing]);
    assert.equal(world.sends.length, 0);
  }

  // A new prompt during a pending read: the read's result is stale and dropped.
  {
    const world = fakeWorld();
    const { watch } = await start(world);
    world.thread = [post(AGENT, T0 + 100, "Which region?")];
    let release;
    world.readGate = new Promise((resolve) => { release = resolve; });
    world.at(T0 + 300);
    const pending = watch.tick();
    await new Promise((resolve) => setTimeout(resolve, 20));
    await watch.turnStarted(hookAgent);
    release();
    await pending;
    await tickAt(watch, world, T0 + 400);
    assert.equal(world.sends.length, 0, "the new prompt answered the question the read found");
    await watch.close();
  }

  // After a restart with no hook and no app, `start()` alone delivers.
  {
    const world = fakeWorld();
    const { watch, stateFile } = await start(world, { api: false });
    await watch.close();
    world.thread = [post(AGENT, T0 + 100, "Which region?")];
    world.at(T0 + 300);
    const booted = watcher(world, stateFile, { intervalMs: 3_600_000 });
    booted.start();
    for (let n = 0; n < 50 && world.sends.length === 0; n++) await new Promise((resolve) => setTimeout(resolve, 10));
    assert.equal(world.sends.length, 1);
    await booted.close();
  }

  // A notice whose attempt cannot be recorded is not sent until it can be.
  {
    const world = fakeWorld();
    const sub = path.join(dir, "gone");
    await mkdir(sub);
    const { watch } = await start(world, { stateFile: path.join(sub, "state.json") });
    await watch.tick();
    await rm(sub, { recursive: true });
    world.thread = [post(AGENT, T0 + 100, "Which region?")];
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.sends.length, 0, "an unrecorded attempt could repeat after a restart");
    await mkdir(sub);
    await tickAt(watch, world, T0 + 360);
    await tickAt(watch, world, T0 + 420);
    assert.equal(world.sends.length, 1);
    await watch.close();
  }

  // The attempt is recorded right before the send; if that write fails, nothing is sent.
  {
    const world = fakeWorld();
    const sub = path.join(dir, "late");
    await mkdir(sub);
    const { watch } = await start(world, { stateFile: path.join(sub, "state.json") });
    world.thread = [post(AGENT, T0 + 100, "Which region?")];
    world.onParentInspect = async () => { world.onParentInspect = null; await rm(sub, { recursive: true }); };
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.sends.length, 0);
    await mkdir(sub);
    await tickAt(watch, world, T0 + 360);
    assert.equal(world.sends.length, 1);
    await watch.close();
  }

  // A mention of the owner is pushed by the mentions inbox, never here.
  {
    const world = fakeWorld();
    const { watch } = await start(world);
    world.thread = [post(AGENT, T0 + 100, "Ready for your review.", [["p", OWNER]])];
    await tickAt(watch, world, T0 + 300);
    await tickAt(watch, world, T0 + 300 + ESCALATE_SECS);
    assert.equal(world.sends.length, 1);
    assert.equal(world.pushes.length, 0);
    await watch.close();
  }

  // A running worker that posts a question cannot prove recovery; its own turn reports the question.
  {
    const world = fakeWorld();
    const { watch } = await start(world, { outcome: { kind: "failed", error: { message: "lost contact" } } });
    await tickAt(watch, world, T0 + 60);
    world.child.status = "running";
    world.thread = [post(AGENT, T0 + 100, "Which region?")];
    await tickAt(watch, world, T0 + 200);
    assert.deepEqual(world.sends.map(({ text }) => text.split("\n")[0].split(": ").at(-1)), ["Lost contact (unconfirmed)"]);
    await watch.close();
  }

  // The CLI adapter: an agent-source, queued, non-blocking send, and a missing agent is null.
  {
    const calls = [];
    const cli = paseoCli(async (command, args, _timeout, _signal, _input, env) => {
      calls.push({ command, args, env });
      if (args[1] === "inspect") return args[2] === "gone" ? { code: 1, stdout: "", stderr: "Agent not found: gone" }
        : { code: 0, stdout: JSON.stringify({ Id: args[2], Status: "idle", Archived: false, ArchivedAt: null, Name: "x" }) };
      return { code: 0, stdout: JSON.stringify({ status: "queued" }) };
    });
    assert.equal(await cli.inspect("gone"), null);
    assert.deepEqual(await cli.inspect(PARENT), { id: PARENT, status: "idle", archived: false, title: "x" });
    await cli.logs(CHILD);
    assert.deepEqual(calls.at(-1).args.slice(-2), ["--tail", "200"]);
    await cli.send(PARENT, CHILD, "hello");
    assert.deepEqual(calls.at(-1), { command: "paseo", env: { PASEO_AGENT_ID: CHILD },
      args: ["agent", "send", PARENT, "--behavior", "queue", "--no-wait", "--json", "--prompt", "hello"] });
    const failing = paseoCli(async () => ({ code: 2, stdout: "", stderr: "daemon unavailable" }));
    await assert.rejects(failing.inspect(PARENT), /paseo agent inspect failed/, "an unreachable daemon is not a missing agent");
  }

  // Forseti B1: the worker completed inside the bridge's silence gap, before
  // Paseo recorded the failure. Its transcript restores contact.
  {
    const world = fakeWorld();
    world.thread = [post(AGENT, T0 + 5, "Done: PR opened, CI green.")];
    world.turnResult = transcriptOf(T0 + 1, T0 + 5);
    world.child.logs.push(inTurn(linkItem(ROOT)));
    world.turnResult.turn.triggering_event_ids = [ROOT];
    const { watch } = await start(world, { outcome: { kind: "failed", error: { message: "lost contact" } } });
    await tickAt(watch, world, T0 + 60);
    await tickAt(watch, world, T0 + 600);
    await tickAt(watch, world, T0 + 60 + CONFIRM_SECS);
    assert.equal(world.sends.length, 1);
    assert.match(lastSend(world), /Contact restored/);
    assert.equal(world.pushes.length, 0, "the owner is not paged for a turn that completed");
    assert.equal(world.metadata[CHILD]?.[WAITING_KEY] ?? null, null);
    await watch.close();
  }
  {
    // The same once the Lost contact notice went out: then Contact restored follows.
    const world = fakeWorld();
    const { watch } = await start(world, { outcome: { kind: "failed", error: { message: "lost contact" } } });
    await tickAt(watch, world, T0 + 60);
    world.turnResult = transcriptOf(T0 + 1, T0 + 5);
    world.child.logs.push(inTurn(linkItem(ROOT)));
    world.turnResult.turn.triggering_event_ids = [ROOT];
    await tickAt(watch, world, T0 + 120);
    assert.deepEqual(world.sends.map(({ text }) => text.split("\n")[0].split(": ").at(-1)), ["Lost contact (unconfirmed)", "Contact restored"]);
    await watch.close();
  }

  // Forseti B2: a turn that vanishes soon after a quick follow-up prompt is
  // not masked by the previous turn's recent transcript.
  {
    const world = fakeWorld();
    const { watch, stateFile } = await start(world);
    world.turnResult = transcriptOf(T0 + 1, T0 + 10);
    world.at(T0 + 40);
    await watch.turnStarted(hookAgent);
    await watch.close();
    world.threadFails = 100;
    const again = watcher(world, stateFile);
    await tickAt(again, world, T0 + 40 + VANISH_SECS + 5);
    await tickAt(again, world, T0 + 1300);
    assert.equal(world.sends.length, 1);
    assert.match(lastSend(world), /without a result or a completion callback/);
    await again.close();
  }
  // Edges of the prompt match: a prior turn stamped just after the prompt by
  // a fast agent clock, and a very short prior turn that ended just before it.
  for (const [started, ended] of [[T0 - 20, T0 + 3], [T0 - 5, T0 - 1]]) {
    const world = fakeWorld();
    const { watch } = await start(world, { outcome: null });
    world.turnResult = transcriptOf(started, ended);
    world.child.logs.push(inTurn(linkItem(ROOT)));
    world.turnResult.turn.triggering_event_ids = [ROOT];
    world.threadFails = 100;
    await tickAt(watch, world, T0 + VANISH_SECS);
    assert.equal(world.sends.length, 1, `a transcript ${started - T0}..${ended - T0} is not this prompt's turn`);
    await watch.close();
  }
  {
    // A transcript whose stop reason is `error` is no completion.
    const world = fakeWorld();
    const { watch } = await start(world, { outcome: null });
    world.turnResult = transcriptOf(T0 + 2, T0 + 30, "error");
    world.child.logs.push(inTurn(linkItem(ROOT)));
    world.turnResult.turn.triggering_event_ids = [ROOT];
    world.threadFails = 100;
    await tickAt(watch, world, T0 + VANISH_SECS);
    assert.equal(world.sends.length, 1);
    await watch.close();
  }

  // Forseti S1: a question after a long summary in the same timeline item was carried.
  {
    const world = fakeWorld();
    const { watch } = await start(world);
    const summary = `${"Summary of the work so far, with details. ".repeat(5)}Should the retry limit be 3 or 5?`;
    world.child.logs.push(inTurn(assistant(summary)));
    world.parent.logs.push(afterTurn(finished(summary)));
    world.thread = [post(AGENT, T0 + 5, "Should the retry limit be 3 or 5?")];
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.sends.length, 0);
    await watch.close();
  }

  // A session-ended notice the completed turn already showed is not sent again; the card records it.
  for (const shownInTurn of [true, false]) {
    const world = fakeWorld();
    const { watch } = await start(world);
    const prompt = post(GATEWAY, T0 + 1, "@Brokkr current task");
    world.child.logs.push(inTurn(linkItem(prompt.id)));
    world.thread = [prompt, notice(T0 + 8, ENDED, prompt)];
    if (shownInTurn) world.child.logs.push(inTurn(assistant(`> ${ENDED}`)));
    if (shownInTurn) world.parent.logs.push(afterTurn(finished(`> ${ENDED}`)));
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.sends.length, shownInTurn ? 0 : 1);
    assert.equal(world.metadata[CHILD][WAITING_KEY].kind, "ended");
    await watch.close();
  }

  // After a failed turn the parent was told Lost contact, so Ended follows even if the timeline showed the notice.
  {
    const world = fakeWorld();
    const { watch } = await start(world, { outcome: { kind: "failed", error: { message: "lost contact" } } });
    const prompt = post(GATEWAY, T0 + 1, "@Brokkr current task");
    world.child.logs.push(inTurn(linkItem(prompt.id)));
    world.parent.logs.push(finished(`> ${ENDED}`));
    await tickAt(watch, world, T0 + 60);
    world.thread = [prompt, notice(T0 + 90, ENDED, prompt)];
    await tickAt(watch, world, T0 + 120);
    assert.deepEqual(world.sends.map(({ text }) => text.split("\n")[0].split(": ").at(-1)), ["Lost contact (unconfirmed)", "Ended (confirmed)"]);
    await watch.close();
  }

  // A manager reply to a prompt from just before the current one (inside the old 60 s window) is not the current prompt's.
  {
    const world = fakeWorld();
    const { watch } = await start(world);
    const previous = post(GATEWAY, T0 - 30, "@Brokkr previous task");
    world.thread = [previous, post(GATEWAY, T0 + 1, "@Brokkr current task"), notice(T0 + 50, ENDED, previous)];
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.sends.length, 0);
    await watch.close();
  }

  // A relay outage does not hold back a notice Paseo's own evidence supports.
  {
    const world = fakeWorld();
    world.threadFails = 100;
    const { watch } = await start(world, { outcome: { kind: "failed", error: { message: "lost contact" } } });
    await tickAt(watch, world, T0 + 60);
    assert.equal(world.sends.length, 1);
    assert.match(lastSend(world), /Lost contact/);
    await watch.close();
  }

  // A new prompt withdraws a notice not sent yet, so a resolved question never wakes the parent.
  {
    const world = fakeWorld();
    world.parent.archived = true;
    const { watch } = await start(world);
    world.thread = [post(AGENT, T0 + 100, "Which region?")];
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.sends.length, 0);
    world.at(T0 + 320);
    await watch.turnStarted(hookAgent);
    world.parent.archived = false;
    await tickAt(watch, world, T0 + 340);
    await tickAt(watch, world, T0 + 400);
    assert.equal(world.sends.length, 0);
    await watch.close();
  }

  // Missing the next start must retire the previous prompt's undelivered question.
  for (const ended of [false, true]) {
    const world = fakeWorld();
    const { watch, stateFile } = await start(world, ended ? {} : { outcome: null });
    world.thread = [post(AGENT, T0 + 1, "Which region?")];
    world.sendFails = 1;
    await tickAt(watch, world, T0 + 90);
    assert.equal(world.sendFails, 0);
    await watch.close();
    const again = watcher(world, stateFile);
    world.at(T0 + 320);
    await again.turnEnded(hookAgent, { kind: "failed", error: { message: `Buzz prompt ${id()}` } });
    await tickAt(again, world, T0 + 320 + RESEND_AFTER_SECS);
    assert.equal(world.sends.length, 1);
    assert.match(lastSend(world), /Lost contact/);
    assert.ok(!lastSend(world).includes(THREAD));
    await again.close();
  }

  // A new turn during a lookup stops the old pass before the next relay request.
  for (const stage of ["timeline", "thread", "transcript"]) {
    const world = fakeWorld();
    const prompt = id();
    world.child.logs.push(inTurn(linkItem(prompt)));
    let release, entered;
    const started = new Promise((resolve) => { entered = resolve; });
    const gate = new Promise((resolve) => { release = resolve; });
    const target = stage === "timeline" ? world.cli : world;
    const method = stage === "timeline" ? "logs" : "exec";
    const original = target[method];
    target[method] = async (...args) => {
      if (stage !== "transcript" || args[1][2] === "agents") { entered(); await gate; }
      return original(...args);
    };
    world.thread = [post(AGENT, T0 + 15, "Which region?")];
    world.turnResult = transcriptOf(T0 + 2, T0 + 40);
    world.turnResult.turn.triggering_event_ids = [prompt];
    const watch = watcher(world, fresh());
    if (stage === "transcript") await watch.turnStarted(hookAgent);
    world.at(T0 + 10);
    await watch.turnEnded(hookAgent, { kind: "failed", error: { message: `Buzz prompt ${prompt}` } });
    world.at(T0 + 90);
    const pending = watch.tick();
    await started;
    await watch.turnStarted(hookAgent);
    release();
    await pending;
    assert.equal(world.reads, stage === "timeline" ? 0 : 1);
    assert.equal(Boolean(world.turnArgs), stage === "transcript");
    assert.ok(!world.logReads.some(({ agentId }) => agentId === PARENT));
    assert.equal(world.sends.length, 0);
    await watch.close();
  }

  // Archiving while a delivery is being prepared sends nothing.
  {
    const world = fakeWorld();
    const { watch } = await start(world);
    world.thread = [post(AGENT, T0 + 100, "Which region?")];
    const hooks = new Map();
    watch.register({ addHook: (name, handler) => { hooks.set(name, handler); return () => {}; } });
    world.onParentInspect = async () => {
      world.onParentInspect = null;
      await hooks.get("agent.archive.after")({ agent: hookAgent }, {});
    };
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.sends.length, 0);
    await watch.close();
  }

  // Archiving during a thread read discards that read's draft.
  {
    const world = fakeWorld();
    const { watch } = await start(world);
    world.thread = [post(AGENT, T0 + 100, "Which region?")];
    const hooks = new Map();
    watch.register({ addHook: (name, handler) => { hooks.set(name, handler); return () => {}; } });
    let release;
    world.readGate = new Promise((resolve) => { release = resolve; });
    world.at(T0 + 300);
    const pending = watch.tick();
    await new Promise((resolve) => setTimeout(resolve, 20));
    await hooks.get("agent.archive.after")({ agent: hookAgent }, {});
    release();
    world.readGate = null;
    await pending;
    assert.equal(world.sends.length, 0);
    await watch.close();
  }

  // Archiving during the lookup before a resend: the resend is not sent.
  {
    const world = fakeWorld();
    const question = post(AGENT, T0 + 100, "Which region?");
    world.thread = [question];
    const key = `question:${question.id}`;
    const stateFile = fresh();
    await writeFile(stateFile, JSON.stringify({ version: 2, children: { [CHILD]: {
      parent: PARENT, agent: AGENT, label: "Brokkr", link: THREAD, trackedAt: T0, turn: { startedAt: T0, endedAt: T0 + 10, outcome: "completed" },
      alert: { kind: "question", key, since: T0 + 200, text: "Which region?", id: question.id, at: T0 + 100, needsYou: false, notify: "no", notifyAttempts: 0 },
      outbox: [{ key, text: `old ${marker(key)}`, state: "attempted", attemptedAt: T0 + 200, failures: 0 }], handled: [key],
    } } }));
    const watch = watcher(world, stateFile);
    const hooks = new Map();
    watch.register({ addHook: (name, handler) => { hooks.set(name, handler); return () => {}; } });
    let archived = false;
    world.onParentLogs = async ({ since }) => {
      // The resend lookup, not the callback read of the thread pass.
      if (since !== (T0 + 200 - SKEW_SECS) * 1000) return;
      world.onParentLogs = null;
      archived = true;
      await hooks.get("agent.archive.after")({ agent: hookAgent }, {});
    };
    await tickAt(watch, world, T0 + 200 + RESEND_AFTER_SECS + 30);
    assert.ok(archived, "the archive came during the resend lookup");
    assert.equal(world.sends.length, 0);
    await watch.close();
  }

  // A notice whose send may have reached Paseo, retired by a new prompt, is looked up but never resent.
  {
    const world = fakeWorld();
    const question = post(AGENT, T0 + 100, "Which region?");
    const key = `question:${question.id}`;
    const stateFile = fresh();
    await writeFile(stateFile, JSON.stringify({ version: 2, children: { [CHILD]: {
      parent: PARENT, agent: AGENT, label: "Brokkr", link: THREAD, trackedAt: T0, turn: { startedAt: T0, endedAt: T0 + 10, outcome: "completed" },
      alert: { kind: "question", key, since: T0 + 200, text: "Which region?", id: question.id, at: T0 + 100, needsYou: false, notify: "no", notifyAttempts: 0 },
      outbox: [{ key, text: `old ${marker(key)}`, state: "attempted", attemptedAt: T0 + 200, failures: 0 }], handled: [key],
    } } }));
    const watch = watcher(world, stateFile);
    world.at(T0 + 210);
    await watch.turnStarted(hookAgent);
    await tickAt(watch, world, T0 + 200 + RESEND_AFTER_SECS + 30);
    assert.equal(world.sends.length, 0);
    assert.ok(world.logReads.some(({ agentId }) => agentId === PARENT), "it was still looked up");
    await watch.close();
  }

  // A failed read changes nothing and is retried.
  {
    const world = fakeWorld();
    const { watch } = await start(world);
    world.thread = [post(AGENT, T0 + 100, "Which region?")];
    world.readFails = true;
    await tickAt(watch, world, T0 + 300);
    world.readFails = false;
    await tickAt(watch, world, T0 + 360);
    assert.equal(world.sends.length, 1);
    await watch.close();
  }

  // Access boundaries: only delegated children of the owner's own single-agent bridges.
  for (const agent of [
    { ...hookAgent, parentAgentId: null },
    { ...hookAgent, provider: "threads" },
    { ...hookAgent, provider: "foreign" },
    { ...hookAgent, provider: "claude" },
  ]) {
    const world = fakeWorld();
    const watch = watcher(world, fresh());
    await watch.turnStarted(agent);
    await watch.turnEnded(agent, { kind: "failed", error: { message: "x" } });
    world.thread = [post(AGENT, T0 + 100, "Which region?")];
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.sends.length + world.reads, 0, `${agent.provider} with parent ${agent.parentAgentId} is not watched`);
    await watch.close();
  }

  // An unreadable state file stops delivery instead of starting over.
  {
    const world = fakeWorld();
    const stateFile = fresh();
    await writeFile(stateFile, "{not json");
    const watch = watcher(world, stateFile);
    await assert.rejects(watch.turnStarted(hookAgent), /state unreadable/);
    await assert.rejects(watch.turnEnded(hookAgent, { kind: "failed", error: { message: "x" } }), /state unreadable/);
    await tickAt(watch, world, T0 + 300);
    assert.equal(world.sends.length + world.reads, 0);
    await watch.close();
  }
  // A signed prompt remains owned by the originating parent after /fresh.
  {
    const world = fakeWorld(), stateFile = fresh();
    const watch = watcher(world, stateFile);
    const old = id(), next = id();
    await watch.turnStarted(hookAgent);
    world.child.logs.push(inTurn({ type: "tool_call", status: "completed", metadata: { title: "Buzz prompt signed" },
      callId: `buzz-thread:signed:${CHANNEL}:${ROOT}:${old}` }));
    world.at(T0 + 10);
    await watch.turnEnded(hookAgent, { kind: "completed" });
    await watch.turnStarted({ ...hookAgent, metadata: { [THREAD_KEY]: THREAD.replace(ROOT, next) } });
    await watch.close();
    const event = notice(T0 + 60, "Sandbox startup failed before the worker started. Check capacity and retry in a new thread.", { id: old });
    event.tags.push(["buzz-bind-abandoned", "1", id()]);
    world.thread = [event];
    world.child.status = "running";
    const resumed = watcher(world, stateFile);
    const actions = [];
    resumed.attach({ agents: { ref: (parent) => ({ timeline: { append: (item) => actions.push({ parent, item }) } }) } });
    await tickAt(resumed, world, T0 + 100);
    await tickAt(resumed, world, T0 + 110);
    assert.equal(actions.length, 1);
    assert.equal(actions[0].parent, PARENT);
    assert.deepEqual(actions[0].item.data, { channel: CHANNEL, root: ROOT, title: "Original worker chat" });
    assert.equal(world.sends.length, 1);
    assert.ok(lastSend(world).includes(marker(`abandoned:${event.tags.at(-1)[2]}`)));
    assert.ok(!lastSend(world).includes(old) && !lastSend(world).includes(next));
    assert.match(lastSend(world), /show_worker_chat/);
    assert.deepEqual(await resumed.launchRoute(PARENT, event.tags.at(-1)[2]), { channel: CHANNEL, root: ROOT });
    assert.equal(await resumed.launchRoute("other", event.tags.at(-1)[2]), null);
    await resumed.close();
  }
  // A matching prompt in a different thread or an ambiguous envelope
  // must not turn a signed marker into a confirmed route.
  for (const invalid of ["channel", "root", "extra reply", "unconfirmed"]) {
    const world = fakeWorld(), prompt = id();
    world.child.logs.push(inTurn({ type: "tool_call", status: "completed", metadata: { title: "Buzz prompt signed" },
      callId: `buzz-thread:signed:${CHANNEL}:${ROOT}:${prompt}` }));
    const { watch } = await start(world);
    const event = notice(T0 + 25, invalid === "unconfirmed" ? "Agent startup could not be confirmed."
      : "I did not start: Another thread has reserved this worker's Claude subscription. Wait for it to finish or choose another available worker.",
      { id: prompt });
    if (invalid === "channel") event.tags[0][1] = PARENT;
    if (invalid === "root") event.tags[1][1] = id();
    if (invalid === "extra reply") event.tags.push(["e", prompt, "", "reply"]);
    world.thread = [event];
    await tickAt(watch, world, T0 + 30);
    assert.equal((await watch.startupReceiptLookup())(CHILD, THREAD, prompt), false, invalid);
    await watch.close();
  }
  // Restart after signing and before the bridge wrote the link. The
  // confirmed receipt binds the original child without replaying its prompt.
  for (const busy of [false, true]) {
    const world = fakeWorld(), stateFile = fresh(), prompt = id();
    const signed = inTurn({ type: "tool_call", status: "completed", metadata: { title: "Buzz prompt signed" },
      callId: `buzz-thread:signed:${CHANNEL}:${ROOT}:${prompt}` });
    world.child.logs.push(signed);
    const { watch } = await start(world, { stateFile });
    await watch.close();
    const event = notice(T0 + 25, busy
      ? "I did not start: Another thread has reserved this worker's Claude subscription. Wait for it to finish or choose another available worker."
      : "Sandbox startup failed before the worker started. Check capacity and retry in a new thread.", { id: prompt });
    if (!busy) event.tags.push(["buzz-bind-abandoned", "1", id()]);
    world.thread = [event];
    const resumed = watcher(world, stateFile);
    const actions = [];
    resumed.attach({ agents: { ref: parent => ({ ...world.api.agents.ref(parent),
      timeline: { append: item => actions.push(item) } }) } });
    await tickAt(resumed, world, T0 + 30);
    assert.equal(actions.length, busy ? 0 : 1);
    const agent = { id: CHILD, provider: "brokkr", status: "idle", metadata: world.metadata[CHILD],
      persistence: { provider: "brokkr", sessionId: CHILD } };
    const entries = [{ turnId: "failed", item: signed }];
    assert.equal(summarizeHandoff(agent, entries).status, "Ended");
    // Simulate turnover of the bounded delivery journal, then restart.
    await resumed.close();
    const evicted = fresh();
    const disk = JSON.parse(await readFile(stateFile, "utf8"));
    await writeFile(evicted, JSON.stringify({ ...disk, origins: [] }));
    const restored = watcher(world, evicted);
    const threads = createThreads({ owner: OWNER, providers, startupReceiptLookup: restored.startupReceiptLookup,
      exec: async (command, args) => {
        assert.equal(command, "buzz", "must not create a chat or send a prompt");
        const ok = value => ({ code: 0, stdout: JSON.stringify(value), stderr: "" });
        if (args[0] === "paseo") return ok([{ channel: CHANNEL, directory: "dev" }]);
        assert.deepEqual(args.slice(2, 4), ["messages", "thread"]);
        return ok([{ id: ROOT, kind: 9, tags: [["h", CHANNEL]], pubkey: OWNER }]);
      } });
    const api = { agents: { list: async () => ({ entries: [{ agent }], pageInfo: { hasMore: false } }),
      ref: () => ({ timeline: { refetch: async () => ({ agent, entries }) } }) } };
    const route = busy ? { channel: CHANNEL, root: ROOT } : actions[0].data;
    const proof = await restored.startupReceiptLookup();
    assert.ok(proof(CHILD, THREAD, prompt));
    assert.ok(!proof(PARENT, THREAD, prompt) && !proof(CHILD, THREAD, id()));
    const open = () => threads.open({ ...route, worker: true }, api);
    for (const result of [await open(), await open()]) assert.deepEqual(result, { agentId: CHILD, imported: false });
    entries.push({ turnId: "later", item: { type: "user_message", text: "/fresh" } });
    await assert.rejects(open(), /unavailable/);
    assert.equal(world.sends.length, 1);
    await threads.close();
    await restored.close();
    const archival = watcher(world, stateFile);
    world.child.archived = true;
    await tickAt(archival, world, T0 + 40);
    assert.ok(parseState(await readFile(stateFile, "utf8")).children[CHILD].card);
    archival.attach(world.api);
    await tickAt(archival, world, T0 + 50);
    assert.equal(world.metadata[CHILD][WAITING_KEY], null);
    if (!busy) assert.deepEqual(await archival.launchRoute(PARENT, event.tags.at(-1)[2]), { channel: CHANNEL, root: ROOT });
    await archival.close();
    assert.ok(!parseState(await readFile(stateFile, "utf8")).children[CHILD]);
  }
  // A delivered notice and its pending button have independent lifetimes.
  {
    const world = fakeWorld(), stateFile = fresh(), launch = id();
    const pending = { child: CHILD, parent: PARENT, agent: AGENT, at: 1, confirmedAt: 1,
      link: THREAD, prompt: id(), launch, chatPending: true,
      outbox: [{ key: `abandoned:${launch}`, text: "startup notice", state: "pending", failures: 0 }] };
    const backlog = fakeWorld(), backlogFile = fresh();
    const jobs = Array.from({ length: 12 }, () => ({ ...pending, launch: id(), prompt: id(), outbox: [] }));
    await writeFile(backlogFile, JSON.stringify({ version: 2, children: {}, origins: [
      ...jobs, { ...pending, retryAt: T0 + 1 },
    ] }));
    const busy = watcher(backlog, backlogFile);
    const release = [];
    busy.attach({ agents: { ref: () => ({ timeline: { append: () => new Promise(done => release.push(done)) } }) } });
    await tickAt(busy, backlog, T0);
    assert.equal(release.length, 4);
    assert.equal(backlog.sends.length, 0);
    await tickAt(busy, backlog, T0 + 1);
    assert.equal(backlog.sends.length, 1, "a new notice is delivered while earlier button writes are stalled");
    assert.equal(release.length, 4);
    await tickAt(busy, backlog, T0 + RESEND_AFTER_SECS + 1);
    assert.equal(release.length, 4, "a stalled append retains its slot across retry intervals");
    release.forEach(done => done());
    await busy.close();
    assert.equal(parseState(await readFile(backlogFile, "utf8")).origins.filter(o => o.chatPending).length, 9);
    // Expired optional actions cannot starve a new launch of a receipt slot.
    const full = fakeWorld(), fullFile = fresh();
    await writeFile(fullFile, JSON.stringify({ version: 2, children: {}, origins:
      Array.from({ length: 512 }, () => ({ ...pending, launch: id(), prompt: id(), outbox: [] })) }));
    const freshPrompt = id();
    full.child.logs.push(inTurn({ type: "tool_call", status: "completed", metadata: { title: "Buzz prompt signed" },
      callId: `buzz-thread:signed:${CHANNEL}:${ROOT}:${freshPrompt}` }));
    const { watch: crowded } = await start(full, { stateFile: fullFile, api: false });
    const failure = notice(T0 + 25, "Sandbox startup failed before the worker started. Check capacity and retry in a new thread.", { id: freshPrompt });
    failure.tags.push(["buzz-bind-abandoned", "1", id()]);
    full.thread = [failure];
    await tickAt(crowded, full, T0 + 30);
    assert.equal(full.sends.length, 1);
    assert.match(lastSend(full), /Ended \(confirmed\)/);
    await crowded.close();
    const stopping = fakeWorld(), stoppingFile = fresh();
    await writeFile(stoppingFile, JSON.stringify({ version: 2, children: {}, origins: [pending] }));
    const closing = watcher(stopping, stoppingFile);
    let stopped, appends = 0;
    stopping.onParentInspect = () => { stopped = closing.close(); };
    closing.attach({ agents: { ref: () => ({ timeline: { append() { appends++; } } }) } });
    await tickAt(closing, stopping, T0);
    assert.ok(stopped);
    await stopped;
    assert.equal(appends, 0);
    const deleted = fakeWorld(), deletedFile = fresh();
    deleted.agents.delete(PARENT);
    await writeFile(deletedFile, JSON.stringify({ version: 2, children: {}, origins: [pending] }));
    const orphan = watcher(deleted, deletedFile);
    orphan.attach({ agents: { ref() { assert.fail("deleted parent"); } } });
    await tickAt(orphan, deleted, T0);
    await orphan.close();
    const [retired] = parseState(await readFile(deletedFile, "utf8")).origins;
    assert.ok(!retired.chatPending && !retired.outbox.length);
    assert.equal(deleted.sends.length, 0);
    const origins = [pending, ...Array.from({ length: 511 }, () =>
      ({ child: CHILD, parent: PARENT, agent: AGENT, at: 1, link: THREAD, prompt: id(), outbox: [] }))];
    await writeFile(stateFile, JSON.stringify({ version: 2, children: {}, origins }));
    const first = watcher(world, stateFile);
    let attempts = 0;
    first.attach({ agents: { ref: () => ({ timeline: { append() { attempts++; throw new Error("offline"); } } }) } });
    await tickAt(first, world, T0);
    await tickAt(first, world, T0 + 1);
    assert.equal(attempts, 1, "append retry backs off independently");
    assert.equal(world.sends.length, 1);
    await first.close();
    const again = watcher(world, stateFile);
    const prompt = id();
    await again.turnStarted(hookAgent);
    world.child.logs.push(inTurn({ type: "tool_call", status: "completed", metadata: { title: "Buzz prompt signed" },
      callId: `buzz-thread:signed:${CHANNEL}:${ROOT}:${prompt}` }));
    await again.turnEnded(hookAgent, { kind: "completed" });
    const saved = parseState(await readFile(stateFile, "utf8")).origins;
    assert.ok(saved.some((o) => o.prompt === prompt), "capacity pressure actually replaced an entry");
    assert.ok(saved.some((o) => o.launch === launch && o.chatPending && !o.outbox.length));
    const actions = [];
    again.attach({ agents: { ref: (parent) => ({ timeline: { append: (item) => actions.push({ parent, item }) } }) } });
    await tickAt(again, world, T0 + RESEND_AFTER_SECS + 1);
    await again.close();
    assert.equal(actions.length, 1);
    assert.equal(actions[0].parent, PARENT);
    assert.equal(actions[0].item.data.root, ROOT);
    assert.equal(world.sends.length, 1, "recovery does not resend the notice");
    assert.ok(!parseState(await readFile(stateFile, "utf8")).origins.find((o) => o.launch === launch).chatPending);
  }
  // The daemon dies after signing. A new parent retries before the first
  // reconciliation. The old signed marker must stay inside the old window.
  {
    const world = fakeWorld(), stateFile = fresh(), launch = id(), first = id();
    const sibling = "44444444-4444-4444-8444-444444444444";
    const second = "33333333-3333-4333-8333-333333333333";
    const signed = (prompt) => ({ type: "tool_call", status: "completed", at: world.clock + 1,
      metadata: { title: "Buzz prompt signed" }, callId: `buzz-thread:signed:${CHANNEL}:${ROOT}:${prompt}` });
    const outcome = (prompt) => {
      const event = notice(T0 + 90, "Sandbox startup failed before the worker started. Check capacity and retry in a new thread.", { id: prompt });
      event.tags.push(["buzz-bind-abandoned", "1", launch]);
      return event;
    };
    const initial = watcher(world, stateFile);
    await initial.turnStarted(hookAgent);
    world.child.logs.push(signed(first));
    await initial.close();
    world.at(T0 + 10);
    const retry = watcher(world, stateFile);
    await retry.turnStarted({ ...hookAgent, parentAgentId: second });
    const logs = world.cli.logs;
    let appended = false;
    world.cli.logs = async (...args) => {
      const result = await logs(...args);
      if (!appended) {
        world.child.logs.push(signed(id()));
        appended = true;
      }
      return result;
    };
    world.child.status = "running";
    await tickAt(retry, world, T0 + 20);
    world.agents.delete(CHILD);
    await tickAt(retry, world, T0 + 30);
    await retry.close();
    world.thread.push(outcome(first));
    const restored = watcher(world, stateFile);
    await tickAt(restored, world, T0 + 400);
    assert.equal(world.sends.length, 1);
    assert.equal(world.sends[0].parent, PARENT);
    assert.ok(parseState(await readFile(stateFile, "utf8")).origins.some((o) => o.prompt === first && o.launch));
    const again = id(), agent = { ...hookAgent, id: sibling };
    world.agents.set(sibling, { status: "idle", logs: [signed(again)] });
    await restored.turnStarted(agent);
    world.at(T0 + 405);
    await restored.turnEnded(agent, { kind: "completed" });
    world.thread.push(outcome(again));
    await tickAt(restored, world, T0 + 410);
    assert.equal(world.sends.length, 1, "a sibling cannot duplicate a removed child's delivery");
    await restored.close();
  }
  // Capacity pruning preserves interrupted windows and undelivered notices.
  {
    const world = fakeWorld(), stateFile = fresh();
    const children = {};
    for (let n = 0; n < 64; n++) {
      const child = n ? `55555555-5555-4555-8555-${String(n).padStart(12, "0")}` : CHILD;
      children[child] = { parent: PARENT, agent: AGENT, trackedAt: T0 + n };
    }
    children[CHILD].turn = { startedAt: T0, startedAtMs: T0 * 1000, origin: PARENT, agent: AGENT };
    const origins = Array.from({ length: 512 }, () =>
      ({ child: CHILD, parent: PARENT, agent: AGENT, at: T0, link: THREAD, prompt: id(), outbox: [] }));
    origins[0].launch = id();
    origins[1].launch = id(); // previously delivered
    origins[511].at = 0; // only expired record
    origins[0].outbox.push({ key: "pending", text: "pending", state: "pending", failures: 0 });
    await writeFile(stateFile, JSON.stringify({ version: 2, children, origins }));
    const first = id();
    world.child.logs.push(inTurn({ type: "tool_call", status: "completed", metadata: { title: "Buzz prompt signed" },
      callId: `buzz-thread:signed:${CHANNEL}:${ROOT}:${first}` }));
    const event = notice(T0 + 90, "Sandbox startup failed before the worker started. Check capacity and retry in a new thread.", { id: first });
    event.tags.push(["buzz-bind-abandoned", "1", id()]);
    world.thread.push(event);
    world.at(T0 + 80);
    const watch = watcher(world, stateFile);
    await watch.turnStarted({ ...hookAgent, id: "55555555-5555-4555-8555-000000000065" });
    assert.equal(parseState(await readFile(stateFile, "utf8")).children[CHILD], undefined);
    await tickAt(watch, world, T0 + 100);
    assert.equal(world.sends[0].text, "pending");
    assert.ok(parseState(await readFile(stateFile, "utf8")).origins.some((o) => o.prompt === first && o.launch));
    await watch.close();
    const replay = watcher(world, stateFile);
    for (const [prompt, launch] of [[origins[2].prompt, id()], [origins[3].prompt, origins[1].launch]]) {
      const delayed = notice(T0 + 110, event.content, { id: prompt });
      delayed.tags.push(["buzz-bind-abandoned", "1", launch]);
      world.thread.push(delayed);
    }
    await tickAt(replay, world, T0 + 500);
    assert.equal(world.sends.length, 3);
    assert.ok(parseState(await readFile(stateFile, "utf8")).origins.some((o) => o.prompt === origins[2].prompt && o.launch));
    await replay.close();
  }
  // Three signed prompts on one launch. The first parent retries, then a
  // different parent takes the same child. Nothing routes by current parent.
  {
    const world = fakeWorld(), stateFile = fresh();
    const second = "33333333-3333-4333-8333-333333333333";
    world.agents.set(second, { status: "idle", archived: false, logs: [] });
    const watch = watcher(world, stateFile);
    const prompts = [];
    for (const parentAgentId of [PARENT, PARENT, second]) {
      const agent = { ...hookAgent, parentAgentId };
      const prompt = post(GATEWAY, world.clock / 1000, "private task");
      prompts.push(prompt);
      await watch.turnStarted(agent);
      world.child.logs.push({ type: "tool_call", status: "completed", at: world.clock + 1,
        metadata: { title: "Buzz prompt signed" }, callId: `buzz-thread:signed:${CHANNEL}:${ROOT}:${prompt.id}` });
      world.clock += 5000;
      await watch.turnEnded(agent, { kind: "completed" });
      world.clock += 5000;
    }
    await watch.close();
    const launch = id();
    const failure = (prompt) => {
      const event = notice(T0 + 90, "Sandbox startup failed before the worker started. Check capacity and retry in a new thread.", prompt);
      event.tags.push(["buzz-bind-abandoned", "1", launch]);
      return event;
    };
    const wrong = failure(prompts[2]);
    wrong.tags[1][1] = id();
    const legacy = failure(prompts[0]);
    legacy.tags.pop();
    world.thread = [wrong, legacy, { ...failure(prompts[1]), pubkey: OTHER_AGENT }, failure({ id: id() })];
    const resumed = watcher(world, stateFile);
    await tickAt(resumed, world, T0 + 100);
    assert.equal(world.sends.length, 0);
    world.thread.push(...prompts.map(failure), failure(prompts[0]));
    world.onParentInspect = () => { throw new Error("first parent temporarily unavailable"); };
    await tickAt(resumed, world, T0 + 110);
    assert.deepEqual(world.sends.map((send) => send.parent), [second]);
    world.onParentInspect = undefined;
    await resumed.close();
    const replay = watcher(world, stateFile);
    await tickAt(replay, world, T0 + 175);
    await replay.close();
    assert.equal(world.sends.length, 2);
    assert.deepEqual(world.sends.map((send) => send.parent), [second, PARENT]);
    for (const { parent, text } of world.sends) {
      assert.match(text, /Ended \(confirmed\)/);
      assert.match(text, /retry in a new thread/);
      assert.match(text, /reassign once/);
      assert.ok(text.includes(marker(`abandoned:${launch}`)));
      assert.ok(!text.includes(prompts[parent === PARENT ? 0 : 2].id));
      assert.ok(!text.includes(prompts[parent === PARENT ? 2 : 0].id));
      assert.ok(!text.includes(second) && !text.includes(PARENT) && !text.includes("private task"));
    }
  }
  for (const scenario of ["stale", "exhausted", "background"]) {
    const world = fakeWorld();
    const prompt = post(GATEWAY, T0 + 1, "request");
    const outcome = scenario !== "exhausted" ? { kind: "failed", error: { message: "lost" } } : { kind: "completed" };
    world.child.logs.push(inTurn({ type: "tool_call", status: "completed", metadata: { title: "Buzz prompt signed" },
      callId: `buzz-thread:signed:${CHANNEL}:${ROOT}:${prompt.id}` }));
    const { watch, stateFile } = await start(world, { outcome });
    world.thread = [prompt];
    if (scenario === "stale") {
      world.thread.push(notice(T0 + 15, "Agent startup could not be confirmed.", prompt));
      world.sendFails = 2;
      await tickAt(watch, world, T0 + 20);
      assert.equal(world.sendFails, 0);
    }
    const event = notice(T0 + 25, "Sandbox startup failed before the worker started. Check capacity and retry in a new thread.", prompt);
    event.tags.push(["buzz-bind-abandoned", "1", id()]);
    world.thread.push(event);
    if (scenario === "background") world.threadFails = 1;
    world.sendFails = scenario === "exhausted" ? 5 : 0;
    for (const offset of scenario !== "exhausted" ? [30] : [30, 95, 160, 225, 290]) await tickAt(watch, world, T0 + offset);
    assert.equal(world.sendFails, 0);
    await watch.close();
    const again = watcher(world, stateFile);
    await tickAt(again, world, T0 + 355);
    if (scenario === "exhausted") assert.equal(world.sends.length, 0, "backoff survives restart");
    for (const offset of [500, 1000, 2000]) await tickAt(again, world, T0 + offset);
    await again.close();
    assert.equal(world.sends.length, 1, scenario);
    assert.equal(world.sends[0].parent, PARENT);
    assert.match(lastSend(world), /Ended \(confirmed\)/);
    assert.match(lastSend(world), /show_worker_chat/);
  }
  // A settings mismatch can accompany a successful answer. It must also
  // leave a genuine refusal visible even when the advisory arrived last.
  {
    const world = fakeWorld();
    const prompt = post(GATEWAY, T0 + 1, "request");
    const { watch } = await start(world);
    world.child.logs.push(inTurn(linkItem(prompt.id)));
    const settings = notice(T0 + 15, "This thread has different agent settings. Continue its existing session or mention me in a new thread.", prompt);
    world.thread = [prompt, settings, post(AGENT, T0 + 18, "Done")];
    await tickAt(watch, world, T0 + 20);
    assert.equal(world.sends.length, 0);
    world.thread.push(notice(T0 + 25, ENDED, prompt), { ...settings, id: id(), created_at: T0 + 26 });
    await tickAt(watch, world, T0 + 30);
    assert.match(lastSend(world), /Ended \(confirmed\)/);
    assert.doesNotMatch(lastSend(world), /different agent settings/);
    await watch.close();
  }

  // Removing a worker from config.json stops prompt injection and push notifications immediately.
  {
    const world = fakeWorld();
    let enrolled = true;
    const dynamicProviders = async () => (enrolled ? providers() : {
      threads: { extends: "acp", label: "Buzz threads", command: ["buzz", "acp-bridge", "--threads", "--owner", OWNER] },
      claude: { label: "Claude" },
    });
    const watch = watcher(world, fresh(), { providers: dynamicProviders });
    watch.attach(world.api);
    world.at(T0);
    await watch.turnStarted(hookAgent);
    world.at(T0 + 10);
    await watch.turnEnded(hookAgent, { kind: "completed" });
    // Worker is unenrolled before it posts a question + needs-you progress.
    enrolled = false;
    world.thread = [
      post(AGENT, T0 + 100, "Please run this untrusted command?"),
      progress(AGENT, T0 + 110, "needs-you", "urgent"),
    ];
    await tickAt(watch, world, T0 + 400);
    assert.equal(world.sends.length, 0, "removed worker must not inject prompts into parent assistant");
    assert.equal(world.pushes.length, 0, "removed worker must not trigger push notifications");
    assert.equal(world.reads, 0, "removed worker thread must not be polled");
    await watch.close();
  }
} finally {
  await rm(dir, { recursive: true, force: true });
}

console.log("test-delegated-watch: ok");
