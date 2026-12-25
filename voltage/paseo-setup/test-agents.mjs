import assert from "node:assert/strict";
import { mkdtemp, readdir, readFile, rm, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { after, test } from "node:test";

// The Your agents section, its server and rules, bundled with real React, Zod
// and the plugin SDK; Paseo's host UI components are named placeholders, so
// the hook-free view returns an element tree this test inspects and presses.
const prefix = process.env.PASEO_TEST_PREFIX;
assert.ok(prefix, "Set PASEO_TEST_PREFIX; see README.md");
const load = createRequire(join(prefix, "package.json"));
const { build } = load("esbuild");

const hostComponents = ["SettingsAction", "SettingsCard", "SettingsInput", "SettingsRow", "SettingsSection", "SettingsSelect", "SettingsSwitch", "TextInput"];
const stubs = {
  "@getpaseo/plugin/client": `export function useRpc() { return async () => { throw new Error("unused"); }; }`,
  "@getpaseo/plugin/client/ui": hostComponents.map((name) => `export const ${name} = ${JSON.stringify(name)};`).join("\n"),
};
const root = await mkdtemp(join(tmpdir(), "buzz-agents-test-"));
after(() => rm(root, { recursive: true, force: true }));
const bundle = async (entry, name) => {
  const outfile = join(root, name);
  await build({
    entryPoints: [fileURLToPath(new URL(entry, import.meta.url))],
    outfile, bundle: true, platform: "node", format: "esm", jsx: "automatic",
    nodePaths: [join(prefix, "node_modules")], logLevel: "error",
    plugins: [{ name: "host-ui", setup(builder) {
      builder.onResolve({ filter: /^@getpaseo\/plugin\/client(\/ui)?$/ }, ({ path }) => ({ path, namespace: "host" }));
      builder.onLoad({ filter: /.*/, namespace: "host" }, ({ path }) => ({ contents: stubs[path], loader: "js" }));
    } }],
  });
  return import(pathToFileURL(outfile).href);
};
const rules = await bundle("./shared/agents.ts", "shared.mjs");
const server = await bundle("./server/agents.ts", "server.mjs");
const view = await bundle("./client/agents.tsx", "client.mjs");

const exporter = await bundle("./server/profile-export.ts", "export.mjs");
test("export saved personal roles without managed workers or runtime credentials", async () => {
  const saved = { owner: process.env.BUZZ_PASEO_OWNER, home: process.env.PASEO_HOME };
  try {
    process.env.PASEO_HOME = root;
    delete process.env.BUZZ_PASEO_OWNER;
    await assert.rejects(exporter.exportProfiles(), /hosted/);
    process.env.BUZZ_PASEO_OWNER = "f".repeat(64);
    const cfg = rows => writeFile(join(root, "config.json"), JSON.stringify({ daemon: { agentProfiles: rows, providers: { token: "private-runtime" } } }));
    const row = { name: "Frontend", provider: "claude", model: "claude-opus-5-5", thinkingOptionId: "medium", systemPrompt: "Build UI", notes: "UI edits", env: { TOKEN: "private-runtime" } };
    await cfg([row, { name: "Managed", provider: "worker-id", model: "buzz" }, { name: "Code", provider: "codex" }]);
    const result = await exporter.exportProfiles();
    assert.equal(result.count, 2);
    assert.doesNotMatch(result.snapshot, /private-runtime|Managed/);
    const member = JSON.parse(result.snapshot).members[0];
    assert.deepEqual(member.definition, { name: "Frontend", runtime: "claude", model: "claude-opus-5-5", effort: "medium", systemPrompt: "Build UI" });
    assert.equal(member.profile.about, "UI edits");
    await cfg([row, row]);
    assert.match((await exporter.exportProfiles()).message, /distinct/);
    await cfg([]);
    assert.match((await exporter.exportProfiles()).message, /No personal/);
  } finally {
    for (const [key, value] of [["BUZZ_PASEO_OWNER", saved.owner], ["PASEO_HOME", saved.home]]) {
      if (value === undefined) delete process.env[key]; else process.env[key] = value;
    }
  }
});

const OWNER = "f".repeat(64);
const ADA = "a".repeat(64);
const OLD = "b".repeat(64);
const NEW = "c".repeat(64);
const GATEWAY = "e".repeat(64);
const TEAM = "11111111-1111-4111-8111-111111111111";
const RELAY = "wss://relay.example";
const channels = [{ channel_id: TEAM, name: "team" }];
const record = (pubkey, name, patch = {}) => ({ pubkey, name, channels: 1, archived: false, registered: true, ...patch });
const list = (agents) => ({ owner: OWNER, agents, warnings: [] });
const plan = (patch = {}) => ({ name: "dev-reviewer", role: "reviewer", instructions: "", harness: "codex", channel_id: TEAM, ...patch });
const flush = () => new Promise((resolve) => setImmediate(resolve));

test("rules refuse bad plans and duplicate live names, and say what archive does not change", () => {
  const agents = [record(ADA, "Dev-Reviewer"), record(OLD, "old", { archived: true })];
  assert.equal(rules.planRefusal(plan({ name: "fresh" }), agents, channels), null);
  assert.match(rules.planRefusal(plan(), agents, channels), /Dev-Reviewer \(aaaaaaaa\) already uses this name/);
  // An archived agent's name is free, and named in the review.
  assert.equal(rules.planRefusal(plan({ name: " OLD " }), agents, channels), null);
  assert.deepEqual(rules.archivedNamesakes("Old", agents).map(({ pubkey }) => pubkey), [OLD]);
  assert.match(rules.planRefusal(plan({ name: "  " }), agents, channels), /Enter a name/);
  assert.match(rules.planRefusal(plan({ name: "x".repeat(65) }), agents, channels), /at most 64/);
  assert.match(rules.planRefusal(plan({ name: "a\nb" }), agents, channels), /control characters/);
  assert.match(rules.planRefusal(plan({ name: "fresh", role: "wizard" }), agents, channels), /starter role or a blank role/);
  assert.match(rules.planRefusal(plan({ name: "fresh", role: "blank", instructions: "  " }), agents, channels), /instructions for a blank role/);
  assert.match(rules.planRefusal(plan({ name: "fresh", role: "blank", instructions: "é".repeat(8193) }), agents, channels), /16384 bytes/);
  assert.match(rules.planRefusal(plan({ name: "fresh", channel_id: "22222222-2222-4222-8222-222222222222" }), agents, channels), /Choose a channel you post in/);
  assert.match(rules.planRefusal(plan({ name: "fresh" }), null, channels), /could not be read/);
  assert.equal(rules.planInstructions(plan({ role: "blank", instructions: "  Mine.  " })), "Mine.");
  assert.equal(rules.planInstructions(plan()), rules.starterRoles.find(({ id }) => id === "reviewer").instructions);
  assert.deepEqual(rules.starterRoles.map(({ id }) => id), ["manager", "builder", "parallel-builder", "quality", "security", "reviewer", "second-opinion"]);
  const effects = rules.archiveEffects("Ada");
  for (const phrase of ["does not stop Ada", "can still post", "mentions still start it", "Sandbox manager registration", "provider and Agent Profile on your hosted daemon stay", "channel memberships and sharing do not change", "remove it there in Agents in channels before you archive it"])
    assert.ok(effects.includes(phrase), phrase);
  assert.match(rules.pickupWait, /few minutes.*within about two minutes, with no restart/);
});

/** A Ghost Kitchen CLI double for `paseo agent`. Every refusal carries text that must never reach the client. */
function fakeCli() {
  const cli = { calls: [], agents: [record(ADA, "Ada")], fail: {}, adds: new Map(), directory: "" };
  cli.run = async (args, input = "") => {
    cli.calls.push({ args, input });
    const value = (name) => args.find((arg) => arg.startsWith(`--${name}=`))?.slice(name.length + 3);
    const [, command, action] = args;
    assert.equal(command, "agent");
    if (action === "list") {
      if (cli.fail.list) return { code: 2, stdout: "", stderr: "SECRET_RELAY_TEXT" };
      return { code: 0, stdout: JSON.stringify(list(cli.agents)), stderr: "" };
    }
    if (action === "add") {
      const id = value("id");
      // The add ID is on disk before the CLI can write anything.
      const saved = await Promise.all((await readdir(cli.directory)).map((file) => readFile(join(cli.directory, file), "utf8")));
      assert.ok(saved.some((text) => JSON.parse(text).pending.id === id && JSON.parse(text).pending.sent), "the add ID is saved, marked sent, before the CLI runs");
      const body = JSON.parse(input);
      const failure = cli.fail.add;
      delete cli.fail.add;
      if (failure && typeof failure === "object") return failure;
      if (failure === "lost") {
        // The add landed, but its reply was lost.
        cli.adds.set(id, { ...body, deployed: true });
        cli.agents.push(record(NEW, body.name));
        throw new Error("Ghost Kitchen timed out. Check your daemon before retrying.");
      }
      if (failure?.startsWith("stderr:")) return { code: 1, stdout: "", stderr: failure.slice(7) + " SECRET_RELAY_TEXT" };
      const known = cli.adds.get(id);
      const deployed = failure !== "undeployed";
      cli.adds.set(id, { ...body, deployed });
      const report = {
        team: `agent-${id}`, channel_id: body.channel_id, journal: "/private/path",
        agents: [{ name: body.name, pubkey: NEW, harness: body.harness, deployed, shared: !body.keep_private }],
        failed: deployed ? [] : [{ name: body.name, error: "manager said SECRET_RELAY_TEXT" }],
        ...(failure === "channel" ? { pending_channel_count: 1, pending_channels: [{ channel_id: TEAM, name: "private-team", error: "SECRET_RELAY_TEXT" }] } : {}),
        warnings: [],
      };
      if (deployed && !known) cli.agents.push(record(NEW, body.name));
      return { code: deployed && failure !== "channel" ? 0 : 4, stdout: JSON.stringify(report), stderr: deployed ? "" : refusal("agent_names_unknown", "error") };
    }
    if (action === "archive" || action === "unarchive") {
      const failure = cli.fail.archive;
      delete cli.fail.archive;
      if (failure) return { code: 1, stdout: "", stderr: `${failure}: SECRET_RELAY_TEXT` };
      const agent = cli.agents.find(({ pubkey }) => pubkey === value("agent"));
      const changed = agent.archived !== (action === "archive");
      agent.archived = action === "archive";
      return { code: 0, stdout: JSON.stringify({ agent: agent.pubkey, name: agent.name, archived: agent.archived, changed }), stderr: "" };
    }
    assert.fail("Unexpected Ghost Kitchen command " + args.join(" "));
  };
  return cli;
}

/** One plugin server process over a persistent add directory. */
function plugin(cli, directory, patch = {}) {
  cli.directory = directory;
  const handlers = {};
  const fake = { handle: (rpc, handler) => { handlers[rpc.name] = handler; } };
  const state = { job: null, busy: false, refreshed: 0, revision: "target-1", gateway: GATEWAY, ...patch };
  server.registerAgents(fake, {
    sync: async () => {},
    revision: () => state.revision,
    ready: () => true,
    gateway: () => state.gateway,
    running: () => state.busy || state.job?.phase === "running",
    setBusy: (value) => { state.busy = value; },
    setJob: (value) => { state.job = value; },
    run: (args, input) => cli.run(args, input),
    identity: async () => ({ owner: OWNER, relay: RELAY }),
    channels: () => channels,
    failure: () => "Ghost Kitchen did not complete the request. Check your access and manager connection, then retry.",
    agentsChanged: async () => { state.refreshed += 1; },
  }, server.addStore(directory));
  const rpc = (name, input = {}) => handlers[`setup.agents.${name}`]({ targetRevision: state.revision, ...input });
  const settle = async () => {
    const deadline = Date.now() + 10_000;
    while (state.job?.phase === "running" && Date.now() < deadline) await new Promise((resolve) => setTimeout(resolve, 2));
  };
  return { rpc, state, settle };
}

const adds = (cli) => cli.calls.filter(({ args }) => args[2] === "add");

test("an add saves its ID first, runs the CLI once, confirms the agent and forgets the saved add", async () => {
  const cli = fakeCli();
  const directory = join(root, "adds-happy");
  const p = plugin(cli, directory);
  assert.deepEqual(await p.rpc("add", { plan: plan() }), { accepted: true });
  await p.settle();
  assert.equal(p.state.job.phase, "done", p.state.job.message);
  const [call] = adds(cli);
  assert.match(call.args[3], /^--id=[0-9a-f-]{36}$/);
  assert.deepEqual(JSON.parse(call.input), {
    name: "dev-reviewer",
    instructions: rules.starterRoles.find(({ id }) => id === "reviewer").instructions,
    harness: "codex",
    channel_id: TEAM,
    keep_private: true,
  });
  assert.match(p.state.job.message, /^Added dev-reviewer \(cccccccc\)\. It joined #team as a private member and started there\. Its first start runs in a Sandbox/);
  assert.equal(p.state.refreshed, 1, "the agent catalog refreshes before the job ends");
  assert.deepEqual(await readdir(directory), []);
  const read = await p.rpc("read");
  assert.equal(read.pending, null);
  assert.deepEqual(read.added, { name: "dev-reviewer", pubkey: NEW, harness: "codex", channel_id: TEAM, shared: false });
  assert.ok(read.list.agents.some(({ pubkey }) => pubkey === NEW));
  assert.equal(cli.calls.filter(({ args }) => args[1] === "channel-agents").length, 0, "a private add shares nothing");
});

test("secondary membership refusal keeps a running agent retryable", async () => {
  const cli = fakeCli();
  const p = plugin(cli, join(root, "missing-channel"));
  cli.fail.add = "channel";
  await p.rpc("add", { plan: plan() });
  await p.settle();
  assert.match(p.state.job.message, /started.*pending.*#private-team/);
  assert.match(p.state.job.message, /Check the workers' posting access in Agents in channels/);
  assert.doesNotMatch(p.state.job.message, /SECRET|did not confirm its first start/);
  const { pending } = await p.rpc("read");
  assert.equal(pending.agent, NEW);
  assert.equal(pending.sent, true);
  assert.equal(adds(cli).length, 1);
  await p.rpc("add", { plan: pending.plan });
  await p.settle();
  assert.equal(p.state.job.phase, "done");
  assert.equal(adds(cli)[0].args[3], adds(cli)[1].args[3]);
});

test("sharing is part of the owner-signed add in a team channel", async () => {
  const cli = fakeCli();
  const p = plugin(cli, join(root, "adds-share"));
  await p.rpc("add", { plan: plan({ share: true }) });
  await p.settle();
  assert.equal(p.state.job.phase, "done", p.state.job.message);
  assert.equal(JSON.parse(adds(cli)[0].input).keep_private, undefined);
  assert.equal((await p.rpc("read")).added.shared, true);
  assert.equal(cli.calls.filter(({ args }) => args[1] === "channel-agents").length, 0);
});

test("a lost reply keeps the add, and a retry after a restart reuses the same ID; another plan is refused", async () => {
  const cli = fakeCli();
  const directory = join(root, "adds-lost");
  const first = plugin(cli, directory);
  cli.fail.add = "lost";
  await first.rpc("add", { plan: plan({ role: "blank", instructions: "Mine.", harness: "claude" }) });
  await first.settle();
  assert.equal(first.state.job.phase, "error");
  assert.match(first.state.job.message, /Ghost Kitchen did not confirm the add\. Retry: it reuses the same agent key/);
  assert.doesNotMatch(first.state.job.message, /SECRET|timed out/);

  // The plugin restarts; the saved add survives on disk.
  const second = plugin(cli, directory);
  const { pending } = await second.rpc("read");
  assert.equal(pending.sent, true);
  assert.match(pending.error, /did not confirm/);
  await assert.rejects(second.rpc("add", { plan: plan() }), /An add of dev-reviewer is saved on this host\. Retry it as it is, or discard it\./);
  assert.equal(adds(cli).length, 1, "a different plan never reaches the CLI");
  await second.rpc("add", { plan: pending.plan });
  await second.settle();
  assert.equal(second.state.job.phase, "done", second.state.job.message);
  const [lost, retry] = adds(cli);
  assert.equal(retry.args[3], lost.args[3], "the retry reuses the add ID");
  assert.equal(JSON.parse(retry.input).instructions, "Mine.");
  assert.equal(cli.agents.filter(({ pubkey }) => pubkey === NEW).length, 1);
  assert.deepEqual(await readdir(directory), []);
});

test("a refusal before any write keeps the add unsent, and discard says nothing was created", async () => {
  const cli = fakeCli();
  const p = plugin(cli, join(root, "adds-refused"));
  cli.fail.add = "stderr:agent_channel_ineligible: choose";
  await p.rpc("add", { plan: plan() });
  await p.settle();
  assert.equal(p.state.job.phase, "error");
  assert.match(p.state.job.message, /not an active stream or forum channel you can post in/);
  assert.doesNotMatch(p.state.job.message, /SECRET/);
  const { pending } = await p.rpc("read");
  assert.equal(pending.sent, false);
  assert.equal(pending.agent, null);
  assert.deepEqual(await p.rpc("discard"), { message: "Ghost Kitchen Setup forgot this add. Nothing was created." });
  assert.equal((await p.rpc("read")).pending, null);
});

function refusal(code, error = "user_error") {
  return JSON.stringify({
    error, retryable: false, message: "agent_channel_unknown: SECRET_RELAY_TEXT",
    agent_add: { outcome: "before_write", code },
  });
}

test("only a confirmed refusal for this attempt clears sent, using the final code for guidance", async () => {
  const cli = fakeCli();
  const p = plugin(cli, join(root, "adds-typed"));
  cli.fail.add = { code: 1, stdout: "", stderr: "agent_channel_limit: progress\n" + refusal("agent_name_taken") };
  await p.rpc("add", { plan: plan() });
  await p.settle();
  const { pending } = await p.rpc("read");
  assert.equal(pending.sent, false);
  assert.match(pending.error, /already has this name/);
  assert.doesNotMatch(pending.error, /SECRET|mentions|could not be read/);
  assert.deepEqual(adds(cli).map(call => call.args[3]), ["--id=" + pending.id]);
});

test("older CLI final errors retain preflight and journal guidance", async () => {
  for (const [label, code, stderr, sent, guidance] of [
    ["legacy-json", 1, JSON.stringify({ error: "user_error", retryable: false, message: "agent_name_taken: SECRET_RELAY_TEXT" }), false, /already has this name/],
    ["old-bundle", 2, "error: unrecognized subcommand 'agent'\n\nUsage: buzz paseo <COMMAND>", false, /Install the matching bundle/],
    ["busy", 4, JSON.stringify({ error: "error", retryable: false, message: "could not open journal lock" }), true, /unavailable or busy/],
  ]) {
    const cli = fakeCli();
    const p = plugin(cli, join(root, "adds-" + label));
    cli.fail.add = { code, stderr, stdout: "" };
    await p.rpc("add", { plan: plan() });
    await p.settle();
    const { pending } = await p.rpc("read");
    assert.equal(pending.sent, sent);
    assert.match(pending.error, guidance);
    assert.doesNotMatch(pending.error, /SECRET/);
  }
});

test("a lost result survives a restart and a later pre-write refusal under the same ID", async () => {
  const cli = fakeCli();
  const directory = join(root, "adds-lost-refused");
  const p = plugin(cli, directory);
  cli.fail.add = "lost";
  await p.rpc("add", { plan: plan() });
  await p.settle();
  const restarted = plugin(cli, directory);
  const { pending } = await restarted.rpc("read");
  assert.equal(pending.sent, true);
  assert.equal(adds(cli).length, 1);
  cli.fail.add = { code: 4, stdout: "", stderr: refusal("agent_names_unknown", "error") };
  await restarted.rpc("add", { plan: pending.plan });
  await restarted.settle();
  const { pending: saved } = await restarted.rpc("read");
  assert.equal(saved.sent, true);
  assert.equal(saved.id, pending.id);
  assert.match(saved.error, /this attempt wrote nothing/);
  assert.deepEqual(adds(cli).map(call => call.args[3]), Array(2).fill("--id=" + pending.id));
  assert.match((await restarted.rpc("discard")).message, /may have created/);
});

test("ambiguous results cannot turn a possibly sent add into a safe discard or trigger replay", async () => {
  const name = refusal("agent_name_taken");
  const legacy = { error: "user_error", message: "agent_name_taken: SECRET_RELAY_TEXT", retryable: false };
  for (const [label, code, stderr, stdout = ""] of [
    ["progress", 1, "agent_channel_limit: progress\nrelay rejected the request"],
    ["progress-usage", 2, "error: unexpected argument ignored\nrelay disconnected"],
    ["nested", 1, JSON.stringify({ ...legacy, message: "remote error: agent_name_taken: SECRET_RELAY_TEXT" })],
    ["after-publication", 1, JSON.stringify({ ...legacy, message: "agent_add_differs: this add already uses another channel" })],
    ["uncertain", 1, JSON.stringify({ ...legacy, agent_add: { outcome: "unconfirmed" } })],
    ["unknown", 1, refusal("not_a_known_code")],
    ["invalid", 1, JSON.stringify({ ...legacy, agent_add: null })],
    ["truncated", 1, name.slice(0, -2)],
    ["retryable", 1, JSON.stringify({ ...JSON.parse(name), retryable: true })],
    ["wrong-error", 1, refusal("agent_name_taken", "error")],
    ["wrong-exit", 4, name],
    ["signal", null, name],
    ["empty-success", 0, name],
    ["partial-output", 1, name, '{"agents":'],
  ]) {
    const cli = fakeCli();
    const p = plugin(cli, join(root, "adds-" + label));
    cli.fail.add = { code, stderr, stdout };
    await p.rpc("add", { plan: plan() });
    await p.settle();
    const { pending } = await p.rpc("read");
    assert.equal(pending.sent, true, label);
    assert.doesNotMatch(pending.error, /SECRET|wrote nothing|already has this name|64 channels/, label);
    assert.equal(adds(cli).length, 1, label);
    assert.match((await p.rpc("discard")).message, /may have created/, label);
  }
});

test("an agent created but not started is named by key, and discard says it stays", async () => {
  const cli = fakeCli();
  const p = plugin(cli, join(root, "adds-undeployed"));
  cli.fail.add = "undeployed";
  await p.rpc("add", { plan: plan() });
  await p.settle();
  assert.equal(p.state.job.phase, "error");
  assert.match(p.state.job.message, /^dev-reviewer \(cccccccc\) was created, but your Sandbox manager did not confirm its first start\. Retry: it reuses the same agent\.$/);
  const { pending } = await p.rpc("read");
  assert.equal(pending.agent, NEW);
  const { message } = await p.rpc("discard");
  assert.match(message, /dev-reviewer \(cccccccc\) stays: its key on this host, its profile and listing/);
  assert.match(message, /listed in Your agents, where you can archive it/);
});

test("a duplicate name, an unreadable agent list or a missing gateway is refused before anything is saved", async () => {
  const cli = fakeCli();
  const directory = join(root, "adds-checked");
  const p = plugin(cli, directory);
  await assert.rejects(p.rpc("add", { plan: plan({ name: "ADA" }) }), /Ada \(aaaaaaaa\) already uses this name/);
  cli.fail.list = true;
  await assert.rejects(p.rpc("add", { plan: plan() }), /could not be read, so the name cannot be checked/);
  const read = await p.rpc("read");
  assert.equal(read.list, null, "a failed read is unknown, not empty");
  const noGateway = plugin(cli, directory, { gateway: null });
  await assert.rejects(noGateway.rpc("add", { plan: plan() }), /Complete daemon setup and gateway admission first/);
  assert.equal(adds(cli).length, 0);
  await assert.rejects(readdir(directory), /ENOENT/);
});

test("an unreadable saved add still lists your agents and offers only Discard", async () => {
  const cli = fakeCli();
  const directory = join(root, "adds-unreadable");
  const p = plugin(cli, directory);
  cli.fail.add = "lost";
  await p.rpc("add", { plan: plan() });
  await p.settle();
  const [file] = await readdir(directory);
  await writeFile(join(directory, file), "{not json", { mode: 0o600 });
  const read = await p.rpc("read");
  assert.equal(read.unreadable, true);
  assert.equal(read.pending, null);
  assert.ok(read.list.agents.length > 0, "the agents are still listed");
  await assert.rejects(p.rpc("add", { plan: plan({ name: "other" }) }), /could not be read\. Discard it to start again/);
  const { message } = await p.rpc("discard");
  assert.match(message, /could not be read\. An agent it created stays and is listed in Your agents/);
  assert.equal((await p.rpc("read")).unreadable, false);
});

test("a saved add whose starter role this bundle no longer offers is refused before the CLI runs", async () => {
  const cli = fakeCli();
  const directory = join(root, "adds-retired-role");
  const p = plugin(cli, directory);
  cli.fail.add = "stderr:agent_channel_unknown: retry";
  await p.rpc("add", { plan: plan() });
  await p.settle();
  const [file] = await readdir(directory);
  const saved = JSON.parse(await readFile(join(directory, file), "utf8"));
  saved.pending.plan.role = "retired-role";
  await writeFile(join(directory, file), JSON.stringify(saved), { mode: 0o600 });
  await assert.rejects(p.rpc("add", { plan: saved.pending.plan }), /role is not offered by this Ghost Kitchen Setup bundle/);
  assert.equal(adds(cli).length, 1);
});

test("archive and unarchive run as jobs with fixed words, and refusals never show relay text", async () => {
  const cli = fakeCli();
  const p = plugin(cli, join(root, "archive"));
  await p.rpc("archive", { agent: ADA, archived: true });
  await p.settle();
  assert.equal(p.state.job.message, "Archived Ada (aaaaaaaa). Pickers that read the relay's archive hide it; it keeps running, posting, its channels, sharing and registration.");
  assert.deepEqual(cli.calls.at(-1).args, ["paseo", "agent", "archive", `--agent=${ADA}`]);
  await p.rpc("archive", { agent: ADA, archived: true });
  await p.settle();
  assert.match(p.state.job.message, /^Already archived: Ada/);
  await p.rpc("archive", { agent: ADA, archived: false });
  await p.settle();
  assert.equal(p.state.job.message, "Unarchived Ada (aaaaaaaa). Pickers show it again.");
  for (const [marker, words] of [
    ["agent_not_owned", /not one of your agents/],
    ["agent_is_owner", /Your own key cannot be archived/],
    ["agent_is_gateway", /A gateway key cannot be archived/],
    ["archive_state_unknown", /could not be read, so nothing was changed/],
    ["archive_unconfirmed", /accepted the request, but its archive list does not show the change yet/],
    ["relay rejected event", /Ghost Kitchen did not confirm the change\. Refresh Your agents/],
  ]) {
    cli.fail.archive = marker;
    await p.rpc("archive", { agent: ADA, archived: true });
    await p.settle();
    assert.equal(p.state.job.phase, "error", marker);
    assert.match(p.state.job.message, words, marker);
    assert.doesNotMatch(p.state.job.message, /SECRET/, marker);
  }
});

function harness(props = {}) {
  const calls = [];
  const call = (method) => (input) => {
    let resolve, reject;
    const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
    calls.push({ method, input, resolve, reject });
    return promise;
  };
  const current = { targetRevision: "target-1", blocked: false, job: null, channels, ...props };
  const controller = view.startAgents({ read: call("read"), add: call("add"), discard: call("discard"), archive: call("archive") }, current);
  const configure = (patch = {}) => { Object.assign(current, patch); controller.configure({ ...current }); };
  const last = (method) => calls.findLast((entry) => entry.method === method);
  const count = (method) => calls.filter((entry) => entry.method === method).length;
  const answer = async (method, value) => { last(method).resolve(value); await flush(); };
  const fail = async (method, message = "refused") => { last(method).reject(new Error(message)); await flush(); };
  const state = () => controller.getSnapshot();
  return { controller, calls, configure, last, count, answer, fail, state, canAdd: props.canAdd ?? true, channels: current.channels };
}

// Expand hook-free function components and fragments into plain nodes.
function render(h) {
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
  walk(expand(view.AgentsView({ snapshot: h.state(), controller: h.controller, channels: h.channels, canAdd: h.canAdd })));
  return {
    nodes,
    toggle: (label) => nodes.find(({ type, props }) => type === "SettingsSwitch" && props.label === label),
    text: nodes.map(({ props }) => [props.label, props.hint, props.error].filter(Boolean).join(" ")).join("\n"),
    action: (actionLabel) => nodes.find(({ type, props }) => type === "SettingsAction" && props.actionLabel === actionLabel),
    select: (label) => nodes.find(({ type, props }) => type === "SettingsSelect" && props.label === label),
    input: (label) => nodes.find(({ type, props }) => type === "SettingsInput" && props.label === label),
  };
}

const data = (agents = [record(ADA, "Ada"), record(OLD, "Ada", { archived: true, registered: false, channels: 3 }), record(NEW, "Unknown", { archived: null })]) =>
  ({ list: list(agents), pending: null, added: null });

test("archive is confirmed by name and full key with its real effects, and unknown state cannot be changed", async () => {
  const h = harness();
  assert.equal(h.count("read"), 1);
  await h.answer("read", data());
  let ui = render(h);
  const options = ui.select("Agent").props.options.map(({ label }) => label);
  assert.deepEqual(options.slice(1), ["Ada (aaaaaaaa)", "Ada (bbbbbbbb) · archived", "Unknown · archive state unknown"]);
  ui.select("Agent").props.onValueChange(NEW);
  ui = render(h);
  assert.equal(ui.action("Archive…").props.disabled, true, "unknown archive state is never changed");
  ui.select("Agent").props.onValueChange(OLD);
  ui = render(h);
  assert.match(ui.text, new RegExp(`Key ${OLD}\\. In 3 channels\\. Registered with your Sandbox manager: no\\.`));
  ui.action("Unarchive…").props.onPress();
  ui = render(h);
  assert.match(ui.text, new RegExp(`Unarchive Ada, key ${OLD}\\?`));
  assert.match(ui.text, /Nothing else changes/);
  ui.action("Cancel").props.onPress();
  ui.select("Agent").props.onValueChange(ADA);
  render(h).action("Archive…").props.onPress();
  ui = render(h);
  assert.match(ui.text, new RegExp(`Archive Ada, key ${ADA}\\?`));
  assert.match(ui.text, /It does not stop Ada: it can still post, mentions still start it in a Sandbox/);
  await ui.action("Archive Ada (aaaaaaaa)").props.onPress();
  assert.deepEqual(h.last("archive").input, { targetRevision: "target-1", agent: ADA, archived: true });
  await h.answer("archive", { accepted: true });
  assert.equal(h.state().awaitingJob, true);
  h.configure({ job: { phase: "running", message: "Archiving the agent…", serial: 1 }, blocked: true });
  h.configure({ job: { phase: "done", message: "Archived", serial: 2 }, blocked: false });
  assert.equal(h.count("read"), 2, "the job's end re-reads the relay");
});

test("a fast job that repeats the last job's words ends the wait at its new serial", async () => {
  const done = (serial) => ({ phase: "done", message: "Archived Ada (aaaaaaaa).", serial });
  const h = harness({ job: done(1) });
  await h.answer("read", data());
  h.controller.select(ADA);
  h.controller.toggleArchive();
  void h.controller.confirmArchive();
  await h.answer("archive", { accepted: true });
  // A poll in flight before the job started reports the same state.
  h.configure();
  h.configure({ job: done(1) });
  assert.equal(h.state().awaitingJob, true);
  assert.equal(h.count("read"), 1);
  // The job ran and ended between two polls with the same words.
  h.configure({ job: done(3) });
  assert.equal(h.state().awaitingJob, false);
  assert.equal(h.count("read"), 2);
});

test("an action whose job end is seen before its accepted reply still ends the wait", async () => {
  const done = (serial) => ({ phase: "done", message: "Archived Ada (aaaaaaaa).", serial });
  const h = harness({ job: done(1) });
  await h.answer("read", data());
  h.controller.select(ADA);
  h.controller.toggleArchive();
  void h.controller.confirmArchive();
  // Status reports the job's end before the reply that accepts the archive.
  h.configure({ job: done(3) });
  await h.answer("archive", { accepted: true });
  assert.equal(h.state().awaitingJob, true);
  h.configure({ job: done(3) });
  assert.equal(h.state().awaitingJob, false);
  assert.equal(h.count("read"), 2);
});

test("another section's job that ends with the same words as the last still re-reads", async () => {
  const done = (serial) => ({ phase: "done", message: "Applied 1 channel change.", serial });
  const h = harness({ job: done(1) });
  await h.answer("read", data());
  h.configure({ job: done(1) });
  assert.equal(h.count("read"), 1, "the same job state is not a new end");
  h.configure({ job: done(3) });
  assert.equal(h.count("read"), 2, "a job that ran unseen between two polls still ends");
});

test("a failed read shows unknown, never an empty list", async () => {
  const h = harness();
  await h.fail("read");
  assert.match(render(h).text, /Your agents: unknown\./);
  h.controller.refresh();
  await h.answer("read", { list: null, pending: null, added: null });
  const ui = render(h);
  assert.match(ui.text, /Your agents: unknown\./);
  assert.equal(ui.select("Agent"), undefined);
  assert.doesNotMatch(ui.text, /No agents were found/);
});

test("the add form reviews before applying, refuses duplicates, and a saved add offers retry or discard", async () => {
  const h = harness();
  await h.answer("read", data());
  let ui = render(h);
  ui.input("Name").props.onChangeText("ada");
  ui.select("Channel for its first start").props.onValueChange(TEAM);
  render(h).action("Review").props.onPress();
  assert.match(h.state().notice.message, /Ada \(aaaaaaaa\) already uses this name/);
  render(h).input("Name").props.onChangeText("dev-helper");
  render(h).select("Role").props.onValueChange("blank");
  ui = render(h);
  const instructions = ui.nodes.find(({ type, props }) => type === "TextInput" && props.accessibilityLabel === "Instructions for the new agent");
  instructions.props.onChangeText("Help with docs.");
  render(h).select("Harness").props.onValueChange("claude");
  render(h).action("Review").props.onPress();
  ui = render(h);
  assert.match(ui.text, /Review: add dev-helper/);
  assert.match(ui.text, /adds it to #team, posts a welcome there that mentions it, and starts it once in that thread with your Sandbox manager\. It also joins your other active stream and forum channels where you can post\. In each channel it joins, members can invoke dev-helper and its configured tools\./);
  assert.match(ui.text, /Role: Blank role, with your own instructions\. Harness: Claude\. Instructions: Help with docs\./);
  assert.match(ui.text, /within about two minutes/);
  await ui.action("Add dev-helper").props.onPress();
  assert.deepEqual(h.last("add").input.plan, { name: "dev-helper", role: "blank", instructions: "Help with docs.", harness: "claude", channel_id: TEAM, share: true });
  await h.answer("add", { accepted: true });
  h.configure({ job: { phase: "running", message: "Adding", serial: 1 }, blocked: true });
  h.configure({ job: { phase: "error", message: "lost", serial: 2 }, blocked: false });
  const saved = { id: "33333333-3333-4333-8333-333333333333", plan: h.last("add").input.plan, sent: true, agent: null, error: "Ghost Kitchen did not confirm the add." };
  await h.answer("read", { ...data(), pending: saved });
  ui = render(h);
  assert.match(ui.text, /An add of dev-helper in #team is saved on this host\./);
  assert.match(ui.text, /An attempt may have started\. Retry reuses the same agent key/);
  assert.equal(ui.input("Name"), undefined, "a saved add cannot be edited");
  await ui.action("Retry add").props.onPress();
  assert.deepEqual(h.last("add").input.plan, saved.plan);
  await h.fail("add", "A Ghost Kitchen request is already running.");
  await h.answer("read", { ...data(), pending: saved });
  await render(h).action("Discard").props.onPress();
  await h.answer("discard", { message: "Ghost Kitchen Setup forgot this add. An attempt may have created dev-helper." });
  assert.equal(h.state().notice.message, "Ghost Kitchen Setup forgot this add. An attempt may have created dev-helper.");
});

test("new agents are shared by default and can be kept private", async () => {
  const SOLO = "44444444-4444-4444-8444-444444444444";
  const h = harness({ channels: [{ channel_id: TEAM, name: "team", solo: false }, { channel_id: SOLO, name: "mine", solo: true }] });
  await h.answer("read", data());
  render(h).input("Name").props.onChangeText("dev-helper");
  render(h).select("Channel for its first start").props.onValueChange(SOLO);
  let ui = render(h);
  assert.equal(ui.toggle("Add to all my channels").props.value, true);
  const toggle = ui.toggle("Share in the channels it joins");
  assert.equal(toggle.props.value, true, "shared by default");
  assert.match(toggle.props.hint, /members can invoke it and its configured tools/);
  ui.action("Review").props.onPress();
  ui = render(h);
  assert.match(ui.text, /In each channel it joins, members can invoke dev-helper and its configured tools/);
  await ui.action("Add dev-helper").props.onPress();
  assert.equal(h.last("add").input.plan.share, true);
  await h.answer("add", { accepted: true });

  // Turned off, the agent stays private.
  const off = harness({ channels: h.channels });
  await off.answer("read", data());
  render(off).input("Name").props.onChangeText("dev-helper");
  render(off).select("Channel for its first start").props.onValueChange(SOLO);
  render(off).toggle("Add to all my channels").props.onValueChange(false);
  render(off).toggle("Share in the channels it joins").props.onValueChange(false);
  assert.match(render(off).toggle("Share in the channels it joins").props.hint, /^Private: only you can invoke it/);
  render(off).action("Review").props.onPress();
  await render(off).action("Add dev-helper").props.onPress();
  assert.equal(off.last("add").input.plan.share, false);
  assert.equal(off.last("add").input.plan.firstChannelOnly, true);

  for (const channel of [
    h.channels[0],
    { channel_id: TEAM, name: "team", private: false, solo: false },
    { channel_id: TEAM, name: "team", solo: null },
  ]) {
    const other = harness({ channels: [channel] });
    await other.answer("read", data());
    render(other).select("Channel for its first start").props.onValueChange(TEAM);
    assert.equal(render(other).toggle("Share in the channels it joins").props.value, true);
    assert.equal(view.formPlan(other.state().form).share, true);
  }
});

test("an unreadable saved add hides the form and offers Discard", async () => {
  const h = harness();
  await h.answer("read", { ...data(), unreadable: true });
  let ui = render(h);
  assert.match(ui.text, /A saved add on this host could not be read\./);
  assert.equal(ui.action("Review"), undefined);
  assert.ok(ui.select("Agent"), "archive stays available");
  await ui.action("Discard").props.onPress();
  assert.equal(h.last("discard").method, "discard");
  await h.answer("discard", { message: "Ghost Kitchen Setup forgot the saved add, which could not be read." });
  ui = render(h);
  assert.ok(ui.action("Review"));
});

test("without an admitted gateway the add form is replaced by a pointer, and archive still works", async () => {
  const h = harness({ canAdd: false });
  await h.answer("read", data());
  const ui = render(h);
  assert.match(ui.text, /Complete daemon setup and gateway admission above to add an agent\./);
  assert.equal(ui.action("Review"), undefined);
  assert.ok(ui.select("Agent"));
});

test("every action has one visible label", async () => {
  const h = harness();
  await h.answer("read", { ...data(), added: { name: "dev-helper", pubkey: NEW, harness: "codex", channel_id: TEAM } });
  h.controller.select(ADA);
  h.controller.toggleArchive();
  const ui = render(h);
  const actions = ui.nodes.filter(({ type }) => type === "SettingsAction");
  assert.ok(actions.length >= 3);
  for (const { props } of actions) {
    assert.ok(props.label && props.actionLabel, JSON.stringify(props));
    assert.notEqual(props.label, props.actionLabel);
  }
  assert.equal(new Set(actions.map(({ props }) => props.actionLabel)).size, actions.length);
  assert.match(ui.text, /Added dev-helper \(cccccccc\) with Codex\./);
  assert.match(ui.text, /use Agents in channels below/);
});
