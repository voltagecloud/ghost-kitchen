import assert from "node:assert/strict";
import { mkdtemp, readFile, readdir, rm, stat, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { after, test } from "node:test";

// The New workspace section and its server, bundled with real React, Zod and
// the plugin SDK. Paseo's host UI components are named placeholders, so the
// hook-free view returns an element tree this test inspects. The server runs
// against a stateful fake CLI that holds channels, workspaces and agents the
// way the relay does, so a failure can be injected after any step.
const prefix = process.env.PASEO_TEST_PREFIX;
assert.ok(prefix, "Set PASEO_TEST_PREFIX; see README.md");
const load = createRequire(join(prefix, "package.json"));
const { build } = load("esbuild");

const hostComponents = ["SettingsAction", "SettingsCard", "SettingsInput", "SettingsRow", "SettingsSection", "SettingsSelect", "SettingsSwitch", "TextInput", "SidebarRow"];
const stubs = {
  "@getpaseo/plugin/client": `export function useRpc() { return async () => { throw new Error("unused"); }; }`,
  "@getpaseo/plugin/client/ui": hostComponents.map((name) => `export const ${name} = ${JSON.stringify(name)};`).join("\n"),
};
const root = await mkdtemp(join(tmpdir(), "buzz-new-workspace-test-"));
after(() => rm(root, { recursive: true, force: true }));
const hostUi = { name: "host-ui", setup(builder) {
  builder.onResolve({ filter: /^@getpaseo\/plugin\/client(\/ui)?$/ }, ({ path }) => ({ path, namespace: "host" }));
  builder.onLoad({ filter: /.*/, namespace: "host" }, ({ path }) => ({ contents: stubs[path], loader: "js" }));
} };
const bundle = async (entry, name) => {
  const outfile = join(root, name);
  await build({
    entryPoints: [fileURLToPath(new URL(entry, import.meta.url))],
    outfile, bundle: true, platform: "node", format: "esm", jsx: "automatic",
    nodePaths: [join(prefix, "node_modules")], logLevel: "error", plugins: [hostUi],
  });
  return import(pathToFileURL(outfile).href);
};
const rules = await bundle("./shared/new-workspace.ts", "shared.mjs");
const server = await bundle("./server/new-workspace.ts", "server.mjs");
const view = await bundle("./client/new-workspace.tsx", "client.mjs");

const OWNER = "f".repeat(64);
const GATEWAY = "e".repeat(64);
const ADA = "a".repeat(64);
const BEA = "b".repeat(64);
const REQUEST = "d".repeat(64);
const FRIGG = "1".repeat(64);
const TYR = "2".repeat(64);
const TEAM = "11111111-1111-4111-8111-111111111111";
const RELAY = "wss://relay.example";
const flush = () => new Promise((resolve) => setImmediate(resolve));
const newPlan = (patch = {}) => ({
  channel: { mode: "new", name: "Payments", visibility: "private", description: "Payments work" },
  workspace: { name: "Payments Review", sources: ["https://github.com/o/pay"] },
  agents: [{ agent: ADA, state: "private" }, { agent: BEA, state: "shared" }],
  ...patch,
});

test("channel names and plans follow the relay's rules before anything is written", () => {
  assert.equal(rules.canonicalChannelName("  #Payments  "), "Payments");
  assert.equal(rules.channelNameError(" # "), "Enter a channel name.");
  assert.equal(rules.channelNameError("é".repeat(255)), null, "characters, not bytes");
  assert.match(rules.channelNameError("n".repeat(256)), /at most 255 characters/);
  assert.equal(rules.planRefusal(newPlan(), [], ""), null);
  assert.match(rules.planRefusal(newPlan({ channel: { ...newPlan().channel, description: "d".repeat(1001) } }), [], ""), /at most 1000/);
  // A workspace name another channel uses collides; the same channel's is a retry.
  const taken = [{ slug: "payments-review", channel: TEAM, sources: [] }];
  assert.match(rules.planRefusal(newPlan(), taken, ""), /already have a workspace named payments-review/);
  assert.equal(rules.planRefusal(newPlan({ channel: { mode: "existing", channel_id: TEAM } }), taken, TEAM), null);
  assert.equal(rules.newWorkspacePlan.safeParse(newPlan({ agents: [{ agent: ADA, state: "private" }, { agent: ADA, state: "shared" }] })).success, false);
  assert.equal(rules.newWorkspacePlan.safeParse(newPlan({ agents: [{ agent: ADA, state: "absent" }] })).success, false);
  assert.match(rules.visibilityNotice("private", "#pay"), /Only members can find #pay and see its name, description, members/);
  assert.match(rules.visibilityNotice("open", "pay"), /Everyone in this Ghost Kitchen community can find #pay/);
});

/** The relay as the CLI reports it, with failures to inject. */
function fakeRelay() {
  const relay = {
    channels: new Map(), workspaces: [], pairs: [], calls: [], creates: [], invites: [],
    fail: {}, // { channel: "stderr" | "timeout" | "landed-timeout", workspace: "stderr", agents: "refuse" }
    takenNames: new Set(), projectHeads: new Set(), approvedAt: new Map(), requests: [], roster: new Map(), liveGateway: true, truncated: false,
    agents: [], // the owner's agents: [{ pubkey, name }]
  };
  relay.run = async (args, input = "") => {
    relay.calls.push(args);
    const value = (name) => args.find((arg) => arg.startsWith(`--${name}=`))?.slice(name.length + 3);
    const out = (stdout, code = 0, stderr = "") => ({ code, stdout: JSON.stringify(stdout), stderr });
    const [, command, action] = args;
    if (command === "channel" && args.includes("--check"))
      return out({ name: value("name"), visibility: value("visibility"), taken: relay.takenNames.has(value("name").toLowerCase()) });
    if (command === "channel") {
      const id = value("id");
      // A crash during the create must leave the channel ID on disk.
      const saved = await Promise.all((await readdir(relay.directory)).map((file) => readFile(join(relay.directory, file), "utf8")));
      assert.ok(saved.some((text) => JSON.parse(text).pending.channel_id === id), "the plan names this channel ID before the create is sent");
      relay.creates.push(id);
      const failure = relay.fail.channel;
      delete relay.fail.channel;
      if (failure === "timeout") throw new Error("Ghost Kitchen timed out. Check your daemon before retrying.");
      if (relay.fail.createResult) return relay.fail.createResult;
      const existing = relay.channels.get(id);
      if (!existing) {
        if (relay.takenNames.has(value("name").toLowerCase()))
          return createError(5, "conflict", 'conflict: channel_name_taken: an open channel named "x" already exists SECRET_RELAY_TEXT',
            { outcome: "refused", code: "name_taken" });
        if (failure && failure !== "truncated") return { code: 1, stdout: "", stderr: failure };
        relay.channels.set(id, { name: value("name"), visibility: value("visibility") });
        // The create landed, but its reply was lost.
        if (failure === "truncated") return createError(2, "network_error", "response body lost", { outcome: "unconfirmed" });
        if (relay.fail.landed) { delete relay.fail.landed; throw new Error("Ghost Kitchen timed out. Check your daemon before retrying."); }
      }
      const channel = relay.channels.get(id);
      if (existing && (existing.name !== value("name") || existing.visibility !== value("visibility")))
        return { code: 5, stdout: "", stderr: '{"error":"conflict","message":"conflict: channel_differs: SECRET_RELAY_TEXT"}' };
      return out({ channel_id: id, name: channel.name, visibility: channel.visibility, description: null, archived: false, created: !existing, owner: true });
    }
    if (command === "workspace" && action === "list") {
      const workspaces = relay.workspaces.map((w) => ({ ...w, name: w.slug, directory: w.slug, created_at: 1 }));
      return out(args.includes("--with-archived") ? { workspaces, on_archived_channels: [] } : workspaces);
    }
    if (command === "workspace" && action === "approve") {
      assert.equal(value("gateway"), GATEWAY);
      const channel = value("channel"), person = value("teammate");
      const slug = value("name").toLowerCase();
      const revision = value("created-at");
      const refuse = (stderr) => ({ code: 5, stdout: "", stderr });
      if (relay.fail.revokeAtWrite) {
        delete relay.fail.revokeAtWrite;
        relay.liveGateway = false;
      }
      if (!relay.liveGateway) return refuse("the gateway has no active delegation");
      // `--agents=<a,b>`, bare `--agents` (none), or absent (every agent).
      const selection = args.includes("--agents") ? [] : value("agents")?.split(",") ?? null;
      const report = () => selection === null ? null : {
        joined: selection.filter((key) => relay.roster.get(channel)?.some(({ pubkey }) => pubkey === key)),
        not_joined: selection.filter((key) => !relay.roster.get(channel)?.some(({ pubkey }) => pubkey === key)),
      };
      if (relay.approvedAt.get(slug) === revision ||
          (args.includes("--reconcile-legacy") && relay.workspaces.some((w) => w.slug === slug && w.channel === channel))) {
        return out({ accepted: true, slug, agents: report() });
      }
      if (selection?.some((key) => !relay.agents.some(({ pubkey }) => pubkey === key)))
        return refuse("restricted: a selected agent is not one of the owner's agents");
      if (relay.projectHeads.has(slug)) return refuse("the requested workspace slug already exists");
      if (value("new-channel")) {
        relay.creates.push(channel);
        assert.equal(relay.channels.has(channel), false);
        relay.channels.set(channel, { name: value("new-channel"), visibility: "private" });
        relay.roster.set(channel, [{ pubkey: OWNER, role: "owner" }, ...(person ? [{ pubkey: person, role: "member" }] : [])]);
      } else {
        assert.equal(relay.channels.get(channel).visibility, "private");
        if (person) assert.ok(relay.roster.get(channel).some(({ pubkey }) => pubkey === person));
      }
      const enrolled = (selection ?? relay.agents.map(({ pubkey }) => pubkey)).filter((key) => key !== relay.skipAgent);
      relay.roster.set(channel, [...relay.roster.get(channel), ...enrolled.map((pubkey) => ({ pubkey, role: "member" }))]);
      relay.workspaces.push({ slug, channel, sources: [] });
      relay.approvedAt.set(slug, revision);
      if (relay.fail.approvalDiscovery) {
        delete relay.fail.approvalDiscovery;
        return refuse("error: hosted workspace discovery incomplete; retry");
      }
      if (relay.fail.approvalReply) {
        delete relay.fail.approvalReply;
        throw new Error("Ghost Kitchen timed out. Check your daemon before retrying.");
      }
      if (relay.garbledOutput) return { code: 0, stdout: "not json", stderr: "" };
      return out({ accepted: true, slug, agents: relay.unreadableRoster ? null : report() });
    }
    if (command === "workspace" && action === "create") {
      const failure = relay.fail.workspace;
      delete relay.fail.workspace;
      if (failure && failure !== "landed") return { code: 1, stdout: "", stderr: failure };
      assert.equal(value("gateway"), GATEWAY);
      const channel = value("channel");
      assert.ok(relay.channels.has(channel) || channel === TEAM, "a workspace only for a channel that exists");
      const slug = value("slug");
      if (!relay.workspaces.some((w) => w.slug === slug))
        relay.workspaces.push({ slug, channel, sources: args.filter((a) => a.startsWith("--source=")).map((a) => a.slice(9)) });
      if (failure === "landed") throw new Error("Ghost Kitchen timed out. Check your daemon before retrying.");
      return out({ accepted: true, slug });
    }
    if (command === "workspace-request") {
      assert.equal(value("gateway"), GATEWAY);
      if (!relay.liveGateway) return { code: 3, stdout: "", stderr: "the gateway has no active delegation" };
      if (action === "check") return out({ active: true });
      assert.equal(action, "list");
      const id = value("id");
      return out({ requests: id ? relay.requests.filter((request) => request.id === id) : relay.requests,
        truncated: !id && relay.truncated });
    }
    if (command === "channel-members" && action === "add") {
      relay.invites.push({ channel: value("channel"), pubkey: value("pubkey") });
      const partial = relay.fail.invite;
      if (partial) delete relay.fail.invite;
      const ok = !partial;
      return out({
        channel_id: value("channel"), person: { pubkey: value("pubkey"), status: "already_member", ok: true },
        gateways: [{ pubkey: GATEWAY, status: ok ? "added" : "unavailable", ok }], no_live_grant: false, ok,
      }, ok ? 0 : 1);
    }
    if (command === "channel-members" && action === "show") {
      return out({
        owner: OWNER, community_known: true, warnings: [],
        channels: [...relay.channels].map(([channel_id, channel]) => ({
          channel_id, name: channel.name, type: "stream", private: channel.visibility === "private",
          role: "owner", members: relay.roster.get(channel_id) ?? [{ pubkey: OWNER, role: "owner" }],
        })),
        identities: [ADA, BEA].map((pubkey) => ({ pubkey, class: "person", community: true })),
      });
    }
    if (command === "channel-agents" && action === "set") {
      const { changes } = JSON.parse(input);
      const refuse = relay.fail.agents;
      delete relay.fail.agents;
      const results = changes.map((change) => {
        const refused = refuse === change.agent;
        if (!refused) relay.pairs = [...relay.pairs.filter((p) => !(p.channel_id === change.channel_id && p.agent === change.agent)), change];
        return { channel_id: change.channel_id, agent: change.agent, requested: change.state, confirmed: refused ? "absent" : change.state, ok: !refused, reason: refused ? "owner_cannot_add" : null };
      });
      return { code: results.every((r) => r.ok) ? 0 : 4, stdout: JSON.stringify({ results, snapshot: null }), stderr: "SECRET_RELAY_TEXT" };
    }
    if (command === "channel-agents" && action === "show")
      return out({ owner: OWNER, channels: [...relay.channels].map(([channel_id, c]) => ({ channel_id, name: c.name, type: "stream", private: c.visibility === "private" })),
        agents: relay.agents.map(({ pubkey, name }) => ({ pubkey, name, channels: 0, registered: null })), pairs: [], warnings: [] });
    assert.fail("Unexpected Ghost Kitchen command " + args.join(" "));
  };
  return relay;
}

/** One plugin server process: its handlers, job and host, over a persistent plan directory. */
function plugin(relay, directory) {
  relay.directory = directory;
  const handlers = {};
  const fake = { handle: (rpc, handler) => { handlers[rpc.name] = handler; } };
  const state = { job: null, busy: false, listed: null, refreshed: 0, revision: "target-1" };
  server.registerNewWorkspace(fake, {
    sync: async () => {},
    revision: () => state.revision,
    ready: () => true,
    gateway: () => GATEWAY,
    running: () => state.busy || state.job?.phase === "running",
    setBusy: (value) => { state.busy = value; },
    setJob: (value) => { state.job = value; },
    run: (args, input) => relay.run(args, input),
    identity: async () => ({ owner: OWNER, relay: RELAY }),
    failure: () => "Ghost Kitchen did not complete the request. Check your access and manager connection, then retry.",
    listed: (_revision, list) => { state.listed = list; },
    channelsChanged: async () => { state.refreshed += 1; },
  }, server.planStore(directory));
  const rpc = (name, input = {}) => handlers[`setup.new-workspace.${name}`]({ targetRevision: state.revision, ...input });
  const settle = async () => {
    const deadline = Date.now() + 10_000;
    while (state.job?.phase === "running" && Date.now() < deadline) await new Promise((resolve) => setTimeout(resolve, 2));
  };
  const request = (name, input = {}) =>
    handlers[`setup.workspace-requests.${name}`]({ targetRevision: state.revision, ...input });
  return { rpc, request, state, settle };
}

test("an apply creates the channel, then the workspace with the gateway, then the agents, and names what it created", async () => {
  const relay = fakeRelay();
  const directory = join(root, "plans-happy");
  const p = plugin(relay, directory);
  assert.deepEqual(await p.rpc("check", { plan: newPlan() }), { refusal: null });
  assert.deepEqual(await p.rpc("apply", { plan: newPlan() }), { accepted: true });
  await p.settle();
  assert.equal(p.state.job.phase, "done", p.state.job.message);
  const [id] = relay.creates;
  assert.match(id, /^[0-9a-f-]{36}$/);
  const order = relay.calls.filter((args) => !args.includes("--check")).map((args) => args.slice(1, 3).join(" ")).filter((call) => call !== "workspace list");
  assert.deepEqual(order, ["channel create", "workspace create", "channel-agents set"]);
  const create = relay.calls.find((args) => args[1] === "channel" && !args.includes("--check"));
  assert.deepEqual(create, ["paseo", "channel", "create", `--id=${id}`, "--name=Payments", "--visibility=private", "--description=Payments work"]);
  assert.deepEqual(relay.workspaces, [{ slug: "payments-review", channel: id, sources: ["https://github.com/o/pay"] }]);
  assert.deepEqual(relay.pairs, [{ channel_id: id, agent: ADA, state: "private" }, { channel_id: id, agent: BEA, state: "shared" }]);
  assert.match(p.state.job.message, /created the private channel #Payments, which you own, created the workspace payments-review with your hosted daemon's gateway in #Payments, set 2 agents there \(1 private, 1 shared\)/);
  assert.equal(p.state.listed.length, 1, "First workspace offers the confirmed workspace");
  assert.equal(p.state.refreshed, 1, "channel names refresh before the job ends");
  // Every step confirmed: the saved plan is gone and the result stays readable.
  assert.deepEqual(await readdir(directory), []);
  const { pending, completed } = await p.rpc("read");
  assert.equal(pending, null);
  assert.deepEqual(completed.steps, { channel: "done", workspace: "done", agents: "done" });
});

test("a failure after the channel is created keeps the plan, and a retry after a restart reuses that channel", async () => {
  const relay = fakeRelay();
  const directory = join(root, "plans-restart");
  const first = plugin(relay, directory);
  relay.fail.workspace = '{"error":"other","message":"workspace changed concurrently; reread and retry SECRET_RELAY_TEXT"}';
  await first.rpc("apply", { plan: newPlan() });
  await first.settle();
  assert.equal(first.state.job.phase, "error");
  assert.match(first.state.job.message, /^Step 2 of 3 did not complete: The workspace changed while Ghost Kitchen saved it/);
  assert.match(first.state.job.message, /retry continues with the same channel/);
  assert.doesNotMatch(first.state.job.message, /SECRET_RELAY_TEXT/);
  const [file] = await readdir(directory);
  assert.equal((await stat(join(directory, file))).mode & 0o777, 0o600, "the saved plan is private");
  // The plugin restarts: only the saved plan carries the channel ID.
  const second = plugin(relay, directory);
  const { pending } = await second.rpc("read");
  assert.equal(pending.channel_id, relay.creates[0]);
  assert.deepEqual(pending.steps, { channel: "done", workspace: "failed", agents: "pending" });
  assert.match(pending.errors.workspace, /changed while Ghost Kitchen saved it/);
  assert.deepEqual(pending.created.channel, { name: "Payments", visibility: "private", created: true });
  await second.rpc("apply", { plan: pending.plan });
  await second.settle();
  assert.equal(second.state.job.phase, "done", second.state.job.message);
  assert.equal(relay.creates.length, 1, "the retry never creates a channel again");
  assert.equal(relay.channels.size, 1);
  assert.equal(relay.workspaces[0].channel, relay.creates[0]);
  assert.ok(relay.pairs.every(({ channel_id }) => channel_id === relay.creates[0]));
});

test("a create whose reply was lost is retried with the same channel ID and confirmed, never doubled", async () => {
  const relay = fakeRelay();
  const p = plugin(relay, join(root, "plans-lost"));
  relay.fail.landed = true;
  await p.rpc("apply", { plan: newPlan() });
  await p.settle();
  assert.equal(p.state.job.phase, "error");
  assert.match(p.state.job.message, /^Step 1 of 3 did not complete: Ghost Kitchen timed out/);
  assert.equal(relay.channels.size, 1, "the create landed");
  const { pending } = await p.rpc("read");
  assert.equal(pending.steps.channel, "failed");
  assert.equal(pending.channel_sent, true, "an unknown outcome keeps the channel as sent");
  // Switching to open now would adopt the private channel the lost reply created.
  const open = { ...pending.plan, channel: { ...pending.plan.channel, visibility: "open" } };
  await assert.rejects(p.rpc("apply", { plan: open }), /channel of this new workspace cannot change now/);
  assert.equal(relay.creates.length, 1, "a refused edit sends nothing");
  // Review of the locked plan does not find the channel's own open name taken.
  relay.takenNames.add("payments");
  assert.deepEqual(await p.rpc("check", { plan: pending.plan }), { refusal: null });
  relay.takenNames.delete("payments");
  await p.rpc("apply", { plan: pending.plan });
  await p.settle();
  assert.equal(p.state.job.phase, "done", p.state.job.message);
  assert.deepEqual(relay.creates, [pending.channel_id, pending.channel_id]);
  assert.equal(relay.channels.size, 1);
  assert.match(p.state.job.message, /confirmed the private channel #Payments that an earlier attempt created, which you own/);
});

const createError = (code, error, message, channel_create) => ({
  code, stdout: "", stderr: JSON.stringify({ error, message, retryable: false, channel_create }),
});

test("channel create keeps a lost reply locked after a refused retry and restart", async () => {
  const relay = fakeRelay();
  const directory = join(root, "lost-then-refused");
  const first = plugin(relay, directory);
  relay.fail.landed = true;
  await first.rpc("apply", { plan: newPlan() });
  await first.settle();
  const { pending } = await first.rpc("read");
  assert.equal(pending.channel_sent, true);
  assert.equal(relay.channels.size, 1);

  const retry = plugin(relay, directory);
  relay.fail.createResult = createError(3, "auth_error", "relay error 403: relay_membership_required",
    { outcome: "refused", code: "membership_required" });
  await retry.rpc("apply", { plan: pending.plan });
  await retry.settle();
  const restarted = plugin(relay, directory);
  const saved = (await restarted.rpc("read")).pending;
  assert.equal(saved.channel_sent, true);
  assert.equal(saved.channel_id, pending.channel_id);
  assert.equal(rules.channelEditable(saved), false);
  assert.doesNotMatch(retry.state.job.message, /Nothing was created/);
  const changed = { ...saved.plan, channel: { ...saved.plan.channel, visibility: "open" } };
  await assert.rejects(restarted.rpc("apply", { plan: changed }), /cannot change now/);
  assert.deepEqual(relay.creates, [pending.channel_id, pending.channel_id]);
  delete relay.fail.createResult;
  await restarted.rpc("apply", { plan: saved.plan });
  await restarted.settle();
  assert.equal(restarted.state.job.phase, "done");
  assert.deepEqual(relay.creates, Array(3).fill(pending.channel_id));
  assert.equal(relay.channels.size, 1);
});

test("channel create keeps a truncated POST locked until an explicit retry after restart", async () => {
  const relay = fakeRelay();
  const directory = join(root, "truncated-post");
  const first = plugin(relay, directory);
  relay.fail.channel = "truncated";
  await first.rpc("apply", { plan: newPlan() });
  await first.settle();
  assert.match(first.state.job.message, /did not confirm the channel/);
  const [id] = relay.creates;
  assert.ok(relay.channels.has(id));
  const restarted = plugin(relay, directory);
  const { pending } = await restarted.rpc("read");
  assert.equal(pending.channel_sent, true);
  assert.equal(pending.channel_id, id);
  assert.equal(rules.channelEditable(pending), false);
  const changed = { ...pending.plan, channel: { ...pending.plan.channel, name: "Renamed" } };
  await assert.rejects(restarted.rpc("apply", { plan: changed }), /cannot change now/);
  assert.deepEqual(relay.creates, [id], "restart and refused edits send nothing");
  await restarted.rpc("apply", { plan: pending.plan });
  await restarted.settle();
  assert.equal(restarted.state.job.phase, "done");
  assert.deepEqual(relay.creates, [id, id]);
  assert.equal(relay.channels.size, 1);
});

const misleading = 'conflict: channel_differs: channel already exists as the open channel "channel_name_taken", SECRET_RELAY_TEXT';
const marker = 'conflict: channel_name_taken: an open channel named "SECRET_RELAY_TEXT" already exists';
const taken = { outcome: "refused", code: "name_taken" };
for (const [name, result, guidance] of [
  ["different", createError(5, "conflict", misleading, { outcome: "differs" }), /already created this channel/],
  ["legacy-different", createError(5, "conflict", misleading), /already created this channel/],
  ["readback", createError(3, "auth_error", "relay error 403: relay_membership_required", { outcome: "unconfirmed" })],
  ["legacy-name", createError(5, "conflict", marker)],
  ["legacy-refusal", createError(4, "error", "channel_create_refused: the relay refused to create the channel: restricted: relay_membership_required")],
  ["legacy-readback", createError(3, "auth_error", "relay error 403: relay_membership_required")],
  ["unknown", createError(5, "conflict", marker, { outcome: "refused", code: "future_code" })],
  ["malformed", createError(5, "conflict", marker, null)],
  ["conflicting", createError(5, "conflict", marker, { ...taken, extra: true })],
  ["wrong-exit", createError(4, "conflict", marker, taken)],
  ["wrong-category", createError(5, "error", marker, taken)],
  ["signal", createError(null, "conflict", marker, taken)],
  ["partial", { ...createError(5, "conflict", marker, taken), stdout: "{" }],
  ["progress", { code: 5, stdout: "", stderr: marker + "\n{broken" }],
  ["legacy-detail", createError(4, "error", "readback failed: " + marker)],
]) {
  test("channel create keeps uncertain settings locked: " + name, async () => {
    const relay = fakeRelay();
    const directory = join(root, "locked-" + name);
    const p = plugin(relay, directory);
    relay.fail.createResult = result;
    await p.rpc("apply", { plan: newPlan() });
    await p.settle();
    const { pending } = await plugin(relay, directory).rpc("read");
    assert.equal(pending.channel_sent, true);
    assert.equal(rules.channelEditable(pending), false);
    assert.deepEqual(relay.creates, [pending.channel_id]);
    assert.match(p.state.job.message, guidance ?? /did not confirm the channel/);
    assert.doesNotMatch(p.state.job.message, /SECRET_RELAY_TEXT|Nothing was created/);
  });
}

test("channel create permits edits after the first definite refusal despite misleading detail", async () => {
  const relay = fakeRelay();
  const directory = join(root, "initial-refusal");
  const p = plugin(relay, directory);
  const result = createError(5, "conflict", "conflict: channel_differs: SECRET_RELAY_TEXT", taken);
  relay.fail.createResult = { ...result, stderr: "relay_membership_required\n" + result.stderr };
  await p.rpc("apply", { plan: newPlan() });
  await p.settle();
  assert.match(p.state.job.message, /An open channel with this name already exists/);
  assert.doesNotMatch(p.state.job.message, /SECRET_RELAY_TEXT/);
  const next = plugin(relay, directory);
  const { pending } = await next.rpc("read");
  assert.equal(rules.channelEditable(pending), true);
  assert.deepEqual(relay.creates, [pending.channel_id]);
  delete relay.fail.createResult;
  const channel = { ...pending.plan.channel, name: "Renamed" };
  await next.rpc("apply", { plan: { ...pending.plan, channel } });
  await next.settle();
  assert.equal(next.state.job.phase, "done");
  assert.deepEqual(relay.creates, [pending.channel_id, pending.channel_id]);
});

test("a taken open name is refused before writing, and an edited name retries with the same channel ID", async () => {
  const relay = fakeRelay();
  relay.takenNames.add("payments");
  const p = plugin(relay, join(root, "plans-taken"));
  const open = newPlan({ channel: { mode: "new", name: "Payments", visibility: "open", description: "" } });
  const { refusal } = await p.rpc("check", { plan: open });
  assert.match(refusal, /An open channel with this name already exists in this Ghost Kitchen community. Choose another name, or make the channel private.$/);
  assert.equal(relay.creates.length, 0, "a check writes nothing");
  // The name was taken between the check and the apply: the relay refusal maps to fixed words.
  await p.rpc("apply", { plan: open });
  await p.settle();
  assert.match(p.state.job.message, /Step 1 of 3 did not complete: An open channel with this name already exists.*Nothing was created/);
  assert.doesNotMatch(p.state.job.message, /SECRET_RELAY_TEXT/);
  const { pending } = await p.rpc("read");
  assert.equal(pending.channel_sent, false, "a refused create leaves the channel editable");
  const renamed = { ...open, channel: { ...open.channel, name: "Payments 2" } };
  await p.rpc("apply", { plan: renamed });
  await p.settle();
  assert.equal(p.state.job.phase, "done", p.state.job.message);
  assert.deepEqual(relay.creates, [pending.channel_id, pending.channel_id]);
  assert.equal(relay.channels.get(pending.channel_id).name, "Payments 2");
});

test("steps confirmed done cannot change, a failed agent is reported by reason, and discard says what stays", async () => {
  const relay = fakeRelay();
  const p = plugin(relay, join(root, "plans-locked"));
  relay.fail.agents = BEA;
  await p.rpc("apply", { plan: newPlan() });
  await p.settle();
  assert.match(p.state.job.message, /^Step 3 of 3 did not complete: 1 of 2 agents did not reach the chosen state/);
  const { pending } = await p.rpc("read");
  assert.deepEqual(pending.steps, { channel: "done", workspace: "done", agents: "failed" });
  assert.deepEqual(pending.agent_results.map(({ ok, reason }) => [ok, reason]), [[true, null], [false, "owner_cannot_add"]]);
  await assert.rejects(p.rpc("apply", { plan: { ...pending.plan, channel: { ...pending.plan.channel, name: "Other" } } }), /channel of this new workspace cannot change now/);
  await assert.rejects(p.rpc("apply", { plan: { ...pending.plan, workspace: { name: "Other", sources: [] } } }), /already created and cannot change/);
  await assert.rejects(p.rpc("apply", { plan: { ...pending.plan, channel: { mode: "existing", channel_id: TEAM } } }), /cannot change now/);
  assert.equal(p.state.busy, false, "a refused apply releases the request slot");
  const { message } = await p.rpc("discard");
  assert.equal(message, "Ghost Kitchen Setup forgot this new workspace. What it created stays: #Payments and the workspace payments-review. Choose #Payments as an existing channel to continue.");
  assert.equal((await p.rpc("read")).pending, null);
});

test("discarding an unconfirmed create asks the relay whether the channel exists", async () => {
  const relay = fakeRelay();
  const p = plugin(relay, join(root, "plans-discard"));
  relay.fail.landed = true;
  await p.rpc("apply", { plan: newPlan() });
  await p.settle();
  assert.match((await p.rpc("discard")).message, /What it created stays: #Payments\. Choose #Payments as an existing channel/);
  relay.fail.channel = "relay error 500 SECRET_RELAY_TEXT";
  await p.rpc("apply", { plan: newPlan({ channel: { mode: "new", name: "Second", visibility: "private", description: "" } }) });
  await p.settle();
  assert.match(p.state.job.message, /Ghost Kitchen did not confirm the channel. Retry: it uses the same channel ID, so it never creates a second channel/);
  assert.equal((await p.rpc("discard")).message, "Ghost Kitchen Setup forgot this new workspace. Nothing was created.");
});

test("discard names a workspace whose create reply was lost", async () => {
  const relay = fakeRelay();
  const p = plugin(relay, join(root, "plans-discard-workspace"));
  relay.fail.workspace = "landed";
  await p.rpc("apply", { plan: newPlan() });
  await p.settle();
  assert.match(p.state.job.message, /^Step 2 of 3 did not complete: Ghost Kitchen timed out/);
  assert.equal((await p.rpc("discard")).message, "Ghost Kitchen Setup forgot this new workspace. What it created stays: #Payments and the workspace payments-review. Choose #Payments as an existing channel to continue.");
});

test("channel refusals map to fixed words, and an unadmitted owner is told so first", () => {
  const stderr = (message) => JSON.stringify({ error: "other", message: `${message} SECRET_RELAY_TEXT` });
  const table = [
    ["channel_create_refused: the relay refused to create the channel: restricted: relay_membership_required", /admit your owner public key/],
    ["channel_create_refused: the relay refused to create the channel: blocked: banned", /does not let your owner key create channels/],
    ["channel_name_taken: an open channel named x already exists", /An open channel with this name already exists/],
    ["channel_id_taken: channel exists and you are not its owner", /belongs to a channel you do not own/],
    ["channel_differs: channel already exists as the open channel", /already created this channel with other settings/],
    ["Paseo pairing and setup require the owner's direct signing key", /owner identity, not a delegated key/],
    ["the relay did not create the channel now; retry with the same --id: rate-limited: slow", /Retry: it uses the same channel ID/],
  ];
  for (const [message, expected] of table) {
    const mapped = server.channelRefusal(stderr(message));
    assert.match(mapped, expected, message);
    assert.doesNotMatch(mapped, /SECRET_RELAY_TEXT/);
  }
});

test("an existing channel skips the create, and an unreadable saved plan can only be discarded", async () => {
  const relay = fakeRelay();
  const directory = join(root, "plans-existing");
  const p = plugin(relay, directory);
  await p.rpc("apply", { plan: newPlan({ channel: { mode: "existing", channel_id: TEAM }, agents: [] }) });
  await p.settle();
  assert.equal(p.state.job.phase, "done", p.state.job.message);
  assert.equal(relay.creates.length, 0);
  assert.match(p.state.job.message, /^Ghost Kitchen Setup used your existing channel, created the workspace payments-review/);
  // A saved plan that cannot be read is unknown, never absent, and can only be discarded.
  relay.fail.workspace = "relay error 500 SECRET_RELAY_TEXT";
  const second = newPlan({ workspace: { name: "Second", sources: [] }, agents: [] });
  await p.rpc("apply", { plan: second });
  await p.settle();
  const [plan] = await readdir(directory);
  await writeFile(join(directory, plan), "{not json");
  await assert.rejects(p.rpc("read"), /could not be read. Discard it to start again; anything it created stays/);
  await assert.rejects(p.rpc("apply", { plan: second }), /could not be read/);
  assert.equal(relay.creates.length, 1, "nothing is written over an unreadable plan");
  assert.equal(
    (await p.rpc("discard")).message,
    "Ghost Kitchen Setup forgot the saved progress, which could not be read, so what it created is unknown. Anything it created stays; Agents in channels and Workspaces list your channels and workspaces.",
  );
  assert.deepEqual(await p.rpc("read"), { pending: null, completed: null });
});

// ---- Client ----

const snapshot = (patch = {}) => ({
  owner: OWNER,
  channels: [{ channel_id: TEAM, name: "team", type: "stream", private: true }],
  agents: [{ pubkey: ADA, name: "Ada", channels: 1, registered: true }, { pubkey: BEA, name: "Bea", channels: 0, registered: false }],
  pairs: [{ channel_id: TEAM, agent: ADA, member: true, listed: true, shared: false, state: "private" }],
  warnings: [], excluded_agents: [], ...patch,
});

function harness(props = {}) {
  const calls = [];
  const call = (method) => (input) => {
    let resolve, reject;
    const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
    calls.push({ method, input, resolve, reject });
    return promise;
  };
  const current = { targetRevision: "target-1", blocked: false, job: null, ...props };
  const controller = view.startNewWorkspace(
    { read: call("read"), agents: call("agents"), check: call("check"), apply: call("apply"), discard: call("discard") },
    current,
  );
  const configure = (patch = {}) => { Object.assign(current, patch); controller.configure({ ...current }); };
  const last = (method) => calls.findLast((entry) => entry.method === method);
  const count = (method) => calls.filter((entry) => entry.method === method).length;
  const answer = async (method, value) => { last(method).resolve(value); await flush(); };
  const fail = async (method, message = "refused") => { last(method).reject(new Error(message)); await flush(); };
  const state = () => controller.getSnapshot();
  const loaded = async (pending = null, data = snapshot(), completed = null) => {
    await answer("read", { pending, completed });
    await answer("agents", { snapshot: data, results: null });
  };
  return { controller, calls, configure, last, count, answer, fail, state, loaded };
}

function render(h, workspaces = []) {
  const expand = (node) => {
    if (Array.isArray(node)) return node.flatMap(expand);
    if (node == null || typeof node === "boolean") return [];
    if (typeof node !== "object") return [String(node)];
    if (typeof node.type === "function") return expand(node.type(node.props));
    if (node.type === Symbol.for("react.fragment")) return expand(node.props.children);
    return [{ type: node.type, key: node.key, props: node.props, children: expand(node.props.children) }];
  };
  const nodes = [];
  const walk = (list) => list.forEach((node) => { if (typeof node === "object") { nodes.push(node); walk(node.children); } });
  walk(expand(view.NewWorkspaceView({ snapshot: h.state(), controller: h.controller, workspaces })));
  return {
    nodes,
    text: nodes.map(({ props }) => [props.label, props.hint, props.error].filter(Boolean).join(" ")).join("\n"),
    action: (actionLabel) => nodes.find(({ type, props }) => type === "SettingsAction" && props.actionLabel === actionLabel),
    select: (label) => nodes.find(({ type, props }) => type === "SettingsSelect" && props.label === label),
    input: (label) => nodes.find(({ type, props }) => type === "SettingsInput" && props.label === label),
    toggle: (label) => nodes.find(({ type, props }) => type === "SettingsSwitch" && props.label === label),
  };
}

const assertLabels = (shown) => {
  const labels = shown.nodes.filter(({ type }) => ["SettingsAction", "SettingsSelect", "SettingsInput"].includes(type)).map(({ props }) => props.label);
  assert.equal(new Set(labels).size, labels.length, labels.join(" | "));
  for (const node of shown.nodes.filter(({ type }) => type === "SettingsAction")) assert.ok(node.props.actionLabel);
};

test("the form says who can see what where the owner types, and reviews before anything is written", async () => {
  const h = harness();
  await h.loaded();
  let shown = render(h);
  shown.action("New workspace…").props.onPress();
  shown = render(h);
  assertLabels(shown);
  assert.match(shown.input("Channel name").props.hint, /you become its owner/);
  assert.match(shown.select("Who can see the channel").props.hint, /Only members can find the channel and see its name, description, members and messages/);
  assert.match(shown.text, /Everyone in this Ghost Kitchen community can read a workspace's name, channel ID and source repository names/);
  assert.equal(shown.action("Review").props.disabled, true, "nothing typed yet");
  assert.match(shown.text, /Enter a channel name\./);
  shown.input("Channel name").props.onChangeText("Payments");
  shown = render(h);
  assert.equal(shown.toggle("Share the agents you add").props.value, false);
  assert.match(shown.toggle("Share the agents you add").props.hint, /^Private: only you can invoke it/);
  assert.deepEqual(shown.select("Ada").props.options.map(({ value }) => value), ["absent", "private"]);
  render(h).select("Who can see the channel").props.onValueChange("open");
  assert.match(render(h).select("Who can see the channel").props.hint, /Everyone in this Ghost Kitchen community can find #Payments in the channel list/);
  h.controller.edit({ workspaceName: "Payments Review", sourceText: "https://github.com/o/pay" });
  shown = render(h);
  assert.equal(shown.toggle("Share the agents you add").props.value, false);
  assert.deepEqual(shown.select("Ada").props.options.map(({ value }) => value), ["absent", "private"]);
  assert.match(shown.select("Bea").props.hint, /Not registered with your Sandbox manager/);
  assert.deepEqual(view.formPlan(h.state().form, snapshot()).agents, [{ agent: ADA, state: "private" }, { agent: BEA, state: "private" }]);
  shown.select("Bea").props.onValueChange("absent");
  shown.toggle("Share the agents you add").props.onValueChange(true);
  render(h).action("Review").props.onPress();
  await flush();
  assert.equal(h.count("apply"), 0);
  assert.deepEqual(h.last("check").input.plan, {
    channel: { mode: "new", name: "Payments", visibility: "open", description: "" },
    workspace: { name: "Payments Review", sources: ["https://github.com/o/pay"] },
    agents: [{ agent: ADA, state: "shared" }],
  });
  await h.answer("check", { refusal: null });
  shown = render(h);
  assertLabels(shown);
  assert.match(shown.text, /Nothing is written until you apply/);
  assert.match(shown.text, /1\. Create the open channel #Payments with your owner key\. You become its owner\./);
  assert.match(shown.text, /2\. Create the workspace payments-review for #Payments with 1 source repository, and add your hosted daemon's gateway to #Payments\./);
  assert.match(shown.text, /3\. Add Ada \(Shared with channel\) to #Payments\./);
  shown.action("Apply").props.onPress();
  await flush();
  assert.deepEqual(h.last("apply").input.plan, h.last("check").input.plan, "apply sends exactly what was reviewed");
  await h.answer("apply", { accepted: true });
  assert.equal(h.state().awaitingJob, true);
  h.configure({ job: { phase: "running", message: "Step 1 of 3", serial: 1 }, blocked: true });
  h.configure({ job: { phase: "done", message: "created", serial: 2 }, blocked: false });
  assert.equal(h.count("read"), 2, "the end of the job re-reads");
});

// Review and apply a new open channel with one workspace; the apply reply stays pending.
async function applyNew(h) {
  render(h).action("New workspace…").props.onPress();
  render(h).input("Channel name").props.onChangeText("Payments");
  render(h).select("Who can see the channel").props.onValueChange("open");
  h.controller.edit({ workspaceName: "Payments Review", sourceText: "" });
  render(h).action("Review").props.onPress();
  await flush();
  await h.answer("check", { refusal: null });
  render(h).action("Apply").props.onPress();
  await flush();
  assert.equal(h.count("apply"), 1);
}

test("an apply's job that ends with the same words as the last ends the wait at its new serial", async () => {
  const done = (serial) => ({ phase: "done", message: "Created #Payments and its workspace.", serial });
  const h = harness({ job: done(1) });
  await h.loaded();
  await applyNew(h);
  await h.answer("apply", { accepted: true });
  h.configure({ job: done(1) });
  assert.equal(h.state().awaitingJob, true, "the same job state is not the apply's end");
  // The job ran and ended between two polls with the same words.
  h.configure({ job: done(3) });
  assert.equal(h.state().awaitingJob, false);
  assert.equal(h.count("read"), 2);
});

test("an apply whose job end is seen before its accepted reply still ends the wait", async () => {
  const done = (serial) => ({ phase: "done", message: "Created #Payments and its workspace.", serial });
  const h = harness({ job: done(1) });
  await h.loaded();
  await applyNew(h);
  // Status reports the job's end before the reply that accepts the apply.
  h.configure({ job: done(3) });
  await h.answer("apply", { accepted: true });
  assert.equal(h.state().awaitingJob, true);
  h.configure({ job: done(3) });
  assert.equal(h.state().awaitingJob, false);
  assert.equal(h.count("read"), 2);
});

test("another section's job that ends with the same words as the last still re-reads", async () => {
  const done = (serial) => ({ phase: "done", message: "Applied 1 channel change.", serial });
  const h = harness({ job: done(1) });
  await h.loaded();
  h.configure({ job: done(1) });
  assert.equal(h.count("read"), 1, "the same job state is not a new end");
  // The next job ran and ended between two polls with the same words.
  h.configure({ job: done(3) });
  assert.equal(h.count("read"), 2, "its end still re-reads");
});

test("a check refusal keeps the form, and an existing channel offers only additions", async () => {
  const h = harness();
  await h.loaded();
  h.controller.start();
  h.controller.edit({ channel: TEAM, workspaceName: "Ops" });
  let shown = render(h);
  assert.equal(shown.input("Channel name"), undefined);
  assert.match(shown.text, /The workspace uses #team\. Its visibility and members stay as they are/);
  assert.match(shown.text, /It is private: only its members can see its name and members/);
  assert.deepEqual(shown.select("Ada").props.options.map(({ value }) => value), ["private", "shared"], "no removal from here");
  assert.match(shown.select("Ada").props.hint, /Now: In channel, private/);
  // Choosing the current state changes nothing, so it is not sent.
  h.controller.chooseAgent(ADA, "private");
  h.controller.edit({ share: true });
  h.controller.chooseAgent(BEA, "shared");
  void h.controller.review([]);
  await flush();
  assert.deepEqual(h.last("check").input.plan.agents, [{ agent: BEA, state: "shared" }]);
  await h.answer("check", { refusal: "An open channel with this name already exists in this Ghost Kitchen community." });
  assert.equal(h.state().view, "editing");
  assert.match(render(h).text, /New workspace needs attention\. An open channel/);
  // A name this channel already uses is refused here; First workspace prepares it.
  h.controller.edit({ workspaceName: "Team Ws" });
  assert.match(view.formRefusal(h.state().form, [{ slug: "team-ws", channel: TEAM, directory: "team-ws" }], null), /already has the workspace team-ws/);
});

test("an unfinished plan shows each step, retries as reviewed, and edits only what is not done", async () => {
  const h = harness();
  const pending = {
    channel_id: "33333333-3333-4333-8333-333333333333",
    plan: newPlan(),
    steps: { channel: "done", workspace: "failed", agents: "pending" },
    errors: { channel: null, workspace: "The workspace changed while Ghost Kitchen saved it.", agents: null },
    created: { channel: { name: "Payments", visibility: "private", created: true }, slug: null },
    agent_results: null,
  };
  // The re-read after step 1 lists the created channel.
  const data = snapshot({ channels: [...snapshot().channels, { channel_id: pending.channel_id, name: "Payments", type: "stream", private: true }] });
  await h.loaded(pending, data);
  let shown = render(h);
  assertLabels(shown);
  assert.equal(shown.action("New workspace…"), undefined);
  assert.match(shown.text, /Retry continues with the same channel and never creates a second one/);
  assert.match(shown.text, /1\. Create the private channel #Payments .* Done, confirmed by a re-read\./);
  assert.match(shown.text, /2\. Create the workspace payments-review .* Not done\. The workspace changed while Ghost Kitchen saved it\./);
  assert.match(shown.text, /3\. Add Ada \(In channel, private\), Bea \(Shared with channel\) to #Payments\. Not done yet\./);
  shown.action("Retry").props.onPress();
  await flush();
  assert.deepEqual(h.last("apply").input.plan, pending.plan);
  await h.fail("apply", "A Ghost Kitchen request is already running.");
  assert.match(render(h).text, /A Ghost Kitchen request is already running/);
  // A refused apply re-reads before anything else can start.
  await h.loaded(pending, data);
  shown = render(h);
  shown.action("Edit…").props.onPress();
  shown = render(h);
  assert.equal(shown.select("Channel for the new workspace").props.disabled, true, "a saved plan keeps its channel choice");
  assert.equal(shown.input("Channel name").props.disabled, true, "a created channel keeps its name");
  assert.equal(shown.input("Channel name").props.initialValue, "Payments");
  assert.equal(shown.input("Workspace name").props.disabled, false, "the failed step can change");
  assert.equal(shown.select("Bea").props.value, "shared");
});

test("a create that may have landed locks the channel, and agents are judged against the created channel", async () => {
  const h = harness();
  const created = "33333333-3333-4333-8333-333333333333";
  const unknown = {
    channel_id: created, plan: newPlan(), channel_sent: true,
    steps: { channel: "failed", workspace: "pending", agents: "pending" },
    errors: { channel: "Ghost Kitchen timed out.", workspace: null, agents: null },
    created: { channel: null, slug: null }, agent_results: null,
  };
  await h.loaded(unknown);
  h.controller.start();
  let shown = render(h);
  assert.equal(shown.input("Channel name").props.disabled, true);
  assert.equal(shown.select("Who can see the channel").props.disabled, true);
  assert.match(shown.text, /An earlier create of this channel may have landed/);
  assert.equal(view.formRefusal({ ...h.state().form, name: "" }, [], unknown), null, "a locked channel is not re-validated");
  // Once the channel exists, agents already in it keep their state and offer only additions.
  const done = { ...unknown, steps: { channel: "done", workspace: "failed", agents: "pending" }, created: { channel: { name: "Payments", visibility: "private", created: true }, slug: null } };
  const data = snapshot({
    channels: [...snapshot().channels, { channel_id: created, name: "Payments", type: "stream", private: true }],
    pairs: [{ channel_id: created, agent: ADA, member: true, listed: true, shared: false, state: "private" }],
  });
  const h2 = harness();
  await h2.loaded(done, data);
  h2.controller.start();
  shown = render(h2);
  assert.deepEqual(shown.select("Ada").props.options.map(({ value }) => value), ["private", "shared"]);
  assert.deepEqual(view.formPlan(h2.state().form, data, done).agents, [{ agent: BEA, state: "shared" }], "Ada is already private there");
});

test("discard asks first and says what stays; a failed read shows unknown and still offers discard", async () => {
  const h = harness();
  await h.fail("read", "The saved progress of a new workspace on this host could not be read. Discard it to start again; anything it created stays.");
  await h.answer("agents", { snapshot: snapshot(), results: null });
  let shown = render(h);
  assert.match(shown.text, /New workspace progress: unknown/);
  assert.equal(shown.action("New workspace…"), undefined, "nothing starts over unknown progress");
  shown.action("Discard…").props.onPress();
  shown = render(h);
  assert.match(shown.text, /Nothing is deleted: a channel or workspace it already created stays/);
  shown.action("Discard").props.onPress();
  await h.answer("discard", { message: "Ghost Kitchen Setup forgot the saved progress, which could not be read, so what it created is unknown." });
  assert.match(render(h).text, /forgot the saved progress, which could not be read/);
  assert.equal(h.count("read"), 2);
});

test("a completed plan names what was created, and a target change fences late results", async () => {
  const h = harness();
  const completed = {
    channel_id: "33333333-3333-4333-8333-333333333333",
    plan: newPlan(),
    steps: { channel: "done", workspace: "done", agents: "done" },
    errors: { channel: null, workspace: null, agents: null },
    created: { channel: { name: "Payments", visibility: "private", created: true }, slug: "payments-review" },
    agent_results: [],
  };
  await h.loaded(null, snapshot(), completed);
  const shown = render(h);
  assert.match(shown.text, /Your new workspace is ready/);
  assert.match(shown.text, /2\. Create the workspace payments-review for #Payments .* Done, confirmed by a re-read\./);
  assert.ok(shown.action("New workspace…"));
  h.controller.start();
  h.configure({ targetRevision: "target-2" });
  assert.equal(h.state().view, "closed");
  assert.equal(h.state().completed, null);
  await h.answer("read", { pending: null, completed });
  assert.equal(h.state().completed, null, "the old target's late read is dropped");
});

test("existing channels default to private agents and preserve explicit private choices", async () => {
  const solo = snapshot({ channels: [{ channel_id: TEAM, name: "team", type: "stream", private: true, solo: true }] });
  const h = harness();
  await h.loaded(null, solo);
  render(h).action("New workspace…").props.onPress();
  h.controller.edit({ channel: TEAM, workspaceName: "Team Review" });
  let shown = render(h);
  assert.equal(shown.toggle("Share the agents you add").props.value, false);
  // Ada is already private there: her own choice stays explicit.
  assert.deepEqual(shown.select("Ada").props.options.map(({ value }) => value), ["private", "shared"]);
  assert.deepEqual(shown.select("Bea").props.options.map(({ value }) => value), ["absent", "private"]);
  shown.toggle("Share the agents you add").props.onValueChange(true);
  assert.deepEqual(view.formPlan(h.state().form, solo).agents, [{ agent: BEA, state: "shared" }]);
  // Turning sharing off adds Bea private instead, without choosing her again.
  render(h).toggle("Share the agents you add").props.onValueChange(false);
  shown = render(h);
  assert.equal(shown.select("Bea").props.value, "private");
  assert.match(shown.toggle("Share the agents you add").props.hint, /^Private: only you can invoke it/);
  assert.deepEqual(view.formPlan(h.state().form, solo).agents, [{ agent: BEA, state: "private" }]);
  // A saved plan keeps the sharing it was reviewed with.
  assert.equal(view.formFromPlan(view.formPlan(h.state().form, solo)).share, false);
  // Only the agents a plan adds decide the switch: sharing Ada, already private there, does not.
  const mixed = { ...view.formPlan(h.state().form, solo), agents: [{ agent: ADA, state: "shared" }, { agent: BEA, state: "private" }] };
  assert.equal(view.formFromPlan(mixed, solo, TEAM).share, false);
  assert.equal(view.formFromPlan(mixed).share, true, "with no channel read yet, every agent is an add");
  // An agent whose state there is unknown still counts as added.
  const unread = snapshot({ channels: [] });
  assert.equal(view.formFromPlan({ ...mixed, agents: [{ agent: BEA, state: "shared" }] }, unread, TEAM).share, true);

  for (const value of [false, null]) {
    const data = snapshot({ channels: [{ channel_id: TEAM, name: "team", type: "stream", private: true, solo: value }] });
    const other = harness();
    await other.loaded(null, data);
    render(other).action("New workspace…").props.onPress();
    other.controller.edit({ channel: TEAM });
    shown = render(other);
    assert.equal(shown.toggle("Share the agents you add").props.value, false);
    assert.match(shown.toggle("Share the agents you add").props.hint, /^Private: only you can invoke it/);
    shown.toggle("Share the agents you add").props.onValueChange(true);
    assert.deepEqual(view.formPlan(other.state().form, data).agents, [{ agent: BEA, state: "shared" }]);
  }
});

test("the team channel step opens a fresh form with its channel chosen, private team selected", async () => {
  const team = snapshot({ channels: [{ channel_id: TEAM, name: "team", type: "stream", private: true, solo: false }] });
  const h = harness();
  await h.loaded(null, team);
  h.controller.startWith(TEAM, "team");
  const shown = render(h);
  assert.equal(h.state().view, "editing");
  assert.equal(shown.select("Channel for the new workspace").props.value, TEAM);
  assert.equal(shown.input("Workspace name").props.initialValue, "team");
  assert.equal(shown.toggle("Share the agents you add").props.value, false);
  assert.match(shown.toggle("Share the agents you add").props.hint, /^Private: only you can invoke it/);
  assert.deepEqual(shown.select("Bea").props.options.map(({ value }) => value), ["absent", "private"]);
  // An unfinished new workspace is never replaced: finish or discard it first.
  const unfinished = harness();
  const pending = { channel_id: TEAM, plan: { channel: { mode: "existing", channel_id: TEAM }, workspace: { name: "x", sources: [] }, agents: [] },
    steps: { channel: "done", workspace: "failed", agents: "pending" }, channel_sent: false,
    errors: { channel: null, workspace: "failed", agents: null }, created: { channel: null, slug: null }, agent_results: null };
  await unfinished.loaded(pending, team);
  unfinished.controller.startWith(TEAM, "team");
  assert.equal(unfinished.state().view, "closed");
  assert.match(unfinished.state().notice.message, /Finish or discard the unfinished new workspace first/);
});

test("a just-created open channel not yet re-read defaults to private", async () => {
  const created = "55555555-5555-4555-8555-555555555555";
  const plan = { channel: { mode: "new", name: "Lobby", visibility: "open", description: "" }, workspace: { name: "lobby", sources: [] }, agents: [] };
  const pending = { channel_id: created, plan, steps: { channel: "done", workspace: "failed", agents: "pending" }, channel_sent: true,
    errors: { channel: null, workspace: "failed", agents: null }, created: { channel: { name: "Lobby", visibility: "open", created: true }, slug: null }, agent_results: null };
  const h = harness();
  await h.loaded(pending, snapshot());
  render(h).action("Edit…").props.onPress();
  const hint = render(h).toggle("Share the agents you add").props.hint;
  assert.match(hint, /^Private: only you can invoke it/);
});

test("the step's request opens the form once per serial, never replays an old one, and never replaces open work", async () => {
  const team = snapshot({ channels: [{ channel_id: TEAM, name: "team", type: "stream", private: true, solo: false }] });
  const request = (serial) => ({ channel: TEAM, workspaceName: "team", serial });
  // A request already there when the form first configures is from before it existed.
  const h = harness({ request: request(1) });
  await h.loaded(null, team);
  assert.equal(h.state().view, "closed");
  h.configure({ request: request(1) });
  assert.equal(h.state().view, "closed", "the same serial does not open the form");
  h.configure({ request: request(2) });
  assert.equal(h.state().view, "editing");
  assert.equal(h.state().form.channel, TEAM);
  assert.equal(h.state().form.workspaceName, "team");
  // Pressing Set up again while the form is open keeps what was typed.
  h.controller.edit({ workspaceName: "typed" });
  h.configure({ request: request(3) });
  assert.equal(h.state().form.workspaceName, "typed");
  assert.match(h.state().notice.message, /Finish or cancel the open New workspace form first/);
  h.controller.cancel();
  h.configure({ request: request(4) });
  assert.equal(h.state().view, "editing");
  assert.equal(h.state().form.workspaceName, "team");
});

test("native workspace request claims the slug and creates a private channel in one relay command", async () => {
  const relay = fakeRelay();
  relay.requests.push({ id: REQUEST, name: "Business" });
  const directory = join(root, "private-request");
  const p = plugin(relay, directory);
  relay.truncated = true;
  const { requests, truncated } = await p.request("list");
  assert.deepEqual(requests, relay.requests);
  assert.equal(truncated, true, "the inbox reports a saturated outer-event window");
  const review = await p.request("review", { id: REQUEST });
  assert.equal(review.channel, null);
  assert.equal(review.channelName, "business");
  assert.deepEqual(review.people.map(({ pubkey }) => pubkey), [ADA, BEA]);
  assert.deepEqual(relay.creates, []);
  relay.liveGateway = false;
  await assert.rejects(p.request("approve", { id: REQUEST, channel: null, person: ADA }), /no longer has an active grant/);
  assert.deepEqual(relay.creates, []);
  relay.liveGateway = true;

  relay.fail.revokeAtWrite = true;
  await p.request("approve", { id: REQUEST, channel: null, person: ADA });
  await p.settle();
  assert.equal(p.state.job.phase, "error");
  assert.match(p.state.job.message, /no longer has an active grant/);
  assert.deepEqual(relay.workspaces, []);
  assert.equal(relay.channels.size, 0, "a revoked request leaves no channel or teammate grant");
  assert.deepEqual(relay.creates, []);
  assert.equal(relay.roster.size, 0);

  // Resume the saved approval after the request envelope expires, then lose
  // the reply to the atomic write. Retrying must confirm the same revision.
  relay.requests = [];
  const restarted = plugin(relay, directory);
  const { pending } = await restarted.request("list");
  assert.equal(pending.plan.approval.person, ADA);
  await assert.rejects(restarted.request("approve", { id: REQUEST, channel: null, person: BEA }), /other saved/);
  await assert.rejects(restarted.request("approve", { id: REQUEST, channel: null, person: ADA }), /no longer has an active grant/);
  relay.liveGateway = true;
  relay.fail.approvalReply = true;
  await restarted.request("approve", { id: REQUEST, channel: null, person: ADA });
  await restarted.settle();
  assert.equal(restarted.state.job.phase, "error");
  assert.equal(relay.workspaces.length, 1);
  await restarted.request("approve", { id: REQUEST, channel: null, person: ADA });
  await restarted.settle();
  assert.equal(restarted.state.job.phase, "done", restarted.state.job.message);
  const [id] = relay.creates;
  assert.deepEqual(relay.creates, [id], "an ambiguous result does not create a second channel");
  const writes = relay.calls.filter((args) => args[1] === "workspace" && args[2] === "approve");
  assert.equal(writes.length, 3);
  assert.ok(writes.every((args) => args.includes("--created-at=" + pending.approval_created_at)));
  assert.equal(relay.channels.get(id).visibility, "private");
  assert.deepEqual(relay.workspaces, [{ slug: "business", channel: id, sources: [] }]);
  assert.deepEqual(relay.roster.get(id), [{ pubkey: OWNER, role: "owner" }, { pubkey: ADA, role: "member" }]);
  assert.deepEqual(relay.pairs, []);
});

test("approval reuses a suitable private channel and refuses a broader or changed channel", async () => {
  const relay = fakeRelay();
  relay.requests.push({ id: REQUEST, name: "Business" });
  relay.channels.set(TEAM, { name: "business", visibility: "open" });
  const p = plugin(relay, join(root, "existing-request"));
  await assert.rejects(p.request("review", { id: REQUEST }), /private/);
  relay.channels.get(TEAM).visibility = "private";
  const solo = await p.request("review", { id: REQUEST });
  assert.equal(solo.allowNoTeammate, true);
  assert.deepEqual(solo.people, []);
  await assert.rejects(p.request("approve", { id: REQUEST, channel: TEAM, person: ADA }), /changed/);
  assert.equal(relay.calls.some((args) => args[1] === "channel-members" && args[2] === "set"), false);
  relay.roster.set(TEAM, [{ pubkey: OWNER, role: "owner" }, { pubkey: BEA, role: "admin" }]);
  const review = await p.request("review", { id: REQUEST });
  assert.equal(review.channel, TEAM);
  assert.deepEqual(review.people.map(({ pubkey }) => pubkey), [BEA]);
  assert.equal(review.allowNoTeammate, false);
  await assert.rejects(p.request("approve", { id: REQUEST, channel: TEAM, person: null }), /changed/);
  await assert.rejects(p.request("approve", { id: REQUEST, channel: TEAM, person: ADA }), /changed/);
  assert.deepEqual(relay.creates, []);
  await p.request("approve", { id: REQUEST, channel: TEAM, person: BEA });
  await p.settle();
  assert.equal(p.state.job.phase, "done", p.state.job.message);
  assert.deepEqual(relay.creates, []);
  assert.equal(relay.roster.get(TEAM)[1].role, "admin", "a prior role is preserved");
  assert.deepEqual(relay.workspaces, [{ slug: "business", channel: TEAM, sources: [] }]);
  assert.deepEqual((await p.request("list")).requests, []);
});

test("a hosted approval without a teammate omits the invite and can retry", async () => {
  const relay = fakeRelay();
  relay.requests.push({ id: REQUEST, name: "Solo" });
  relay.fail.approvalReply = true;
  const directory = join(root, "solo-request");
  const p = plugin(relay, directory);
  const review = await p.request("review", { id: REQUEST });
  assert.equal(review.allowNoTeammate, true);
  await p.request("approve", { id: REQUEST, channel: null, person: null });
  await p.settle();
  assert.equal(p.state.job.phase, "error");
  const restarted = plugin(relay, directory);
  assert.equal((await restarted.request("list")).pending.plan.approval.person, null);
  await restarted.request("approve", { id: REQUEST, channel: null, person: null });
  await restarted.settle();
  assert.equal(restarted.state.job.phase, "done", restarted.state.job.message);
  assert.doesNotMatch(restarted.state.job.message, /invited person/);
  assert.equal(relay.creates.length, 1);
  assert.deepEqual(relay.roster.get(relay.creates[0]), [{ pubkey: OWNER, role: "owner" }]);
  const writes = relay.calls.filter((args) => args[1] === "workspace" && args[2] === "approve");
  assert.equal(writes.length, 2);
  assert.ok(writes.every((args) => args.every((arg) => !arg.startsWith("--teammate="))));
});

test("an ordinary project outside the workspace list prevents channel and teammate creation", async () => {
  const relay = fakeRelay();
  relay.requests.push({ id: REQUEST, name: "Business" });
  relay.projectHeads.add("business");
  const p = plugin(relay, join(root, "ordinary-project-conflict"));
  const review = await p.request("review", { id: REQUEST });
  assert.equal(review.channel, null);
  await p.request("approve", { id: REQUEST, channel: null, person: ADA });
  await p.settle();
  assert.equal(p.state.job.phase, "error");
  assert.match(p.state.job.message, /already used by a Ghost Kitchen project/);
  assert.equal(relay.channels.size, 0);
  assert.equal(relay.roster.size, 0);
  assert.deepEqual(relay.workspaces, []);
});

test("a committed workspace with incomplete discovery retains its journal", async () => {
  const relay = fakeRelay();
  relay.requests.push({ id: REQUEST, name: "Business" });
  const p = plugin(relay, join(root, "approval-discovery"));
  relay.fail.approvalDiscovery = true;
  await p.request("approve", { id: REQUEST, channel: null, person: ADA });
  await p.settle();
  assert.equal(p.state.job.phase, "error");
  assert.equal(relay.workspaces.length, 1, "project metadata is already visible");
  assert.ok((await p.request("list")).pending, "metadata alone cannot finish approval");
  await p.request("approve", { id: REQUEST, channel: null, person: ADA });
  await p.settle();
  assert.equal(p.state.job.phase, "done");
  assert.equal((await p.request("list")).pending, null);
  assert.equal(relay.creates.length, 1);
});

test("legacy journals reconcile a retained channel or finish an unlanded create", async () => {
  for (const caseName of ["unlanded", "retained", "published"]) {
    const relay = fakeRelay();
    const directory = join(root, "legacy-" + caseName);
    const retained = caseName !== "unlanded";
    if (retained) {
      relay.channels.set(TEAM, { name: "business", visibility: "private" });
      relay.roster.set(TEAM, [{ pubkey: OWNER, role: "owner" }, { pubkey: ADA, role: "member" }]);
    }
    if (caseName === "published") {
      relay.workspaces.push({ slug: "business", channel: TEAM, sources: [] });
      relay.projectHeads.add("business");
    }
    await server.planStore(directory).save({ owner: OWNER, relay: RELAY }, {
      channel_id: TEAM,
      channel_sent: true,
      plan: {
        channel: { mode: "new", name: "business", visibility: "private", description: "" },
        workspace: { name: "Business", sources: [] },
        agents: [],
        approval: { id: REQUEST, person: ADA, gateway: GATEWAY },
      },
      steps: { channel: retained ? "done" : "failed", person: "pending", workspace: "failed", agents: "pending" },
      errors: { channel: null, person: null, workspace: null, agents: null },
      created: { channel: null, slug: null },
      agent_results: null,
    });
    const p = plugin(relay, directory);
    if (!retained) relay.fail.approvalDiscovery = true;
    await p.request("approve", { id: REQUEST, channel: null, person: ADA });
    await p.settle();
    if (!retained) {
      assert.equal(p.state.job.phase, "error");
      assert.ok(relay.channels.has(TEAM), "the atomic create landed before discovery failed");
      await p.request("approve", { id: REQUEST, channel: null, person: ADA });
      await p.settle();
    }
    assert.equal(p.state.job.phase, "done", caseName + ": " + p.state.job.message);
    const writes = relay.calls.filter((args) => args[1] === "workspace" && args[2] === "approve");
    assert.equal(writes.length, retained ? 1 : 2);
    for (const write of writes) {
      assert.equal(write.includes("--reconcile-legacy"), retained);
      assert.equal(write.includes("--new-channel=business"), !retained);
      assert.deepEqual(write, writes[0]);
    }
    assert.deepEqual(relay.creates, retained ? [] : [TEAM]);
    assert.equal(relay.workspaces.length, 1);
  }
});

test("an approved teammate is invited with their gateways, and a partial invite retries without repeating", async () => {
  const relay = fakeRelay();
  relay.agents = [{ pubkey: FRIGG, name: "Frigg" }];
  relay.requests.push({ id: REQUEST, name: "Launch" });
  const p = plugin(relay, join(root, "invited-request"));
  await p.request("review", { id: REQUEST });
  // The first invite leaves a gateway unconfirmed: the step fails and keeps what is done.
  relay.fail.invite = true;
  await p.request("approve", { id: REQUEST, channel: null, person: ADA });
  await p.settle();
  assert.equal(p.state.job.phase, "error");
  assert.match(p.state.job.message, /gateways could not all be added or confirmed/);
  await p.request("approve", { id: REQUEST, channel: null, person: ADA });
  await p.settle();
  assert.equal(p.state.job.phase, "done", p.state.job.message);
  assert.equal(relay.invites.length, 2);
  assert.ok(relay.invites.every(({ channel, pubkey }) => channel === relay.creates[0] && pubkey === ADA));
  // The invite runs only after the approval wrote the person, never for no teammate.
  const order = relay.calls.map((args) => `${args[1]} ${args[2]}`);
  assert.ok(order.indexOf("workspace approve") < order.indexOf("channel-members add"));
});

test("a hosted choice of one of two agents is reviewed, narrowed only to a subset, and enforced on retry", async () => {
  const relay = fakeRelay();
  relay.agents = [{ pubkey: FRIGG, name: "Frigg" }, { pubkey: TYR, name: "Tyr" }];
  relay.requests.push({ id: REQUEST, name: "Launch", agents: [FRIGG] });
  const directory = join(root, "chosen-request");
  const p = plugin(relay, directory);
  const review = await p.request("review", { id: REQUEST });
  assert.deepEqual(review.requested, [{ pubkey: FRIGG, name: "Frigg", yours: true }]);
  assert.deepEqual(review.notRequested, ["Tyr"]);
  // Only a subset of the hosted choice may be approved, and an older-request null never.
  await assert.rejects(p.request("approve", { id: REQUEST, channel: null, person: ADA, agents: [TYR] }), /requested agents changed/);
  await assert.rejects(p.request("approve", { id: REQUEST, channel: null, person: ADA, agents: null }), /requested agents changed/);
  assert.deepEqual(relay.creates, []);

  // The reply is lost; the retry sends the same approved list and records.
  relay.fail.approvalReply = true;
  await p.request("approve", { id: REQUEST, channel: null, person: ADA, agents: [FRIGG] });
  await p.settle();
  assert.equal(p.state.job.phase, "error");
  const restarted = plugin(relay, directory);
  assert.deepEqual((await restarted.request("list")).pending.plan.approval.agents, [FRIGG]);
  await assert.rejects(restarted.request("approve", { id: REQUEST, channel: null, person: ADA, agents: [] }), /other saved/);
  await restarted.request("approve", { id: REQUEST, channel: null, person: ADA, agents: [FRIGG] });
  await restarted.settle();
  assert.equal(restarted.state.job.phase, "done", restarted.state.job.message);
  assert.match(restarted.state.job.message, /confirmed 1 of 1 approved agent in the channel/);
  const writes = relay.calls.filter((args) => args[1] === "workspace" && args[2] === "approve");
  assert.equal(writes.length, 2);
  assert.ok(writes.every((args) => args.includes("--agents=" + FRIGG) && args.includes("--teammate=" + ADA)));
  const [channel] = relay.creates;
  assert.deepEqual(relay.creates, [channel], "never a second channel");
  assert.deepEqual(relay.roster.get(channel).map(({ pubkey }) => pubkey), [OWNER, ADA, FRIGG], "Tyr stays out");
});

test("an explicit empty choice approves no agents; an older request keeps every eligible agent", async () => {
  const relay = fakeRelay();
  relay.agents = [{ pubkey: FRIGG, name: "Frigg" }, { pubkey: TYR, name: "Tyr" }];
  relay.requests.push({ id: REQUEST, name: "Solo", agents: [] });
  const p = plugin(relay, join(root, "empty-request"));
  const review = await p.request("review", { id: REQUEST });
  assert.deepEqual(review.requested, []);
  assert.deepEqual(review.notRequested, ["Frigg", "Tyr"]);
  await p.request("approve", { id: REQUEST, channel: null, person: null, agents: [] });
  await p.settle();
  assert.equal(p.state.job.phase, "done", p.state.job.message);
  assert.match(p.state.job.message, /added no agents, as approved/);
  const [write] = relay.calls.filter((args) => args[1] === "workspace" && args[2] === "approve");
  assert.ok(write.includes("--agents"), "an explicit empty list, never the older enroll-all form");
  assert.deepEqual(relay.roster.get(relay.creates[0]).map(({ pubkey }) => pubkey), [OWNER]);

  const legacy = fakeRelay();
  legacy.agents = relay.agents;
  legacy.requests.push({ id: REQUEST, name: "Older" });
  const q = plugin(legacy, join(root, "legacy-request"));
  assert.equal((await q.request("review", { id: REQUEST })).requested, null);
  await assert.rejects(q.request("approve", { id: REQUEST, channel: null, person: null, agents: [FRIGG] }), /requested agents changed/);
  await q.request("approve", { id: REQUEST, channel: null, person: null });
  await q.settle();
  assert.equal(q.state.job.phase, "done", q.state.job.message);
  const [older] = legacy.calls.filter((args) => args[1] === "workspace" && args[2] === "approve");
  assert.ok(older.every((arg) => !arg.startsWith("--agents")), "an older request keeps the older approval");
  assert.deepEqual(legacy.roster.get(legacy.creates[0]).map(({ pubkey }) => pubkey), [OWNER, FRIGG, TYR]);
});

test("the review shows exactly who an approval adds", async () => {
  const requests = await bundle("./client/workspace-requests.tsx", "requests.mjs");
  const review = {
    requested: [{ pubkey: FRIGG, name: "Frigg", yours: true }, { pubkey: TYR, name: "Tyr", yours: true }],
    notRequested: ["Baldr"],
    people: [{ pubkey: ADA, name: "Ada" }],
  };
  assert.deepEqual(requests.rosterPreview(review, ADA, [FRIGG]),
    ["You, as the channel owner", "Your hosted daemon, as a member", `Ada (${ADA.slice(0, 8)}), teammate`, "Frigg, your agent"]);
  assert.deepEqual(requests.notJoining(review, [FRIGG]), ["Tyr", "Baldr"]);
  assert.deepEqual(requests.rosterPreview({ ...review, requested: null }, null, null).at(-1), "Every eligible agent of yours");
  assert.deepEqual(requests.notJoining(review, null), []);
});

test("an approval journal that names its agents is version 2, which older Ghost Kitchen Setup refuses", async () => {
  const relay = fakeRelay();
  relay.agents = [{ pubkey: FRIGG, name: "Frigg" }];
  relay.requests.push({ id: REQUEST, name: "Chosen", agents: [] }, { id: "c".repeat(64), name: "Older" });
  const read = async (directory) => {
    const [file] = await readdir(directory);
    return JSON.parse(await readFile(join(directory, file), "utf8"));
  };
  for (const [id, agents, version, name] of [[REQUEST, [], 2, "chosen"], ["c".repeat(64), null, 1, "older"]]) {
    const directory = join(root, `journal-${name}`);
    const p = plugin(relay, directory);
    relay.liveGateway = false;
    relay.fail.revokeAtWrite = false;
    relay.liveGateway = true;
    relay.fail.approvalReply = true;
    await p.request("approve", { id, channel: null, person: null, agents });
    await p.settle();
    const journal = await read(directory);
    assert.equal(journal.version, version, name);
    assert.deepEqual(journal.pending.plan.approval.agents ?? null, agents);
  }
});

test("the completion names approved agents the roster does not list, and says when it is unknown", async () => {
  const relay = fakeRelay();
  relay.agents = [{ pubkey: FRIGG, name: "Frigg" }, { pubkey: TYR, name: "Tyr" }];
  relay.requests.push({ id: REQUEST, name: "Skipped", agents: [FRIGG, TYR] });
  relay.skipAgent = TYR;
  const p = plugin(relay, join(root, "skipped-request"));
  await p.request("approve", { id: REQUEST, channel: null, person: null, agents: [FRIGG, TYR] });
  await p.settle();
  assert.equal(p.state.job.phase, "done", p.state.job.message);
  assert.match(p.state.job.message, /confirmed 1 of 2 approved agents in the channel, the relay roster does not list 22222222…/);
  assert.doesNotMatch(p.state.job.message, /archived|deactivated/, "no reason the roster cannot establish");

  const blind = fakeRelay();
  blind.agents = relay.agents;
  blind.requests.push({ id: REQUEST, name: "Unknown", agents: [FRIGG] });
  blind.unreadableRoster = true;
  const q = plugin(blind, join(root, "unknown-roster"));
  await q.request("approve", { id: REQUEST, channel: null, person: null, agents: [FRIGG] });
  await q.settle();
  assert.equal(q.state.job.phase, "done", q.state.job.message);
  assert.match(q.state.job.message, /could not read whether the approved agent \(11111111…\) joined/);

  // Output that cannot be read after a committed approval is unknown, never a failed step.
  const garbled = fakeRelay();
  garbled.agents = relay.agents;
  garbled.requests.push({ id: REQUEST, name: "Garbled", agents: [FRIGG] });
  garbled.garbledOutput = true;
  const g = plugin(garbled, join(root, "garbled-roster"));
  await g.request("approve", { id: REQUEST, channel: null, person: null, agents: [FRIGG] });
  await g.settle();
  assert.equal(g.state.job.phase, "done", g.state.job.message);
  assert.match(g.state.job.message, /could not read whether the approved agent/);
});

test("retry leaves a subsequently removed successful agent out", async () => {
  const relay = fakeRelay();
  const p = plugin(relay, join(root, "plans-removed"));
  relay.fail.agents = BEA;
  await p.rpc("apply", { plan: newPlan() });
  await p.settle();
  const { pending } = await p.rpc("read");
  assert.equal(relay.pairs[0].agent, ADA);
  relay.pairs = [];
  await p.rpc("apply", { plan: pending.plan });
  await p.settle();
  assert.equal(p.state.job.phase, "done", p.state.job.message);
  assert.deepEqual(relay.pairs.map(pair => pair.agent), [BEA]);
});
