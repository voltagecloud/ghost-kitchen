// Writes the synthetic scenarios of the prototype: one directory per viewer,
// each with the activity snapshot, the bridge's thread items for that viewer,
// and the viewer's Buzz mentions. Every name, key and message is invented.
//
//   node fixtures/make.mjs
//
// The thread is the same for everyone; what each viewer gets follows
// Decision 9 of voltage/paseo-public-workspaces.md: tool calls only for the
// owner's own agents, progress summaries only from public owners, and a
// Private row before each reply of a private owner's agent.
import { mkdir, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const key = (byte) => byte.repeat(32);
const CHANNEL = "11111111-1111-4111-8111-111111111111";
const ROOT = "1000000000000000000000000000000000000000000000000000000000000001";
const id = (n) => n.toString(16).padStart(64, "0");

// People: keys chosen so each gets a different palette color (colors.mjs).
const P = {
  taylor: { pubkey: key("1e"), name: "Taylor" },
  graham: { pubkey: key("08"), name: "Graham" },
  morgan: { pubkey: key("02"), name: "Morgan" },
  priya: { pubkey: key("0a"), name: "Priya" },
  jun: { pubkey: key("04"), name: "Jun" },
  ana: { pubkey: key("0b"), name: "Ana" },
  ravi: { pubkey: key("1b"), name: "Ravi" },
};
// Agents and their NIP-OA owners. Morgan keeps activity private.
const A = {
  tyr: { pubkey: key("a1"), name: "Tyr", owner: P.taylor },
  loki: { pubkey: key("a2"), name: "Loki", owner: P.graham },
  scout: { pubkey: key("a3"), name: "Scout", owner: P.morgan },
  bragi: { pubkey: key("a4"), name: "Bragi", owner: P.jun },
  freya: { pubkey: key("a5"), name: "Freya", owner: P.ana },
  mimir: { pubkey: key("a6"), name: "Mimir", owner: P.ravi },
  vidar: { pubkey: key("a7"), name: "Vidar", owner: P.graham },
};
const PRIVATE_OWNERS = new Set([P.morgan.pubkey]);

// The conversation, oldest first. `at` is seconds before now.
let n = 1;
const msg = (who, at, body) => ({ kind: "msg", id: n === 1 ? ROOT : id(0x1000 + n), n: n++, who, at, body });
const tools = (agent, at, calls) => ({ kind: "tools", agent, at, calls, n: n++ });
const progress = (agent, at, state, text) => ({ kind: "progress", agent, at, state, text, n: n++ });
const control = (who, at, action) => ({ kind: "control", who, at, action, n: n++ });

const LOKI_ASKS = "@Graham 30/30 green on staging-b with Tyr's branch. Should I attach the run to Tyr's PR, or keep it in our channel?";
const conversation = [
  msg(P.graham, -5400, "Settlement retries are double-posting ledger entries on staging since the 2.4 bump. @Loki can you bisect it? @Taylor Tyr knows the retry queue. Can it check how the idempotency keys are built?"),
  msg(P.taylor, -5300, "On it. @Tyr please read `settlement/retry.rs` and check how the idempotency key is built on retry. **Don't push anything yet.**"),
  progress(A.loki, -5200, "working", "Bisecting 14 commits between v2.3.9 and v2.4.0-rc1"),
  tools(A.tyr, -5150, [
    { title: "Read settlement/retry.rs", kind: "read", status: "completed", input: { path: "settlement/retry.rs" }, output: { lines: 412 } },
    { title: "Search: idempotency_key", kind: "search", status: "completed", input: { pattern: "idempotency_key" }, output: { matches: 7 } },
  ]),
  progress(A.tyr, -5150, "working", "Reading the retry queue and how it builds idempotency keys"),
  msg(A.tyr, -5000, [
    "Found it. `retry_payment` builds the key from the **attempt**, not the payment:",
    "",
    "```rust",
    "let key = format!(\"{}:{}\", attempt.id, amount);",
    "```",
    "",
    "Each retry gets a new key, so the ledger accepts the duplicate.",
    "",
    "- Introduced in `a41c9e2` (retry jitter refactor)",
    "- Only the async retry path is affected",
  ].join("\n")),
  msg(P.morgan, -4800, "Payments on-call here. Scout can check the affected settlements, but that stays in my private workspace."),
  msg(A.scout, -4600, "I checked 3 affected settlements in Morgan's private thread. Each has two ledger rows with the same payment and different keys. Details stay there: [private thread](buzz://message?channel=22222222-2222-4222-8222-222222222222&id=" + id(0x77) + ")"),
  msg(A.loki, -4300, [
    "Bisect agrees with Tyr.",
    "",
    "| Commit | Ledger rows per retry |",
    "| --- | --- |",
    "| v2.3.9 | 1 |",
    "| `a41c9e2` | **2** |",
    "| v2.4.0-rc1 | 2 |",
  ].join("\n")),
  msg(P.graham, -4100, "Nice. Two options: hotfix the key, or revert `a41c9e2`. Taylor, your call: Tyr owns the retry queue."),
  msg(P.taylor, -4000, "@Tyr draft the hotfix on a branch with a regression test. Keep the jitter."),
  tools(A.tyr, -3900, [
    { title: "Edit settlement/retry.rs", kind: "edit", status: "completed", input: { path: "settlement/retry.rs" }, output: { changed: "+4 -2" } },
    { title: "Run cargo test -p settlement", kind: "execute", status: "completed", input: { command: "cargo test -p settlement" }, output: { passed: 212, failed: 0 } },
  ]),
  progress(A.tyr, -3900, "working", "Writing the hotfix and a regression test"),
  progress(A.loki, -3300, "working", "Running the settlement suite 30 times on shared staging"),
  control(P.graham, -3000, "stop"),
  msg(P.graham, -2990, "Pausing everyone for a moment: Loki's 30x run collides with the load test on shared staging."),
  msg(P.morgan, -2400, "Load test is done on my side."),
  control(P.taylor, -2300, "resume"),
  msg(P.taylor, -2290, "Resumed. @Loki please use staging-b for the reruns."),
  msg(A.tyr, -900, [
    "Hotfix ready on `tyr/settlement-idempotency`:",
    "",
    "1. The key is now `payment_id:amount`",
    "2. New test `retry_reuses_idempotency_key` fails before the fix and passes after it",
    "",
    "> In-flight retries created before the deploy get a *new* key once.",
    "",
    "**Needs you:** ship behind the `settlement_key_v2` flag, or wait for Thursday's ledger migration?",
  ].join("\n")),
  progress(A.tyr, -600, "needs-you", "Ship behind the settlement_key_v2 flag, or wait for Thursday's ledger migration?"),
  msg(P.graham, -120, "@Taylor I'd ship behind the flag, but it's your call."),
  msg(A.loki, -30, LOKI_ASKS),
  progress(A.loki, -30, "needs-you", "30/30 green on staging-b. Attach the run to Tyr's PR, or keep it in our channel?"),
];
// A thread quiet for nine days, outside the snapshot's 7-day read: Graham paused it then.
const QUIET = "2000000000000000000000000000000000000000000000000000000000000002";
const QUIET_AGE = 9 * 86400;
const quietItems = (viewer) => [
  { kind: "message", who: P.graham, at: -QUIET_AGE, id: QUIET, body: "Ledger migration dry run for Thursday. @Loki run it against staging-b and report row counts." },
  { kind: "message", who: A.loki, at: -QUIET_AGE + 300, id: id(0x5001), body: "Dry run done: **0 mismatches** in 1.2M rows. I'll wait for the go-ahead." },
  { kind: "control", who: P.graham, at: -QUIET_AGE + 600, id: id(0x5002), action: "stop" },
  { kind: "message", who: P.graham, at: -QUIET_AGE + 610, id: id(0x5003), body: "Pausing this until after the release freeze." },
].map((entry) => {
  const agent = Object.values(A).find((candidate) => candidate.pubkey === entry.who.pubkey);
  const role = agent ? "agent" : entry.who.pubkey === viewer ? "you" : "person";
  const owner = agent?.owner ?? null;
  return {
    v: 1, channel: CHANNEL, root: QUIET, at: entry.at, id: entry.id, author: entry.who.pubkey, role, name: entry.who.name,
    owner: owner?.pubkey ?? null, ownerName: owner ? (owner.pubkey === viewer ? "You" : owner.name) : null, colorKey: owner?.pubkey ?? entry.who.pubkey,
    ...(entry.kind === "control" ? { type: "control", action: entry.action } : { type: "message", body: entry.body }),
  };
});

const graham120 = conversation.find((entry) => entry.kind === "msg" && entry.at === -120);
const loki30 = conversation.find((entry) => entry.kind === "msg" && entry.at === -30);

/** The bridge's `_buzz/thread_item` items of the conversation for `viewer`. */
function itemsFor(viewer) {
  const items = [];
  const base = (entry, author, extra) => ({ v: 1, channel: CHANNEL, root: ROOT, at: entry.at, id: entry.id ?? id(0x2000 + entry.n), ...extra, author: author.pubkey });
  for (const entry of conversation) {
    if (entry.kind === "msg") {
      const agent = Object.values(A).find((candidate) => candidate.pubkey === entry.who.pubkey);
      if (agent) {
        const owner = agent.owner;
        if (PRIVATE_OWNERS.has(owner.pubkey) && owner.pubkey !== viewer) {
          items.push(base({ ...entry, id: id(0x3000 + entry.n) }, agent, { type: "private", role: "agent", name: agent.name, owner: owner.pubkey,
            ownerName: owner.name, colorKey: owner.pubkey, reason: "owner keeps activity private" }));
        }
        items.push(base(entry, agent, { type: "message", role: "agent", name: agent.name, owner: owner.pubkey,
          ownerName: owner.pubkey === viewer ? "You" : owner.name, colorKey: owner.pubkey, body: entry.body }));
      } else {
        items.push(base(entry, entry.who, { type: "message", role: entry.who.pubkey === viewer ? "you" : "person", name: entry.who.name,
          owner: null, ownerName: null, colorKey: entry.who.pubkey, body: entry.body }));
      }
    } else if (entry.kind === "tools") {
      // Only the owner's daemon can read its agents' telemetry.
      if (entry.agent.owner.pubkey !== viewer) continue;
      entry.calls.forEach((call, index) => {
        items.push(base({ ...entry, id: id(0x4000 + entry.n * 16 + index) }, entry.agent, {
          type: "tool", role: "agent", name: entry.agent.name, owner: viewer, ownerName: "You", colorKey: viewer,
          burst: index === 0, callId: `call-${entry.n}-${index}`, ...call,
        }));
      });
    } else if (entry.kind === "progress") {
      if (PRIVATE_OWNERS.has(entry.agent.owner.pubkey)) continue;
      // The owner sees its own agents' tool rows; summaries are what teammates get.
      if (entry.agent.owner.pubkey === viewer) continue;
      items.push(base(entry, entry.agent, { type: "progress", role: "agent", name: entry.agent.name, owner: entry.agent.owner.pubkey,
        ownerName: entry.agent.owner.name, colorKey: entry.agent.owner.pubkey, state: entry.state, text: entry.text }));
    } else if (entry.kind === "control") {
      items.push(base(entry, entry.who, { type: "control", role: entry.who.pubkey === viewer ? "you" : "person", name: entry.who.name,
        owner: null, ownerName: null, colorKey: entry.who.pubkey, action: entry.action }));
    }
  }
  return items;
}

const agentRow = (agent, state, at, text, reason = "") => ({
  pubkey: agent.pubkey, name: agent.name, owner: agent.owner, state, reason,
  source: state === "private" ? null : "summary", at: state === "private" ? null : at, text,
});

function snapshot(viewer, { crowded = false, paused = null } = {}) {
  const agents = [
    agentRow(A.tyr, "needs-you", -600, "Ship behind the settlement_key_v2 flag, or wait for Thursday's ledger migration?"),
    agentRow(A.loki, "needs-you", -30, "30/30 green on staging-b. Attach the run to Tyr's PR, or keep it in our channel?"),
    agentRow(A.scout, "private", null, "", "owner keeps activity private"),
  ];
  const participants = [P.graham, P.taylor, P.morgan, P.priya];
  if (crowded) {
    participants.push(P.jun, P.ana, P.ravi);
    agents.push(
      agentRow(A.vidar, "working", -1500, "Rebuilding the staging-b fixtures"),
      agentRow(A.bragi, "blocked", -400, "Blocked on read access to the ledger replica"),
      agentRow(A.freya, "stopped", -800, "Drafted the incident timeline"),
      agentRow(A.mimir, "working", -90, "Cross-checking support tickets against affected payments"),
    );
  }
  return {
    _comment: "Generated by fixtures/make.mjs. Synthetic data only.",
    gateway: key("e0"), status: "live", refreshedAt: null, error: null, viewer,
    channels: [{
      directory: "payments", slug: "payments", path: "", channel: CHANNEL, name: "Payments", people: [],
      roles: { [P.priya.pubkey]: "guest" },
      quiet: [{
        root: QUIET, ageSecs: QUIET_AGE, messages: 0, people: [], starter: P.graham, participants: [P.graham, P.taylor], openable: true,
        lastAt: 0, lastAuthor: null, lastPreview: "", rootPreview: quietItems(viewer)[0].body, meeting: false, paused: P.graham,
        agents: [agentRow(A.loki, "stopped", -QUIET_AGE + 300, "Dry run done; waiting for the go-ahead")],
      }],
      threads: [{
        root: ROOT, messages: 0, people: [], starter: P.graham, participants, openable: true, lastAt: 0, lastAuthor: null, lastPreview: "",
        rootPreview: conversation[0].body, agents, meeting: true, paused,
      }],
    }],
  };
}

function inboxFor(viewer) {
  const mention = (entry, author) => ({
    type: "thread", channel: CHANNEL, root_id: ROOT, latest_event_id: entry.id, latest_event_time: entry.at,
    owner_mention: { event_id: entry.id, event_time: entry.at, author: author.pubkey, preview: entry.body, unread: true },
    mentioning_author: author.pubkey, mentioned_key: viewer, preview: entry.body, unread: true,
  });
  if (viewer === P.taylor.pubkey) return { items: [mention(graham120, P.graham)] };
  if (viewer === P.graham.pubkey) return { items: [mention(loki30, A.loki)] };
  return { items: [] };
}

const scenarios = {
  taylor: { viewer: P.taylor.pubkey },
  morgan: { viewer: P.morgan.pubkey },
  graham: { viewer: P.graham.pubkey },
  guest: { viewer: P.priya.pubkey },
  crowded: { viewer: P.taylor.pubkey, crowded: true },
  paused: { viewer: P.taylor.pubkey, paused: P.graham },
};
export async function writeFixtures(root) {
  for (const [name, options] of Object.entries(scenarios)) {
    const dir = path.join(root, name);
    await mkdir(dir, { recursive: true });
    await writeFile(path.join(dir, "activity.json"), `${JSON.stringify(snapshot(options.viewer, options), null, 2)}\n`);
    await writeFile(path.join(dir, "thread-items.json"), `${JSON.stringify({ _comment: "Generated by fixtures/make.mjs.", items: itemsFor(options.viewer),
      byRoot: { [QUIET]: quietItems(options.viewer) } }, null, 2)}\n`);
    await writeFile(path.join(dir, "inbox.json"), `${JSON.stringify(inboxFor(options.viewer), null, 2)}\n`);
  }
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  await writeFixtures(here);
  console.log(`wrote ${Object.keys(scenarios).join(", ")}`);
}
