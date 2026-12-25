import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { execFile, spawn } from "node:child_process";
import { once } from "node:events";
import { cp, mkdir, mkdtemp, readFile, rename, rm, symlink, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { test } from "node:test";
import { waitForDaemon } from "./test-daemon-helper.mjs";

// Install Paseo and the matching @getpaseo/client under PASEO_TEST_PREFIX.
const prefix = process.env.PASEO_TEST_PREFIX;
const load = createRequire(
  prefix ? join(prefix, "package.json") : import.meta.url,
);
const { createHostClient } = await import(
  load.resolve("@getpaseo/client/node")
);
const paseocli = prefix
  ? join(prefix, "node_modules", ".bin", "paseo")
  : "paseo";
const exec = promisify(execFile);
// Both daemon fixtures run the current executable as node. On Paseo Desktop that executable is Electron.
const electronEnv = process.env.ELECTRON_RUN_AS_NODE
  ? { ELECTRON_RUN_AS_NODE: "1", LD_LIBRARY_PATH: process.env.LD_LIBRARY_PATH ?? "" }
  : {};
const channel = "a1111111-1111-4111-8111-111111111111";
const second = "a2222222-2222-4222-8222-222222222222";
const third = "a3333333-3333-4333-8333-333333333333";

test("published starter snapshot remains JSON and matches the plugin copy", async () => {
  const publicSnapshot = await readFile(new URL("../teams/starter.team.json", import.meta.url), "utf8");
  const pluginSnapshot = await readFile(new URL("./shared/starter.team.json", import.meta.url), "utf8");
  assert.deepEqual(JSON.parse(publicSnapshot), JSON.parse(pluginSnapshot));
});

async function until(read, ready, context = "Ghost Kitchen Setup") {
  const deadline = performance.now() + 20_000;
  while (performance.now() < deadline) {
    const value = await read();
    if (ready(value)) return value;
    await delay(50);
  }
  assert.fail(`Timed out waiting for ${context}`);
}

function fixture() {
  const assert = require("node:assert/strict");
  const fs = require("node:fs");
  const [format, json, command, action, ...rest] = process.argv.slice(2);
  assert.match(process.argv[1], /buzz-setup-cli-[^/]+\/buzz$/);
  const key = process.env.BUZZ_PRIVATE_KEY;
  assert.match(key, /^[a-f0-9]{64}$/);
  assert.ok(!rest.includes(key));
  assert.deepEqual([format, json], ["--format", "json"]);
  const path = process.env.FIXTURE;
  const state = JSON.parse(fs.readFileSync(path));
  const input = fs.readFileSync(0, "utf8");
  const flag = (name) =>
    rest.find((arg) => arg.startsWith("--" + name + "="))?.split("=")[1];
  const print = (value) => console.log(JSON.stringify(value));
  // The harness and the CLI read each other's updates during pairing and refresh.
  // Publish complete snapshots so neither can read a truncated JSON file.
  const save = () => {
    const next = path + "." + process.pid;
    fs.writeFileSync(next, JSON.stringify(state));
    fs.renameSync(next, path);
  };
  // The CLI derives the owner public key locally (`buzz paseo identity`).
  if (command === "paseo" && action === "identity" && state.holdIdentity) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, state.holdIdentity);
  if (command === "paseo" && action === "identity") { const ecdh = require("node:crypto").createECDH("secp256k1"); ecdh.setPrivateKey(process.env.BUZZ_PRIVATE_KEY, "hex"); print({ pubkey: ecdh.getPublicKey("hex", "compressed").slice(2) }); process.exit(0); }
  if (command === "paseo" && action === "onboarding") {
    if (state.slowRefresh) while (JSON.parse(fs.readFileSync(path)).slowRefresh) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 50);
    if (state.failRefreshOnce) {
      state.failRefreshOnce = false; save();
      console.error("fixture onboarding read failed"); process.exit(2);
    }
    if (!state.ownerAdmitted) {
      console.error('{"message":"relay_membership_required"}');
      process.exit(3);
    }
    // Admission is reported only for the gateway asked about.
    const asked = rest.find((arg) => arg.startsWith("--gateway="))?.slice(10);
    print({ channels: state.channels, agents: state.agents, gateway_admitted: asked ? state.gatewayAdmitted && (!state.enrolledGateway || asked === state.enrolledGateway) : null });
  } else if (action === "renew-gateway") {
    assert.equal(input, "");
    assert.deepEqual(rest, []);
    fs.appendFileSync(path + ".renewals", JSON.stringify({
      manager: process.env.BUZZ_MANAGER_PUBKEY, pid: process.pid,
    }) + "\n");
    if (state.holdRenewalFor === process.env.BUZZ_MANAGER_PUBKEY) {
      setTimeout(() => process.exit(4), 60_000);
    } else {
      print({ status: "current", expires_at: 1_800_000_000 });
    }
  } else if (action === "profile") {
    if (state.failProfile) { console.error("fixture manager read failed"); process.exit(2); }
    print({ stored: true, gateway_pubkey: state.enrolledGateway ?? null, github_login: "ada-fixture", git_name: "Ada Fixture", git_email: "ada@example.test", github_token: true, git_signing_key: true,
      via_profile: true, op_token: true, codex_login: state.loginEnrolled ?? null,
      models: ["codex_access_token"] });
  } else if (action === "login") {
    assert.equal(process.env.BUZZ_RELAY_URL.replace(/\/+$/, ""), "wss://relay.example.invalid");
    assert.equal(process.env.BUZZ_MANAGER_PUBKEY, "5555555555555555555555555555555555555555555555555555555555555555");
    assert.ok(rest.includes("--credential-stdout"));
    assert.match(process.env.BUZZ_SETUP_CODEX_EXECUTABLE, /buzz-setup-cli-[^/]+\/codex$/);
    assert.match(process.env.BUZZ_SETUP_CODEX_HOME, /buzz-setup-cli-[^/]+\/codex-home$/);
    state.loginCalls = (state.loginCalls ?? 0) + 1; save();
    console.error("Open https://auth.openai.com/codex/device and enter ABCD-EFGH.");
    const complete = () => print({ auth_mode: "chatgpt", tokens: { id_token: "SYNTHETIC_ID", access_token: "SYNTHETIC_ACCESS", refresh_token: "SYNTHETIC_ONLY", account_id: "SYNTHETIC_ACCOUNT" } });
    if (state.holdLogin) setTimeout(complete, 10_000); else complete();
  } else if (action === "registered-settings") {
    // Stands in for the manager's registration store: a desktop-created
    // agent that the onboarding journal (state.agents) never lists.
    const agent = flag("agent");
    const operation = rest.find(value => ["list", "show", "apply"].includes(value));
    state.registered ??= { agent: "d1".repeat(32), revision: "1", settings: { runtime:"codex", model:null, effort:null, instructions:"Desktop-created fixture" }, recovery: null };
    if (operation === "list") {
      assert.equal(agent, undefined);
      print({ agents: [{ agent: state.registered.agent, name: "Desktop Scout" }], truncated: false });
    } else {
      assert.equal(agent, state.registered.agent);
      if (operation === "apply") {
        const change = JSON.parse(input);
        if (change.revision !== state.registered.revision) { console.error("agent_settings_conflict"); process.exit(1); }
        assert.deepEqual(Object.keys(change.settings).sort(), ["effort","instructions","model","runtime"]);
        state.registered = { agent, revision:String(Number(state.registered.revision)+1), settings:change.settings, recovery: null }; save();
      }
      print(state.registered);
    }
  } else if (action === "work-accounts") {
    // Stands in for the manager's browser sign-in. Records argv and stdin
    // so the test can show where a pasted code travels.
    (state.accountCalls ??= []).push({ args: rest, input }); save();
    const request = JSON.parse(input || "{}");
    if (rest[0] === "enable-codex" && request.revision === "3") {
      console.error(JSON.stringify({ error: "error", message: "work_account_busy", retryable: false,
        work_account: { outcome: "refused", code: "invalid_work_accounts" } }));
      process.exit(4);
    }
    if (rest[0] === "enable-codex") print({ enabled:true, revision:"5",
      accounts:[{ id:request.account, provider:"codex", alias:"B", org:null, status:"ready", token:true }] });
    else if (rest[0] === "signin") print({ account: request.account, attempt: "pod-uid-1", state: "starting", needs_code: false });
    else if (rest[0] === "signin-status") print({ account: request.account, attempt: "pod-uid-1", state: "waiting_for_code", needs_code: true, url: "https://claude.com/cai/oauth/authorize?state=s" });
    else if (rest[0] === "signin-code") print({ account: request.account, attempt: request.attempt, state: "verifying", needs_code: false });
    else if (rest[0] === "signin-cancel") print({ account: request.account, state: "cancelled" });
    else process.exit(2);
  } else if (action === "agent-settings") {
    assert.equal(process.env.FEATURE_FLAG, undefined, "remote agent environment must never configure the personal-host helper");
    const agent = flag("agent");
    if (!state.agents.some(value => value.pubkey === agent)) { console.error("original enrolled host's journal and agent signer required"); process.exit(1); }
    const operation = rest.find(value => ["show", "save", "prepare", "apply"].includes(value));
    const defaults = { runtime: "codex", model: null, effort: null, fast: false, instructions: "Fixture instructions", environment: {} };
    state.editor ??= { pubkey: agent, name: "Fixture agent", revision: 0, desired: defaults, applied: defaults, known: true, pending: false };
    if (operation === "save") {
      const value = JSON.parse(input);
      if (value.revision !== state.editor.revision) { console.error("settings changed"); process.exit(1); }
      state.editor.desired = value.settings; state.editor.revision++; save();
    }
    if (operation === "show") { state.editorReads = (state.editorReads ?? 0) + 1; save(); }
    if (operation === "prepare") {
      if (Number(flag("revision")) !== state.editor.revision) { console.error("settings changed"); process.exit(1); }
      state.editor.pending = true; save();
      print({ prepared: true, already_applied: false, settings: state.editor });
    } else if (operation === "apply") {
      state.editor.pending = false;
      if (Number(flag("revision")) !== state.editor.revision) { console.error("settings changed"); process.exit(1); }
      state.editor.applied = state.editor.desired; save();
      const result = { applied: true, settings: state.editor, paseo_sync: null };
      if (state.holdEditorApply) setTimeout(() => print(result), 250); else print(result);
    } else if (state.holdEditorRead) {
      // Two reads running at once would both hold this lock.
      const lock = path + ".read-lock";
      try { fs.mkdirSync(lock); } catch { fs.writeFileSync(path + ".overlap", ""); }
      setTimeout(() => { fs.rmSync(lock, { recursive: true, force: true }); print(state.editor); }, 250);
    } else print(state.editor);
  } else if (action === "setup") {
    state.setupCalls = (state.setupCalls ?? 0) + 1; save();
    assert.ok(rest.includes("--retain-gateway-renewal"));
    assert.ok(rest.includes("--input-stdin"));
    assert.ok(rest.includes("--inline-via"));
    assert.ok(rest.includes("--skip-channel-sharing"));
    const credentials = JSON.parse(input);
    if (state.refuseSetup) {
      delete state.refuseSetup; save();
      console.error("Error: enter only one of codex_access_token and openai_api_key"); process.exit(1);
    }
    if (credentials.codex_login) {
      assert.equal(process.env.BUZZ_RELAY_URL.replace(/\/+$/, ""), "wss://relay.example.invalid");
      assert.equal(process.env.BUZZ_MANAGER_PUBKEY, "5555555555555555555555555555555555555555555555555555555555555555");
      assert.equal(credentials.codex_login_relay, process.env.BUZZ_RELAY_URL.replace(/\/+$/, ""));
      assert.equal(credentials.codex_login_manager, process.env.BUZZ_MANAGER_PUBKEY);
      const crypto = require("node:crypto");
      const identity = crypto.createECDH("secp256k1"); identity.setPrivateKey(Buffer.from(key, "hex"));
      assert.equal(credentials.codex_login_owner, identity.getPublicKey(null, "compressed").subarray(1).toString("hex"));
      assert.equal(JSON.parse(credentials.codex_login).tokens.refresh_token, "SYNTHETIC_ONLY");
      assert.ok(!rest.join(" ").includes("SYNTHETIC_ONLY"));
      state.loginEnrolls = (state.loginEnrolls ?? 0) + 1; state.loginEnrolled = true; save();
    }
    if (credentials.disconnect_chatgpt === "yes") { state.loginEnrolled = false; save(); }
    if (state.expectedCredentials) {
      assert.ok(rest.includes("--update"));
      assert.deepEqual(credentials, state.expectedCredentials);
      delete state.expectedCredentials; save();
    }
    state.enrolledGateway = "d".repeat(64); save();
    const reportedAdmission = state.gatewayAdmitted;
    if (state.revokeAfterSetup) { state.revokeAfterSetup = false; state.gatewayAdmitted = false; save(); }
    if (state.failAfterSetup) { state.failAfterSetup = false; state.failRefreshOnce = true; save(); }
    if (state.pendingAfterSetup) { state.pendingAfterSetup = false; state.ownerAdmitted = false; save(); }
    print({
      signing_key_to_add: "ssh-ed25519 PUBLIC_FIXTURE",
      gateway_pubkey: "d".repeat(64),
      channels: { admitted: reportedAdmission },
    });
  } else if (action === "pairing") {
    assert.ok(rest.includes("--expected-gateway=" + "d".repeat(64)));
    assert.ok(rest.includes("--link-json"));
    state.pairings = (state.pairings ?? 0) + 1; save();
    if (state.holdPairing) while (JSON.parse(fs.readFileSync(path)).holdPairing) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 50);
    // A 21 x 21 module pattern stands in for the CLI's QR code.
    print({ link: "https://local.example/#connect=fixture", qr: Array.from({ length: 21 }, (_, y) => (y % 2 ? "01" : "10").repeat(10) + "1") });
  } else if (action === "import-team") {
    assert.ok(rest.includes("--name-prefix=ada-dev"));
    state.firstChannelOnly = rest.includes("--first-channel-only");
    state.keepPrivate = rest.includes("--keep-private");
    const snapshot = JSON.parse(input);
    assert.equal(snapshot.members.length, 7);
    assert.ok(
      snapshot.members.every(
        (member) => member.definition.runtime === "claude",
      ),
    );
    assert.deepEqual(snapshot.members.map(({ definition }) => [definition.name, definition.model, definition.effort]), [
      ["manager", "claude-opus-5-5", "medium"],
      ["builder", "claude-opus-5-5", "medium"],
      ["parallel-builder", "claude-opus-5-5", "medium"],
      ["quality", "claude-opus-5-5", "high"],
      ["security", "claude-opus-5-5", "high"],
      ["reviewer", "claude-opus-5-5", "medium"],
      ["second-opinion", "claude-opus-5-5", "high"],
    ]);
    state.agents = snapshot.members.map(({ profile }, index) => ({
      pubkey: (index + 1).toString().repeat(64),
      name: "ada-dev-" + profile.displayName,
      deployed: true,
      harness: "claude",
    }));
    save();
    // The team channel the import created or resumed.
    print({ channel_id: state.channels[0].channel_id, agents: state.agents, failed: [], warnings: [] });
  } else if (action === "workspace" && rest[0] === "list") {
    const workspaces = state.workspaces.map((workspace) => ({ name: workspace.slug, sources: [], created_at: 1, ...workspace }));
    print(rest.includes("--with-archived") ? { workspaces, on_archived_channels: [] } : workspaces);
  } else if (action === "workspace" && rest[0] === "create") {
    const slug = flag("slug");
    // Named by the owner, never by the channel UUID.
    assert.equal(slug, flag("name").toLowerCase().replace(/[^a-z0-9]+/g, "-"));
    assert.equal(flag("gateway"), "d".repeat(64));
    const sources = rest.filter((arg) => arg.startsWith("--source=")).map((arg) => arg.slice("--source=".length));
    const same = state.workspaces.find((workspace) => workspace.slug === slug);
    if (same) {
      // An identical create is unchanged, as the CLI reports it.
      assert.equal(same.channel, flag("channel"));
      print({ accepted: true, unchanged: true });
      return;
    }
    state.workspaces.push({ slug, name: flag("name"), channel: flag("channel"), directory: slug, sources });
    state.creates += 1;
    save();
    // Simulate an accepted create whose reply was lost.
    if (state.loseCreateReply) process.exit(2);
    print({ accepted: true });
  } else if (action === "workspace" && rest[0] === "prepare") {
    const workspace = state.workspaces.find(
      ({ slug }) => slug === flag("slug"),
    );
    assert.equal(workspace.channel, flag("channel"));
    assert.equal(flag("gateway"), "d".repeat(64));
    if (flag("agent")) assert.equal(flag("agent"), "2".repeat(64));
    print({ ...workspace, shared: rest.includes("--share-agent") });
  } else if (command === "agents" && action === "share") {
    assert.equal(rest[0], "2".repeat(64));
    assert.equal(flag("channel"), state.channels[0].channel_id);
    state.shares += 1;
    save();
    print({ accepted: true });
  } else {
    assert.fail("Unexpected Ghost Kitchen command");
  }
}

test(
  "installed Paseo plugin gates admission, deploys a starter team and reuses workspaces",
  { timeout: 120_000 },
  async (t) => {
    const home = await mkdtemp(join(tmpdir(), "buzz-onboarding-"));
    const statePath = join(home, "fixture.json");
    const state = () => readFile(statePath, "utf8").then(JSON.parse);
    const update = async (value) => {
      const next = statePath + "." + process.pid;
      await writeFile(next, JSON.stringify(value));
      await rename(next, statePath);
    };
    await update({
      ownerAdmitted: false,
      gatewayAdmitted: false,
      agents: [],
      creates: 0,
      loseCreateReply: true,
      shares: 0,
      workspaces: [
        { slug: "Backend Team", channel, directory: "_f4242a58c5b908aa" },
      ],
      channels: [
        { channel_id: channel, name: "Backend", solo: false, people: 2 },
        { channel_id: second, name: "運".repeat(90) },
        { channel_id: third, name: "Platform" },
      ],
    });
    const bundle = join(home, "permanent bundle with spaces");
    await cp(fileURLToPath(new URL(".", import.meta.url)), bundle, { recursive: true });
    await mkdir(join(bundle, "bin"));
    // The fixture stands in for the native Ghost Kitchen CLI, which never runs on
    // Electron's Node; PASEO_TEST_CLI_NODE gives it a Node with secp256k1 there.
    const helper = `#!${process.env.PASEO_TEST_CLI_NODE ?? process.execPath}\n(${fixture})();\n`;
    await writeFile(join(bundle, "bin/buzz"), helper, { mode: 0o700 });
    const codexHelper = "#!/bin/sh\nexit 99\n";
    await writeFile(join(bundle, "bin/codex"), codexHelper, { mode: 0o700 });
    await writeFile(join(bundle, "shared/release.json"), JSON.stringify({
      sourceRevision: "a".repeat(40),
      binarySha256: createHash("sha256").update(helper).digest("hex"),
      codexSha256: createHash("sha256").update(codexHelper).digest("hex"),
      platform: process.platform, arch: process.arch,
    }));

    const listener = createServer().listen(0, "127.0.0.1");
    await once(listener, "listening");
    const host = "127.0.0.1:" + listener.address().port;
    listener.close();
    const pathOnlyNode = join(home, "path-only-node");
    await mkdir(pathOnlyNode);
    await symlink(process.execPath, join(pathOnlyNode, "node"));
    await writeFile(join(pathOnlyNode, "codex"), "#!/bin/sh\nprintf 'codex-cli 0.174.0\\n'\n", { mode: 0o700 });
    await writeFile(join(pathOnlyNode, "claude"), `#!${process.env.PASEO_TEST_CLI_NODE ?? process.execPath}
const fs = require("node:fs");
const profile = process.env.CLAUDE_CONFIG_DIR;
if (process.argv.slice(2).join(" ") !== "auth status" || !profile) process.exit(2);
process.stdout.write(fs.readFileSync(profile + "/status.json"));
`, { mode: 0o700 });
    const env = {
      HOME: home,
      PATH: pathOnlyNode,
      FIXTURE: statePath,
      PASEO_LISTEN: host,
      PASEO_RELAY_ENABLED: "false",
      PASEO_DICTATION_ENABLED: "false",
      ...electronEnv,
    };
    const options = { env, timeout: 20_000 };
    const client = createHostClient(host, {
      clientId: "buzz-onboarding-test",
      clientType: "cli",
    });
    const daemon = spawn(paseocli, ["daemon", "run"], { env, stdio: "ignore" });
    const closed = once(daemon, "close");
    t.after(async () => {
      await client.close();
      daemon.kill("SIGTERM");
      await closed;
      await rm(home, { recursive: true, force: true });
    });
    await waitForDaemon(daemon, exec, paseocli, options);
    await exec(
      paseocli,
      ["daemon", "config", "set", "pluginsEnabled", "true"],
      options,
    );
    await exec(paseocli, ["daemon", "reload"], options);
    await exec(
      paseocli,
      ["plugin", "install", bundle],
      options,
    );
    await client.connect();
    await until(
      async () => {
        const items = await client.listPlugins();
        const failed = items.find(({ id, status }) => id === "buzz-setup" && status === "failed");
        assert.ok(!failed, failed?.error);
        return items;
      },
      (items) =>
        items.some(
          ({ id, status }) => id === "buzz-setup" && status === "running",
        ),
      "Ghost Kitchen Setup to start",
    );
    const browserBundle = (await client.getPluginCatalog()).find(
      ({ id }) => id === "buzz-setup",
    );
    assert.ok(browserBundle?.clientBundle.includes("Deploy starter team"));
    assert.ok(browserBundle.clientBundle.includes("Check and add"));
    // Every action button needs visible text, which is also its accessible name.
    // This counts compiled `SettingsAction,{` props against `actionLabel:` keys
    // in Paseo's esbuild output; revisit it if that output format changes.
    const { clientBundle } = browserBundle;
    const actions = clientBundle.split("SettingsAction,{").length - 1;
    assert.ok(actions > 0);
    assert.equal(clientBundle.split("actionLabel:").length - 1, actions);
    const accounts = (method, input = {}) => client.invokePluginRpc("buzz-setup", `work-accounts.${method}`, input);
    const work = "0c1d56d0-9c53-4bb3-8f39-55dfa6584ccd";
    const other = "b05c6f65-b408-443c-8ac2-f87bc1eab228";
    const configHome = (name) => join(home, ".local/share/buzz-accounts", `codex-${name}`);
    const encode = (value) => Buffer.from(JSON.stringify(value)).toString("base64url");
    const seedLogin = async (name, workspace, plan, { accessWorkspace = workspace } = {}) => {
      const profile = configHome(name);
      await mkdir(profile, { recursive: true });
      const claims = (id) => ({ "https://api.openai.com/auth": { chatgpt_account_id: id, chatgpt_plan_type: plan } });
      await writeFile(join(profile, "auth.json"), JSON.stringify({ auth_mode: "chatgpt", tokens: {
        account_id: workspace, id_token: `fixture.${encode(claims(workspace))}.fixture`, access_token: `fixture.${encode(claims(accessWorkspace))}.fixture`,
      } }));
    };
    assert.deepEqual(await accounts("list"), { local: true, routes: [] });
    const account = { provider: "codex", name: "reviews" };
    assert.match((await accounts("prepare", account)).command, /CODEX_HOME=.*codex-reviews.*\/codex' login/);
    // No Voltage profile is needed, and prepare pins no workspace yet.
    assert.doesNotMatch(await readFile(join(configHome("reviews"), "config.toml"), "utf8"), /forced_chatgpt_workspace_id/);
    await assert.rejects(accounts("add", account), /Finish signing in/);
    // Tokens that name different workspaces never pass.
    await seedLogin("reviews", work, "business", { accessWorkspace: other });
    await assert.rejects(accounts("add", account), /Finish signing in/);
    await seedLogin("reviews", work, "business");
    assert.deepEqual(await accounts("add", account), { id: "codex-reviews", label: "Codex (reviews)", provider: "codex", org: work });
    assert.equal(JSON.parse(await readFile(join(configHome("reviews"), "buzz-work-account.json"), "utf8")).org, work);
    // The profile is now pinned to the workspace it signed in to.
    assert.match(await readFile(join(configHome("reviews"), "config.toml"), "utf8"), new RegExp(`forced_chatgpt_workspace_id = "${work}"`));
    await seedLogin("reviews", other, "business");
    await assert.rejects(accounts("add", account), /Finish signing in/);
    await seedLogin("reviews", work, "business");
    // Any org, personal plans included, is accepted. The org is display only.
    const audits = { provider: "codex", name: "audits" };
    await accounts("prepare", audits);
    await seedLogin("audits", other, "plus");
    assert.equal((await accounts("add", audits)).org, other);
    assert.deepEqual((await accounts("list")).routes.map(({ id, org }) => [id, org]), [["codex-audits", other], ["codex-reviews", work]]);
    const route = (await client.getDaemonConfig()).config.providers["codex-reviews"];
    assert.equal(route.env.CODEX_HOME, configHome("reviews"));
    assert.equal(route.env.CODEX_ACCESS_TOKEN, "");
    const claudeHome = (name) => join(home, ".local/share/buzz-accounts", `claude-${name}`);
    const seedClaude = async (name, orgId, { subscriptionType = "team", authMethod = "claude.ai" } = {}) => {
      await mkdir(claudeHome(name), { recursive: true });
      await writeFile(join(claudeHome(name), "status.json"), JSON.stringify({
        loggedIn: true, authMethod, subscriptionType, ...(orgId !== undefined && { orgId }),
      }));
    };
    const claude = { provider: "claude", name: "triage" };
    await assert.rejects(accounts("prepare", { provider: "claude", name: "voltage" }), /reserved/);
    await assert.rejects(accounts("prepare", { provider: "codex", name: "voltage" }), /reserved/);
    assert.match((await accounts("prepare", claude)).command, /CLAUDE_CONFIG_DIR=.*claude-triage.*\/claude' auth login/);
    // An API key login is never a work account.
    await seedClaude("triage", work, { authMethod: "api_key" });
    await assert.rejects(accounts("add", claude), /Finish signing in/);
    // A personal plan with no reported org is accepted, with no org shown.
    const personal = { provider: "claude", name: "personal" };
    await accounts("prepare", personal);
    await seedClaude("personal", undefined, { subscriptionType: "max" });
    assert.deepEqual(await accounts("add", personal), { id: "claude-personal", label: "Claude Code (personal)", provider: "claude" });
    // A personal plan that reports `"orgId": null` is accepted the same way.
    const nullOrg = { provider: "claude", name: "pro" };
    await accounts("prepare", nullOrg);
    await seedClaude("pro", null, { subscriptionType: "pro" });
    assert.deepEqual(await accounts("add", nullOrg), { id: "claude-pro", label: "Claude Code (pro)", provider: "claude" });
    await seedClaude("triage", work);
    await client.patchDaemonConfig({ providers: {
      claude: { command: ["alternate-claude"], env: { PATH: "/fixture/alternate-path", ANTHROPIC_BASE_URL: "https://fixture.invalid", CLAUDE_CODE_USE_BEDROCK: "1", CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD: "1" } },
      "claude-triage": { extends: "claude", label: "Claude Code (triage)", env: { CLAUDE_CONFIG_DIR: claudeHome("triage"), FIXTURE_FEATURE: "1" } },
      "claude-foreign": { extends: "claude", label: "Foreign", env: { CLAUDE_CONFIG_DIR: claudeHome("foreign"), ANTHROPIC_API_KEY: "fixture-key" } },
    } });
    await seedClaude("foreign", work);
    await assert.rejects(accounts("add", { provider: "claude", name: "foreign" }), /different route/);
    assert.deepEqual(await accounts("add", claude), { id: "claude-triage", label: "Claude Code (triage)", provider: "claude", org: work });
    const { config } = await client.getDaemonConfig();
    const claudeRoute = config.providers["claude-triage"];
    assert.deepEqual(claudeRoute.command, [join(pathOnlyNode, "claude")]);
    assert.equal(claudeRoute.env.CLAUDE_CODE_USE_BEDROCK, "");
    assert.equal(claudeRoute.env.CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD, "");
    assert.equal(claudeRoute.env.ANTHROPIC_BASE_URL, "https://api.anthropic.com");
    assert.equal(claudeRoute.env.FIXTURE_FEATURE, "1");
    await client.patchDaemonConfig({ removeProviders: ["claude", "claude-foreign"] });
    assert.deepEqual((await accounts("list")).routes.map(({ id }) => id), ["claude-personal", "claude-pro", "claude-triage", "codex-audits", "codex-reviews"]);
    const rpc = async (method, input = {}) => {
      if (method === "start" || method === "pairing" || method === "cancel") input = {
        ...await (async () => { const status = await client.invokePluginRpc("buzz-setup", "setup.status", {}); return { targetRevision: status.targetRevision, ...(method === "cancel" || input.useChatgptLogin ? { loginId: status.loginId ?? undefined } : {}) }; })(), ...input,
      };
      return client.invokePluginRpc("buzz-setup", "setup." + method, input);
    };
    assert.equal((await rpc("status")).configured, false);
    const hostConfig = await client.invokePluginRpc("buzz-setup", "settings.buzz-host.read", {});
    assert.equal((await client.invokePluginRpc("buzz-setup", "settings.buzz-host.write", {
      revision: hostConfig.revision,
      values: {enabled: true, relay: "ws://127.0.0.1", manager: "c".repeat(64), bundleDirectory: bundle},
    })).status, "saved");
    assert.equal((await rpc("status")).configured, true);
    assert.equal((await rpc("status")).identity, null);
    // Identity failures are coded results, apart from a failed request.
    const rejectedKey = "nsec1" + "q".repeat(57) + "x";
    assert.deepEqual(await rpc("identity", { privateKey: rejectedKey }), { saved: false, failure: { code: "invalid_key" } });
    assert.equal((await rpc("status")).identity, null);
    // One identity request at a time: a second one while the CLI derives is refused.
    await update({ ...(await state()), holdIdentity: 1500 });
    const [ownerIdentity, concurrent] = await Promise.all([rpc("identity"), delay(300).then(() => rpc("identity"))]);
    await update({ ...(await state()), holdIdentity: 0 });
    assert.equal(ownerIdentity.saved, true, JSON.stringify(ownerIdentity));
    assert.deepEqual(concurrent, { saved: false, failure: { code: "busy" } });
    const { pubkey } = ownerIdentity;
    await writeFile(join(bundle, "bin/buzz"), helper + "\n// valid executable from a different release\n");
    assert.equal((await rpc("access")).admission, "unavailable");
    assert.match((await rpc("status")).job.message, /cli_mismatch/);
    await writeFile(join(bundle, "bin/buzz"), helper);
    assert.match(pubkey, /^[a-f0-9]{64}$/);
    assert.deepEqual(await rpc("identity"), { saved: true, pubkey });
    assert.deepEqual(await rpc("identity", { privateKey: "1".padStart(64, "0") }), { saved: false, failure: { code: "different_identity" } });
    // The RPC can finish before the daemon flushes the failure codes to disk.
    const daemonLog = await until(
      () => readFile(join(home, ".paseo", "daemon.log"), "utf8"),
      log => log.includes("buzz-setup identity failure: invalid_key") &&
        log.includes("buzz-setup identity failure: different_identity"),
      "both identity failure codes in the daemon log",
    );
    assert.ok(!daemonLog.includes(rejectedKey) && !daemonLog.includes("1".padStart(64, "0")));
    assert.equal((await rpc("access")).admission, "pending");
    const setup = {
      operation: "setup",
      credentials: {},
      update: false,
      replaceSigningKey: false,
    };
    await assert.rejects(rpc("start", setup), /Check your Ghost Kitchen access/);
    t.diagnostic("Unapproved owner key: setup blocked");
    await update({ ...(await state()), ownerAdmitted: true });
    assert.equal((await rpc("access")).admission, "admitted");
    await update({ ...(await state()), slowRefresh: true });
    assert.equal((await rpc("access")).admission, "checking");
    assert.equal((await rpc("status")).job.phase, "running");
    await assert.rejects(rpc("access"), /access_busy/);
    await update({ ...(await state()), slowRefresh: false });
    const refreshed = await until(() => rpc("status"), value => value.job?.phase === "done");
    assert.equal(refreshed.admission, "admitted");
    await update({ ...(await state()), slowRefresh: false });
    assert.equal((await rpc("status")).profile.github_token, true);
    assert.deepEqual((await rpc("status")).profile.models, ["codex_access_token"]);
    // A setup whose CLI exits 0 reports its credentials as applied, whatever
    // the job reports after it; `credentialPhase` is "error" only for a CLI failure.
    const run = async (request, credentialPhase = "done") => {
      const accepted = await rpc("start", request);
      const result = await until(
        () => rpc("status"),
        ({ job }) => job?.phase !== "running",
        `Ghost Kitchen Setup ${request.operation}`,
      );
      if (request.operation === "setup") {
        assert.match(accepted.setupId, /^[0-9a-f-]{36}$/);
        assert.deepEqual(result.credentialSetup, {
          id: accepted.setupId,
          phase: credentialPhase,
        });
      }
      return result;
    };
    const inline = "[providers.fixture]\ntype = \"1password\"\n[services.fixture]\nprovider = \"fixture\"\n";
    const inlineCredentials = { git_name: "Ada Updated", git_email: "ada-updated@example.test", via_profile: inline.trim(), op_token: "SYNTHETIC_AGENT_VAULT", paseo_via_profile: inline.trim(), paseo_op_token: "SYNTHETIC_DAEMON_VAULT" };
    await update({ ...(await state()), expectedCredentials: inlineCredentials });
    await run({ ...setup, credentials: inlineCredentials });
    assert.equal((await state()).expectedCredentials, undefined);
    await update({ ...(await state()), expectedCredentials: { claude_oauth_token: "CLEAR", paseo_via_profile: "CLEAR", paseo_op_token: "CLEAR", paseo_github_read_token: "CLEAR", disconnect_chatgpt: "yes" } });
    await run({ ...setup, removeModels: ["claude_oauth_token"], removeDaemonVia: true, removeDaemonGithub: true, disconnectChatgpt: true });
    assert.equal((await state()).expectedCredentials, undefined);
    await update({ ...(await state()), refuseSetup: true });
    const refusedSetup = await run({ ...setup, credentials: { codex_access_token: "SYNTHETIC_CODEX", openai_api_key: "SYNTHETIC_OPENAI" } }, "error");
    assert.equal(refusedSetup.job.message, "Enter only one of Codex workspace access token and OpenAI Platform API key.");
    const notAdmitted = await run(setup);
    assert.equal(notAdmitted.job.phase, "error");
    assert.deepEqual(notAdmitted.gateway, {
      pubkey: "d".repeat(64),
      admitted: false,
      permissions: null,
    });
    await assert.rejects(rpc("pairing"), /Complete daemon setup/);
    t.diagnostic("Approved owner key: gateway admission handled separately");
    await update({ ...(await state()), gatewayAdmitted: true });
    assert.equal((await run(setup)).gateway.admitted, true);
    assert.equal(
      (await rpc("pairing")).link,
      "https://local.example/#connect=fixture",
    );
    await update({ ...(await state()), failAfterSetup: true });
    const afterFailedRefresh = await run(setup);
    assert.equal(afterFailedRefresh.signingKey, "ssh-ed25519 PUBLIC_FIXTURE");
    assert.equal(afterFailedRefresh.job.phase, "error");
    assert.equal(afterFailedRefresh.gatewayState, "unavailable");
    assert.equal(afterFailedRefresh.gateway.admitted, false);
    assert.match(afterFailedRefresh.catalogError, /could not be refreshed/);
    await update({ ...(await state()), pendingAfterSetup: true });
    const afterPendingRefresh = await run(setup);
    assert.equal(afterPendingRefresh.signingKey, "ssh-ed25519 PUBLIC_FIXTURE");
    assert.equal(afterPendingRefresh.admission, "pending");
    assert.equal(afterPendingRefresh.profile, null);
    assert.equal(afterPendingRefresh.job.phase, "error");
    await update({ ...(await state()), ownerAdmitted: true });
    await rpc("access");
    assert.equal((await rpc("pairing")).link, "https://local.example/#connect=fixture");
    await update({ ...(await state()), revokeAfterSetup: true });
    const afterRevocation = await run(setup);
    assert.equal(afterRevocation.gateway.admitted, false);
    assert.equal(afterRevocation.job.phase, "error");
    assert.match(afterRevocation.job.message, /no longer confirmed/);
    await update({ ...(await state()), gatewayAdmitted: true });
    await run(setup);
    await update({ ...(await state()), gatewayAdmitted: false });
    await assert.rejects(rpc("pairing"), /Gateway access was revoked/);
    assert.equal((await rpc("status")).gateway.admitted, false);
    await update({ ...(await state()), gatewayAdmitted: true });
    const lastSetup = await run(setup);
    const deployed = await run({
      operation: "starter",
      handle: "Ada-Dev",
      runtime: "claude",
    });
    assert.equal((await state()).firstChannelOnly, false);
    assert.equal(deployed.agents.length, 7);
    assert.deepEqual(deployed.credentialSetup, lastSetup.credentialSetup);
    t.diagnostic(deployed.job.message);
    // Who else is in each channel reaches the client, and an older CLI's missing value is unknown.
    const listed = (await rpc("status")).channels;
    assert.deepEqual(listed.map(({ solo, people }) => [solo, people]), [[false, 2], [null, null], [null, null]]);
    assert.equal((await state()).keepPrivate, true);
    const shared = await run({ operation: "starter", handle: "Ada-Dev", runtime: "claude", share: true, firstChannelOnly: true });
    assert.equal((await state()).firstChannelOnly, true);
    assert.equal((await state()).keepPrivate, false);
    assert.equal(shared.job.phase, "done");
    const editAgent = (await rpc("status")).agents[0].pubkey;
    const edit = async (method, values = {}) => client.invokePluginRpc("buzz-setup", "setup.agent-settings." + method, { targetRevision: (await rpc("status")).targetRevision, agent: editAgent, ...values });
    // Discovery asks the manager, not the onboarding journal.
    const found = await client.invokePluginRpc("buzz-setup", "setup.registered-settings.list", { targetRevision: (await rpc("status")).targetRevision });
    assert.deepEqual(found, { agents: [{ agent: "d1".repeat(32), name: "Desktop Scout" }], truncated: false });
    assert.ok(!(await rpc("status")).agents.some(({ pubkey }) => pubkey === found.agents[0].agent));
    const registered = async (method, values = {}) => client.invokePluginRpc("buzz-setup", "setup.registered-settings." + method, { targetRevision: (await rpc("status")).targetRevision, agent: found.agents[0].agent, ...values });
    // Browser/device sign-in across all 3 providers: codes reach the CLI on stdin only, once.
    const signinAccount = `wa_${"c".repeat(26)}`;
    const connect = async (method, values = {}) => client.invokePluginRpc("buzz-setup", "setup.provider." + method,
      { targetRevision: (await rpc("status")).targetRevision, account: signinAccount, provider: "claude", ...values });
    assert.deepEqual(await connect("connect"), { account: signinAccount, attempt: "pod-uid-1", state: "starting", needs_code: false });
    assert.equal((await connect("connect-status")).state, "waiting_for_code");
    const pasted = "AbC123-xyz_9#state-42";
    assert.equal((await connect("connect-code", { attempt: "pod-uid-1", code: pasted })).state, "verifying");
    assert.equal((await connect("connect-cancel", { attempt: "pod-uid-1" })).state, "cancelled");
    assert.deepEqual(await connect("connect", { provider: "codex" }), { account: signinAccount, attempt: "pod-uid-1", state: "starting", needs_code: false });
    assert.deepEqual(await connect("connect", { provider: "gemini" }), { account: signinAccount, attempt: "pod-uid-1", state: "starting", needs_code: false });
    const accountCalls = (await state()).accountCalls;
    assert.deepEqual(accountCalls.map(({ args }) => args), [["signin"], ["signin-status"], ["signin-code"], ["signin-cancel"], ["signin"], ["signin"]]);
    assert.deepEqual(JSON.parse(accountCalls[0].input), { account: signinAccount, flow: "browser" });
    assert.deepEqual(JSON.parse(accountCalls[2].input), { account: signinAccount, attempt: "pod-uid-1", code: pasted });
    assert.deepEqual(JSON.parse(accountCalls[3].input), { account: signinAccount, attempt: "pod-uid-1" });
    assert.equal(accountCalls.filter(({ input }) => input.includes(pasted)).length, 1);
    const enableInput = { revision: "4", account: "wa_" + "b".repeat(26) };
    const enabled = await client.invokePluginRpc("buzz-setup", "setup.work-accounts.enable-codex",
      { targetRevision: (await rpc("status")).targetRevision, ...enableInput });
    assert.equal(enabled.accounts[0].status, "ready");
    const sent = (await state()).accountCalls.at(-1);
    assert.deepEqual(sent.args, ["enable-codex"]);
    assert.deepEqual(JSON.parse(sent.input), enableInput);
    await assert.rejects(client.invokePluginRpc("buzz-setup", "setup.work-accounts.enable-codex",
      { targetRevision: (await rpc("status")).targetRevision, ...enableInput, revision: "3" }),
      /Could not enable this subscription.*supports Codex workers/);
    assert.equal((await state()).accountCalls.filter(call => call.args[0] === "enable-codex").length, 2);
    const currentRegistered = await registered("read");
    assert.equal(currentRegistered.settings.instructions, "Desktop-created fixture");
    const registeredChange = { ...currentRegistered.settings, model:"synthetic-codex-model" };
    const appliedRegistered = await registered("apply", { revision:currentRegistered.revision, settings:registeredChange });
    assert.equal(appliedRegistered.settings.model,"synthetic-codex-model");
    await assert.rejects(registered("apply", { revision:currentRegistered.revision, settings:registeredChange }), /changed/);
    await assert.rejects(registered("apply", { revision:appliedRegistered.revision, settings:{...registeredChange, environment:{SECRET:"forbidden"}} }));
    // A stored prompt that cannot travel reaches the plugin as an explicit
    // recovery state, never as empty instructions, and cannot be restated.
    const withheld = { ...appliedRegistered, settings: { ...appliedRegistered.settings, instructions: null }, recovery: { code: "stored_instructions_unavailable", stored_bytes: 40000 } };
    await update({ ...(await state()), registered: withheld });
    assert.deepEqual(await registered("read"), withheld);
    await assert.rejects(registered("apply", { revision: withheld.revision, settings: withheld.settings }));
    await update({ ...(await state()), registered: { ...withheld, recovery: null } });
    await assert.rejects(registered("read"), /could not be read/);
    const original = await edit("read");
    await update({ ...(await state()), holdEditorRead: true });
    const readsBefore = (await state()).editorReads;
    // Overlapping reads take turns: both answer, and never run at once.
    const overlapRead = await Promise.allSettled([edit("read"), edit("read")]);
    assert.equal(overlapRead.filter(result => result.status === "fulfilled").length, 2);
    assert.equal((await state()).editorReads, readsBefore + 2);
    await assert.rejects(readFile(statePath + ".overlap"), { code: "ENOENT" });
    await update({ ...(await state()), holdEditorRead: false });

    const desired = { ...original.desired, model: "model-fixture", effort: "max", fast: true, environment: { FEATURE_FLAG: "fixture" } };
    const savedEditor = await edit("save", { revision: original.revision, replaceUnknown: false, settings: desired });
    assert.equal(savedEditor.revision, 1);
    assert.equal(savedEditor.applied.model, null);
    await assert.rejects(edit("apply", { revision: 0 }), /not acknowledged/);
    assert.equal((await until(() => rpc("status"), value => value.job.phase !== "running")).job.phase, "error");
    await update({ ...(await state()), holdEditorApply: true });
    const overlapApply = await Promise.allSettled([edit("apply", { revision: savedEditor.revision }), edit("apply", { revision: savedEditor.revision })]);
    assert.equal(overlapApply.filter(result => result.status === "fulfilled").length, 1);
    await assert.rejects(edit("read"), /already running/);

    assert.equal((await until(() => rpc("status"), value => value.job.phase !== "running")).job.phase, "done");
    assert.equal((await edit("read")).applied.model, "model-fixture");
    await assert.rejects(edit("read", { agent: "f".repeat(64) }), /original enrolled host/);


    const agent = "2".repeat(64);
    const reuse = { operation: "workspace", channel, agent };
    const hosted = await run({ operation: "workspace", channel });
    assert.equal(hosted.readyWorkspace.agent, undefined);
    const prepared = await run(reuse);
    assert.equal(prepared.readyWorkspace.slug, "Backend Team");
    assert.equal(prepared.readyWorkspace.directory, "_f4242a58c5b908aa");
    assert.equal((await state()).shares, 0);
    assert.equal((await run({ ...reuse, shareAgent: true })).readyWorkspace.shared, true);
    await run(reuse);
    t.diagnostic("Preparing a workspace passes the sharing choice to the owner CLI.");
    const consent = {
      operation: "share",
      channel,
      slug: "Backend Team",
      agent,
    };
    await assert.rejects(
      rpc("start", { ...consent, agent: "1".repeat(64) }),
      /selected agent before sharing/,
    );
    // The manager can rotate between preparing the workspace and sharing.
    await update({ ...(await state()), enrolledGateway: "e".repeat(64) });
    const rotated = await run(consent);
    assert.equal(rotated.readyWorkspace, null);
    assert.equal(rotated.job.phase, "error");
    assert.equal((await state()).shares, 0);
    await update({ ...(await state()), enrolledGateway: "d".repeat(64) });
    await rpc("access");
    await run(reuse);
    assert.equal((await run(consent)).readyWorkspace.shared, true);
    assert.equal((await state()).shares, 1);
    t.diagnostic("Teammate access enabled by a separate request.");

    const create = { operation: "workspace", channel: second, agent };
    // A channel without a workspace needs a name; none comes from its UUID.
    assert.match((await run(create)).job.message, /Enter a name/);
    assert.equal((await state()).creates, 0);
    const named = { ...create, name: "Operations" };
    assert.equal((await run(named)).job.phase, "error");
    assert.equal((await run(named)).readyWorkspace.slug, "operations");
    assert.equal((await state()).creates, 1);
    assert.equal((await state()).shares, 1);
    t.diagnostic("A named workspace is reused after a lost create reply.");
    await update({ ...(await state()), loseCreateReply: false });
    const fresh = { operation: "workspace", channel: third, agent, name: "Platform", sources: ["https://github.com/voltagecloud/ghost-kitchen"] };
    const created = await run(fresh);
    assert.equal(created.job.phase, "done");
    assert.match(created.job.message, /within about a minute/);
    assert.deepEqual(
      created.workspaces.filter(({ channel: id }) => id === third),
      [{ slug: "platform", channel: third, directory: "platform" }],
    );
    assert.deepEqual((await state()).workspaces.find(({ slug }) => slug === "platform").sources, ["https://github.com/voltagecloud/ghost-kitchen"]);
    const reused = await run({ operation: "workspace", channel: third, agent, slug: "platform" });
    assert.equal(reused.readyWorkspace.slug, "platform");
    assert.equal((await state()).creates, 2);
    t.diagnostic("A created workspace is offered for reuse without a refresh.");
    // The stock plugin receives only synthetic logins from the fixture helper.
    // No provider/relay network request exists in either helper.
    await assert.rejects(rpc("start", { operation: "login" }), /approved Voltage staging/);
    assert.equal((await state()).loginCalls ?? 0, 0);
    const saveTarget = async values => {
      const previous = await client.invokePluginRpc("buzz-setup", "settings.buzz-host.read", {});
      assert.equal((await client.invokePluginRpc("buzz-setup", "settings.buzz-host.write", { revision: previous.revision, values: { ...previous.values, ...values } })).status, "saved");
      return rpc("status");
    };
    const approvedTarget = { relay: "wss://relay.example.invalid", manager: "5555555555555555555555555555555555555555555555555555555555555555" };
    await saveTarget({ ...approvedTarget, relay: approvedTarget.relay + "/" }); await rpc("access"); await run(setup);
    assert.equal((await run({ operation: "login" })).loginReady, true);
    const firstLogin = (await rpc("status")).loginId;
    await run({ operation: "login" });
    assert.notEqual((await rpc("status")).loginId, firstLogin);
    await assert.rejects(rpc("start", { ...setup, useChatgptLogin: true, confirmLoginDestination: true, loginId: firstLogin }), /pending ChatGPT login changed/);
    await assert.rejects(rpc("cancel", { loginId: firstLogin }), /pending ChatGPT login changed/);
    assert.equal((await rpc("status")).loginReady, true);
    await assert.rejects(rpc("start", { ...setup, credentials: { via_profile: '# ' + '漢'.repeat(6000), paseo_via_profile: '# ' + '漢'.repeat(6000) } }), /input is too large/);
    assert.equal((await rpc("status")).job.phase, "done");

    await assert.rejects(rpc("start", { ...setup, useChatgptLogin: true, confirmLoginDestination: false }), /Confirm the dedicated login/);
    assert.equal((await state()).loginEnrolls ?? 0, 0);
    assert.equal((await run(setup)).loginReady, true); // No consent keeps the cache local.
    assert.equal((await state()).loginEnrolls ?? 0, 0);
    assert.ok(!JSON.stringify(await rpc("status")).includes("SYNTHETIC_ONLY"));
    const isolated = await saveTarget({ manager: "e".repeat(64) });
    assert.equal(isolated.loginReady, false);
    assert.equal(isolated.loginAvailable, false);
    await rpc("access");
    await assert.rejects(rpc("start", { ...setup, useChatgptLogin: true, confirmLoginDestination: true }), /approved staging/);
    assert.equal((await state()).loginEnrolls ?? 0, 0);
    await saveTarget(approvedTarget); await rpc("access"); await run(setup);
    await update({ ...(await state()), holdLogin: true });
    const beforeCancel = (await state()).loginCalls;
    await rpc("start", { operation: "login" });
    await until(state, value => value.loginCalls > beforeCancel);
    await until(() => rpc("status"), value => value.job.message.includes("ABCD-EFGH"));
    await rpc("cancel");
    const cancelled = await until(() => rpc("status"), value => value.job.phase !== "running");
    assert.match(cancelled.job.message, /cancelled/);
    assert.equal(cancelled.loginReady, false);
    assert.equal((await state()).loginEnrolls ?? 0, 0);
    await update({ ...(await state()), holdLogin: false });
    await run({ operation: "login" });
    const applied = await run({ ...setup, useChatgptLogin: true, confirmLoginDestination: true, update: true });
    assert.equal(applied.loginReady, false);
    assert.equal((await state()).loginEnrolls, 1);
    await run({ ...setup, disconnectChatgpt: true, update: true });
    assert.equal((await state()).loginEnrolled, false);
    t.diagnostic("Synthetic sign-in stays isolated across target changes, cancellation and missing enrollment consent.");

    const oldTarget = (await rpc("status")).targetRevision;
    const saved = await client.invokePluginRpc("buzz-setup", "settings.buzz-host.read", {});
    assert.equal((await client.invokePluginRpc("buzz-setup", "settings.buzz-host.write", {
      revision: saved.revision, values: {...saved.values, manager: "e".repeat(64)},
    })).status, "saved");
    const changed = await rpc("status");
    assert.equal(changed.admission, "unchecked");
    assert.equal(changed.gateway, null);
    assert.equal(changed.readyWorkspace, null);
    assert.equal(changed.credentialSetup, null);
    await assert.rejects(rpc("start", reuse), /Check your Ghost Kitchen access/);
    await rpc("access");
    await assert.rejects(rpc("start", {...setup, targetRevision: oldTarget}), /Ghost Kitchen connection changed/);
    await assert.rejects(rpc("pairing", {targetRevision: oldTarget}), /Ghost Kitchen connection changed/);
    await run(setup);

    await update({ ...(await state()), ownerAdmitted: false });
    const refused = await run(reuse);
    assert.equal(refused.admission, "pending");
    assert.equal(refused.readyWorkspace, null);
    assert.equal(refused.gateway.pubkey, "d".repeat(64));
    assert.equal(refused.gateway.admitted, false);
    assert.equal((await rpc("status")).identity.pubkey, pubkey);

    // Exercise the installed server contribution without a Setup RPC.
    const renewalCalls = async () => {
      const log = await readFile(statePath + ".renewals", "utf8").catch(() => "");
      return log.trim().split("\n").filter(Boolean).map(JSON.parse);
    };
    const renewalCount = (await renewalCalls()).length;
    const originalManager = "e".repeat(64);
    await update({ ...(await state()), holdRenewalFor: originalManager });
    await exec(paseocli, ["plugin", "reload", "buzz-setup"], options);
    // A created identity survives the plugin reload.
    await until(() => rpc("status").catch(() => null), (current) => current?.identity?.pubkey === pubkey, "identity after reload");
    const startupCalls = await until(renewalCalls, calls => calls.length > renewalCount, "renewal on plugin start");
    const originalChild = startupCalls.at(-1);
    assert.equal(originalChild.manager, originalManager);
    const nextManager = "f".repeat(64);
    await saveTarget({ manager: nextManager });
    const changedCalls = await until(renewalCalls, calls => calls.some(call => call.manager === nextManager), "renewal after settings change");
    assert.equal(changedCalls.at(-1).manager, nextManager);
    assert.throws(() => process.kill(originalChild.pid, 0), { code: "ESRCH" });

    // A reload, or an enrollment made with the CLI, leaves no gateway in
    // memory. Check Ghost Kitchen access recovers the manager's enrolled gateway with
    // reads only, and pairing and workspaces work without running setup.
    await update({ ...(await state()), holdRenewalFor: null, enrolledGateway: null, gatewayAdmitted: true, ownerAdmitted: true });
    await exec(paseocli, ["plugin", "reload", "buzz-setup"], options);
    const reloaded = await until(() => rpc("status").catch(() => null), (current) => current?.identity?.pubkey === pubkey, "status after reload");
    assert.equal(reloaded.gateway, null);
    assert.equal(reloaded.gatewayState, "unchecked");
    const setupsBefore = (await state()).setupCalls;
    assert.equal((await rpc("access")).admission, "admitted");
    assert.equal((await rpc("status")).gatewayState, "absent");
    await assert.rejects(rpc("pairing"), /Complete daemon setup/);
    await update({ ...(await state()), failProfile: true });
    await rpc("access");
    assert.equal((await rpc("status")).gatewayState, "unavailable");
    await update({ ...(await state()), failProfile: false, enrolledGateway: "d".repeat(64), gatewayAdmitted: false });
    await rpc("access");
    const pendingGateway = await rpc("status");
    assert.deepEqual(pendingGateway.gateway, { pubkey: "d".repeat(64), admitted: false, permissions: null });
    assert.equal(pendingGateway.gatewayState, "pending");
    await assert.rejects(rpc("pairing"), /Complete daemon setup/);
    await update({ ...(await state()), gatewayAdmitted: true });
    await rpc("access");
    const recovered = await rpc("status");
    assert.deepEqual(recovered.gateway, { pubkey: "d".repeat(64), admitted: true, permissions: null });
    assert.equal(recovered.gatewayState, "ready");
    // Repeat retrieval keeps the same gateway and link.
    const firstPairing = await rpc("pairing");
    const secondPairing = await rpc("pairing");
    assert.deepEqual(secondPairing, firstPairing);
    assert.equal(firstPairing.qr.length, 21);
    assert.equal((await rpc("status")).gateway.pubkey, "d".repeat(64));
    // Pairing must not return the new gateway's link to an old request.
    await update({ ...(await state()), enrolledGateway: "e".repeat(64) });
    await assert.rejects(rpc("pairing"), /Gateway changed/);
    assert.notEqual((await rpc("status")).targetRevision, recovered.targetRevision);
    await assert.rejects(rpc("pairing", { targetRevision: recovered.targetRevision }), /Ghost Kitchen connection changed/);
    assert.deepEqual((await rpc("status")).gateway, { pubkey: "e".repeat(64), admitted: true, permissions: null });
    await update({ ...(await state()), enrolledGateway: "d".repeat(64) });
    await rpc("access");
    assert.deepEqual((await rpc("status")).gateway, { pubkey: "d".repeat(64), admitted: true, permissions: null });
    assert.equal((await rpc("status")).gatewayState, "ready");
    // Workspaces use the recovered gateway (the fixture checks --gateway).
    const recoveredWorkspace = await run({ operation: "workspace", channel });
    assert.equal(recoveredWorkspace.job.phase, "done");
    assert.ok(recoveredWorkspace.readyWorkspace);
    await update({ ...(await state()), enrolledGateway: "e".repeat(64) });
    await rpc("access");
    assert.equal((await rpc("status")).readyWorkspace, null);
    await update({ ...(await state()), enrolledGateway: "d".repeat(64) });
    await rpc("access");
    for (const failProfile of [true, false]) {
      const prepared = await run({ operation: "workspace", channel });
      assert.ok(prepared.readyWorkspace);
      await update({ ...(await state()), failProfile, enrolledGateway: null });
      assert.equal((await rpc("access")).admission, "admitted");
      const lost = await rpc("status");
      assert.equal(lost.gatewayState, failProfile ? "unavailable" : "absent");
      assert.equal(lost.readyWorkspace, null);
      assert.ok(!lost.gateway?.admitted);
      if (!failProfile) {
        assert.equal(lost.gateway, null);
        assert.notEqual(lost.targetRevision, prepared.targetRevision);
      }
      await assert.rejects(rpc("pairing"), /Complete daemon setup/);
      await update({ ...(await state()), failProfile: false, enrolledGateway: "d".repeat(64) });
      await rpc("access");
      assert.equal((await rpc("status")).gatewayState, "ready");
    }
    const oldOwner = await run({ operation: "workspace", channel });
    assert.ok(oldOwner.readyWorkspace);
    const beforePairing = await state();
    await update({ ...beforePairing, holdPairing: true });
    const latePairing = assert.rejects(rpc("pairing"), /Ghost Kitchen connection changed/);
    await until(state, current => current.pairings > beforePairing.pairings, "pairing started");
    await writeFile(join(home, ".config", "buzz-paseo-setup", "owner.key"), "1".padStart(64, "0"));
    await update({ ...(await state()), holdPairing: false });
    await latePairing;
    await assert.rejects(client.invokePluginRpc("buzz-setup", "setup.pairing", { targetRevision: oldOwner.targetRevision }), /Ghost Kitchen connection changed/);
    const replaced = await rpc("status");
    assert.notEqual(replaced.identity.pubkey, pubkey);
    assert.notEqual(replaced.targetRevision, oldOwner.targetRevision);
    assert.equal(replaced.admission, "unchecked");
    assert.equal(replaced.gateway, null);
    assert.equal(replaced.readyWorkspace, null);
    assert.deepEqual(replaced.channels, []);
    assert.deepEqual(replaced.workspaces, []);
    assert.equal((await state()).setupCalls, setupsBefore);
    t.diagnostic("A reloaded plugin recovered the enrolled gateway, paired twice with the same link, and prepared a workspace without setup.");
  },
);

test("hosted Ghost Kitchen Setup exports roles saved in stock Paseo Agent Profiles", { timeout: 40_000 }, async t => {
  const home = await mkdtemp(join(tmpdir(), "buzz-hosted-profiles-"));
  const paseoHome = join(home, ".paseo");
  const listener = createServer().listen(0, "127.0.0.1");
  await once(listener, "listening");
  const host = "127.0.0.1:" + listener.address().port;
  await new Promise(resolve => listener.close(resolve));
  await mkdir(paseoHome);
  const pluginPath = join(home, "buzz-setup");
  await cp(fileURLToPath(new URL(".", import.meta.url)), pluginPath, { recursive: true });
  await writeFile(join(paseoHome, "config.json"), JSON.stringify({
    version: 1,
    pluginsEnabled: true,
    plugins: { "buzz-setup": { source: "directory", path: pluginPath, enabled: true } },
    daemon: { agentProfiles: [{ id: "frontend", name: "Frontend", provider: "claude", model: "claude-opus-5-5",
      notes: "Use for UI", systemPrompt: "Work in the frontend repo." }],
  } }));
  const nodePath = join(home, "bin");
  await mkdir(nodePath);
  await symlink(process.execPath, join(nodePath, "node"));
  const env = { HOME: home, PATH: nodePath, PASEO_HOME: paseoHome, PASEO_LISTEN: host,
    PASEO_RELAY_ENABLED: "false", PASEO_DICTATION_ENABLED: "false", BUZZ_PASEO_OWNER: "c".repeat(64), ...electronEnv };
  const daemon = spawn(paseocli, ["daemon", "run"], { env, stdio: "ignore" });
  const closed = once(daemon, "close");
  const client = createHostClient(host, { clientId: "hosted-export", clientType: "cli" });
  t.after(async () => { await client.close(); daemon.kill("SIGTERM"); await closed; await rm(home, { recursive: true, force: true }); });
  await waitForDaemon(daemon, exec, paseocli, { env, timeout: 5000 });
  await client.connect();
  await until(() => client.listPlugins(), items => items.some(plugin => plugin.id === "buzz-setup" && plugin.status === "running"));
  const status = await client.invokePluginRpc("buzz-setup", "setup.status", {});
  assert.equal(status.hosted, true);
  assert.equal(status.configured, false);
  assert.deepEqual(await client.invokePluginRpc("buzz-setup", "work-accounts.list", {}), { local: false, routes: [] });
  await assert.rejects(client.invokePluginRpc("buzz-setup", "work-accounts.prepare", {
    provider: "claude", name: "triage",
  }), /Choose your personal Paseo host/);
  const exported = await client.invokePluginRpc("buzz-setup", "setup.profiles.copy", {});
  assert.equal(exported.count, 1);
  const [member] = JSON.parse(exported.snapshot).members;
  assert.equal(member.definition.systemPrompt, "Work in the frontend repo.");
  assert.equal(member.profile.about, "Use for UI");
});

test("hosted Ghost Kitchen Setup runs account operations with the daemon's gateway key", { timeout: 40_000 }, async t => {
  const home = await mkdtemp(join(tmpdir(), "buzz-hosted-accounts-"));
  const paseoHome = join(home, ".paseo");
  const free = async () => {
    const listener = createServer().listen(0, "127.0.0.1");
    await once(listener, "listening");
    const port = listener.address().port;
    await new Promise(resolve => listener.close(resolve));
    return port;
  };
  const host = "127.0.0.1:" + await free();
  // The relay's NIP-11 names the Sandbox manager.
  const manager = "e".repeat(64);
  const { createServer: createHttpServer } = await import("node:http");
  const relay = createHttpServer((request, response) => {
    response.setHeader("Content-Type", "application/nostr+json");
    response.end(JSON.stringify(request.headers.accept === "application/nostr+json" ? { name: "fixture", sandbox_manager: manager } : {}));
  }).listen(0, "127.0.0.1");
  await once(relay, "listening");
  await mkdir(paseoHome);
  const pluginPath = join(home, "buzz-setup");
  await cp(fileURLToPath(new URL(".", import.meta.url)), pluginPath, { recursive: true });
  await writeFile(join(paseoHome, "config.json"), JSON.stringify({ version: 1, pluginsEnabled: true,
    plugins: { "buzz-setup": { source: "directory", path: pluginPath, enabled: true } } }));
  const nodePath = join(home, "bin");
  await mkdir(nodePath);
  await symlink(process.execPath, join(nodePath, "node"));
  // The hosted daemon's own buzz: record argv, the manager it was given and stdin.
  const calls = join(home, "calls.jsonl");
  await writeFile(join(nodePath, "buzz"), `#!${process.execPath}
const fs = require("node:fs");
const args = process.argv.slice(2);
const input = fs.readFileSync(0, "utf8");
fs.appendFileSync(${JSON.stringify(calls)}, JSON.stringify({ args, input, manager: process.env.BUZZ_MANAGER_PUBKEY, key: process.env.BUZZ_PRIVATE_KEY }) + "\\n");
const action = args.includes("work-accounts") ? args[args.indexOf("work-accounts") + 1] : args[args.indexOf("paseo") + 1];
const account = "wa_" + "c".repeat(26);
if (action === "profile") {
  if (fs.existsSync(${JSON.stringify(join(home, "bad-profile"))})) {
    console.log("not-json");
  } else {
    console.log(JSON.stringify({
      stored: true, gateway_pubkey: "1".repeat(64), github_login: "ada-l", git_name: "Ada", git_email: "ada@example.invalid",
      github_token: true, git_signing_key: true, via_profile: true, op_token: true, codex_login: false, models: [],
      paseo_github_read_token: false, paseo_via_profile: false, paseo_op_token: false,
    }));
  }
}
else if (action === "delegation") console.log(JSON.stringify({ active: true, permissions: ["channel-members"], expires_at: 1900000000 }));
else if (action === "roster") console.log(JSON.stringify({ enabled: true, revision: "4", pool: { tiers: [] },
  accounts: [{ id: account, provider: "claude", alias: "a@example.invalid", org: null, status: "ready", exhausted_until: 1800000000 }],
  workers: [{ agent: "d1".repeat(32), name: "Scout", accounts: [account] }], workers_truncated: false, marks_unavailable: false }));
else if (action === "signin-code") console.log(JSON.stringify({ account, attempt: "pod-uid-1", state: "verifying", needs_code: false }));
else if (action === "renew") console.log(JSON.stringify({ account, attempt: "pod-uid-2", state: "starting", needs_code: false }));
else if (action === "discard") console.log(JSON.stringify({ enabled: true, revision: "6", pool: { tiers: [] }, accounts: [] }));
else if (action === "pool") console.log(JSON.stringify({ enabled: true, revision: "6", pool: { tiers: JSON.parse(input).tiers },
  accounts: [{ id: account, provider: "claude", alias: "a@example.invalid", org: null, status: "ready" }] }));
else if (action === "set-model-policy") console.log(JSON.stringify({ enabled: true, revision: "7", pool: { tiers: [] },
  model_policy: JSON.parse(input).policy ?? undefined,
  accounts: [{ id: account, provider: "claude", alias: "a@example.invalid", org: null, status: "ready" }] }));
else if (action === "set-credentials") {
  const body = JSON.parse(input);
  if (body.github_read_token === "github_pat_wrongUser") {
    console.error("Error: the Sandbox manager refused the request (github_login_mismatch): the daemon GitHub read token belongs to a different login");
    process.exit(4);
  }
  console.log(JSON.stringify({ credential_presence: {
    github_read_token: typeof body.github_read_token === "string",
    via_profile: typeof body.via_profile === "string",
    op_token: typeof body.op_token === "string",
  } }));
}
else if (action === "list" || action === "connect") console.log(JSON.stringify({ enabled: true, revision: "4", pool: { tiers: [] },
  accounts: [{ id: account, provider: "claude", alias: "a@example.invalid", org: null, status: fs.existsSync(${JSON.stringify(join(home, "pending"))}) ? "pending" : "ready" }] }));
else if (action === "revoke") { console.error("signer_mismatch"); process.exit(1); }
else if (action === "set-token") {
  // The manager's answers, chosen by the fixture token's last part.
  const { token } = JSON.parse(input);
  if (token?.endsWith("-undelivered")) { console.error("Error: the Sandbox manager refused the request (work_account_delivery_failed): The token is saved."); process.exit(4); }
  if (token?.endsWith("-older")) { console.error("Error: the Sandbox manager refused the request (invalid_work_accounts): The work account request is invalid."); process.exit(4); }
  console.log(JSON.stringify({ enabled: true, revision: "5", pool: { tiers: [] },
    accounts: [{ id: account, provider: "claude", alias: "a@example.invalid", org: null, status: "ready", ...(token ? { token: true } : {}) }] }));
}
else if (args.includes("set-level")) console.log(JSON.stringify({ agent: "d1".repeat(32), revision: "2", routes: [], pins: [], pins_truncated: false, level: JSON.parse(input).level ?? undefined }));
else process.exit(2);
`, { mode: 0o755 });
  const gatewayKey = "1".repeat(64);
  const env = { HOME: home, PATH: nodePath, PASEO_HOME: paseoHome, PASEO_LISTEN: host,
    PASEO_RELAY_ENABLED: "false", PASEO_DICTATION_ENABLED: "false", BUZZ_PASEO_OWNER: "c".repeat(64),
    BUZZ_PRIVATE_KEY: gatewayKey, BUZZ_RELAY_URL: `ws://127.0.0.1:${relay.address().port}`,
    // The daemon's manager agent, not the Sandbox manager: never used for accounts.
    BUZZ_MANAGER_PUBKEY: "f".repeat(64), BUZZ_MANAGER_CHANNEL: "a1111111-1111-4111-8111-111111111111", ...electronEnv };
  const daemon = spawn(paseocli, ["daemon", "run"], { env, stdio: "ignore" });
  const closed = once(daemon, "close");
  const client = createHostClient(host, { clientId: "hosted-accounts", clientType: "cli" });
  t.after(async () => { await client.close(); daemon.kill("SIGTERM"); await closed; relay.close(); await rm(home, { recursive: true, force: true }); });
  await waitForDaemon(daemon, exec, paseocli, { env, timeout: 5000 });
  await client.connect();
  await until(() => client.listPlugins(), items => items.some(plugin => plugin.id === "buzz-setup" && plugin.status === "running"));
  const { targetRevision, hosted } = await client.invokePluginRpc("buzz-setup", "setup.status", {});
  assert.equal(hosted, true);
  // Accounts and Agent accounts load together; both answer.
  const [listed, roster] = await Promise.all([
    client.invokePluginRpc("buzz-setup", "setup.work-accounts.list", { targetRevision }),
    client.invokePluginRpc("buzz-setup", "setup.work-accounts.roster", { targetRevision }),
  ]);
  assert.equal(listed.accounts[0].alias, "a@example.invalid");
  const connected = await client.invokePluginRpc("buzz-setup", "setup.work-accounts.connect",
    { targetRevision, revision: "4", provider: "claude" });
  assert.equal(connected.revision, "4");
  assert.deepEqual(roster.workers, [{ agent: "d1".repeat(32), name: "Scout", accounts: ["wa_" + "c".repeat(26)] }]);
  assert.equal(roster.accounts[0].exhausted_until, 1800000000);
  const code = "AbC123-xyz_9#state-42";
  const reply = await client.invokePluginRpc("buzz-setup", "setup.provider.connect-code",
    { targetRevision, account: "wa_" + "c".repeat(26), provider: "claude", attempt: "pod-uid-1", code });
  assert.equal(reply.state, "verifying");
  await assert.rejects(client.invokePluginRpc("buzz-setup", "setup.work-accounts.revoke",
    { targetRevision, revision: "4", account: "wa_" + "c".repeat(26) }), /needs your owner key/);
  await assert.rejects(client.invokePluginRpc("buzz-setup", "setup.work-accounts.enable-codex",
    { targetRevision, revision: "4", account: "wa_" + "b".repeat(26) }), /personal host/);
  // A subscription token for the hosted Paseo assistant: stdin only, and never in a reply.
  const token = "sk-ant-oat01-Fixture_Secret";
  const setToken = (value) => client.invokePluginRpc("buzz-setup", "setup.work-accounts.set-token",
    { targetRevision, revision: "4", account: "wa_" + "c".repeat(26), token: value });
  const stored = await setToken(token);
  assert.equal(stored.accounts[0].token, true);
  assert.ok(!JSON.stringify(stored).includes(token), "a reply carried the token");
  assert.equal((await setToken(null)).accounts[0].token, undefined);
  await assert.rejects(setToken(`${token}-undelivered`), error => error.message.includes("Saved, but your hosted Paseo daemon was not updated.") && !error.message.includes(token));
  await assert.rejects(setToken(`${token}-older`), /cannot use accounts in Paseo yet/);
  await assert.rejects(setToken("sk-ant-api03-not-a-subscription"), error => !error.message.includes("sk-ant-api03"));
  await writeFile(join(home, "pending"), "");
  await assert.rejects(client.invokePluginRpc("buzz-setup", "setup.work-accounts.assign", {
    targetRevision, agent: "d1".repeat(32), revision: "1", routes: [{ provider: "claude", account: listed.accounts[0].id }],
  }), /Refresh accounts/);
  // Gateway-allowed pool, model policy, persona level, discard, renew, and daemon-only credentials.
  const pooled = await client.invokePluginRpc("buzz-setup", "setup.work-accounts.pool",
    { targetRevision, revision: "4", tiers: [[listed.accounts[0].id]] });
  assert.deepEqual(pooled.pool.tiers, [[listed.accounts[0].id]]);
  const policed = await client.invokePluginRpc("buzz-setup", "setup.work-accounts.set-model-policy", {
    targetRevision, revision: "6", policy: {
      version: 1, default_level: "standard",
      levels: { standard: { claude: { model: "claude-sonnet-4-6", effort: "medium" } } },
    },
  });
  assert.equal(policed.model_policy.default_level, "standard");
  const leveled = await client.invokePluginRpc("buzz-setup", "setup.work-accounts.set-level",
    { targetRevision, agent: "d1".repeat(32), revision: "1", level: "deep" });
  assert.equal(leveled.level, "deep");
  const renewed = await client.invokePluginRpc("buzz-setup", "setup.provider.renew",
    { targetRevision, account: listed.accounts[0].id, provider: "claude" });
  assert.equal(renewed.state, "starting");
  const discarded = await client.invokePluginRpc("buzz-setup", "setup.work-accounts.discard",
    { targetRevision, revision: "4", account: listed.accounts[0].id });
  assert.deepEqual(discarded.accounts, []);
  const credStatus = await client.invokePluginRpc("buzz-setup", "setup.credentials.status", { targetRevision });
  assert.equal(credStatus.profile.github_login, "ada-l");
  assert.equal(credStatus.delegation.active, true);
  // Malformed/empty profile stdout degrades gracefully to profile: null without failing the RPC.
  await writeFile(join(home, "bad-profile"), "");
  const degradedStatus = await client.invokePluginRpc("buzz-setup", "setup.credentials.status", { targetRevision });
  assert.equal(degradedStatus.profile, null);
  assert.equal(degradedStatus.delegation.active, true);
  const credSaved = await client.invokePluginRpc("buzz-setup", "setup.credentials.set",
    { targetRevision, github_read_token: "github_pat_fixtureToken" });
  assert.equal(credSaved.credential_presence.github_read_token, true);
  await assert.rejects(client.invokePluginRpc("buzz-setup", "setup.credentials.set",
    { targetRevision, github_read_token: "github_pat_wrongUser" }), /different GitHub account/);
  const recorded = (await readFile(calls, "utf8")).trim().split("\n").map(line => JSON.parse(line));
  assert.deepEqual(recorded.slice(0, 10).map(({ args }) => args.slice(args.indexOf("work-accounts"))),
    [["work-accounts", "list"], ["work-accounts", "roster"], ["work-accounts", "connect"],
      ["work-accounts", "signin-code"], ["work-accounts", "revoke"], ["work-accounts", "set-token"],
      ["work-accounts", "set-token"], ["work-accounts", "set-token"], ["work-accounts", "set-token"], ["work-accounts", "list"]]);
  for (const call of recorded) {
    if (!call.args.includes("delegation")) assert.equal(call.manager, manager, "the manager key comes from the relay's NIP-11");
    assert.equal(call.key, gatewayKey, "the gateway key signs");
    assert.ok(!call.args.join(" ").includes(code), "the code reached argv");
    assert.ok(!call.args.join(" ").includes("sk-ant-"), "the token reached argv");
    assert.ok(!call.args.join(" ").includes("github_pat_"), "the github read token reached argv");
  }
  assert.deepEqual(JSON.parse(recorded[5].input), { revision: "4", account: "wa_" + "c".repeat(26), token });
  assert.deepEqual(JSON.parse(recorded[6].input), { revision: "4", account: "wa_" + "c".repeat(26), token: null });
  assert.deepEqual(JSON.parse(recorded[2].input), { revision: "4", provider: "claude" });
  assert.equal(JSON.parse(recorded[3].input).code, code);
});
