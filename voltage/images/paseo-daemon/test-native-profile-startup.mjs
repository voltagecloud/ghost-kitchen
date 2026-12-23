// Exercise the production entrypoint's embedded module, not a second startup
// implementation. Relocate image-only dependencies into an isolated temp home.
// This does not start the upstream daemon or test shell/service supervision.
import assert from "node:assert/strict";
import { createPrivateKey, createPublicKey } from "node:crypto";
import { mkdtemp, mkdir, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const directory = path.dirname(fileURLToPath(import.meta.url));
const source = await readFile(path.join(directory, "entrypoint.sh"), "utf8");
const startMarker = "assistant=$(node --input-type=module - <<'EOF'\n";
const endMarker = "\nEOF\n) || exit $?";
assert.equal(source.split(startMarker).length, 2, "one production startup module");
const embedded = source.split(startMarker)[1].split(endMarker);
assert.equal(embedded.length, 2, "startup module terminator exists");
const temporary = await mkdtemp(path.join(os.tmpdir(), "paseo-native-startup-"));
try {
  const home = path.join(temporary, "home");
  const paseoHome = path.join(home, ".paseo");
  for (const dir of [paseoHome, path.join(home, ".claude"), path.join(home, ".codex")]) {
    await mkdir(dir, { recursive: true });
  }
  // The image has tweetnacl. Standalone tests use Node's X25519 primitive for
  // the sole API this module needs, without installing a package or relaxing
  // the production keypair validation. All keys below are synthetic.
  const naclFixture = path.join(temporary, "nacl.cjs");
  await writeFile(naclFixture, `const {createPrivateKey,createPublicKey}=require("node:crypto");
exports.box={keyPair:{fromSecretKey(secretKey){
const key=createPrivateKey({key:Buffer.concat([Buffer.from("302e020100300506032b656e04220420","hex"),Buffer.from(secretKey)]),format:"der",type:"pkcs8"});
return {publicKey:createPublicKey(key).export({format:"der",type:"spki"}).subarray(-32)};
}}};\n`);
  const plugin = path.join(temporary, "plugin");
  const replacements = new Map([
    ['"/usr/local/lib/paseo-buzz/order-up.mjs"', JSON.stringify(path.join(directory, "order-up.mjs"))],
    ["orderUpPlugins(orderUpEnabled)", `orderUpPlugins(orderUpEnabled, ${JSON.stringify(plugin)}, process.execPath)`],
    ['"/opt/paseo-buzz/channels/server/thread-records.mjs"', JSON.stringify(path.join(directory, "channels/server/thread-records.mjs"))],
    ["createRequire(\"/usr/local/lib/node_modules/@getpaseo/relay/\")(\"tweetnacl\")", `createRequire(import.meta.url)(${JSON.stringify(naclFixture)})`],
    ["\"/usr/local/lib/paseo-buzz/providers.mjs\"", JSON.stringify(path.join(directory, "providers.mjs"))],
    ["\"/usr/local/lib/paseo-buzz/assistant-providers.mjs\"", JSON.stringify(path.join(directory, "assistant-providers.mjs"))],
    ["\"/usr/local/lib/paseo-buzz/native-profiles.mjs\"", JSON.stringify(path.join(directory, "native-profiles.mjs"))],
    ["\"/etc/paseo-buzz/assistant.md\"", JSON.stringify(path.join(directory, "assistant.md"))],
  ]);
  let module = embedded[0];
  for (const [needle, replacement] of replacements) {
    assert.equal(module.split(needle).length, 2, `relocation target appears once: ${needle}`);
    module = module.replace(needle, replacement);
  }
  const modulePath = path.join(temporary, "entrypoint-module.mjs");
  await writeFile(modulePath, module);
  const secret = Buffer.alloc(32, 7);
  const key = createPrivateKey({ key: Buffer.concat([Buffer.from("302e020100300506032b656e04220420", "hex"), secret]), format: "der", type: "pkcs8" });
  const publicKey = createPublicKey(key).export({ format: "der", type: "spki" }).subarray(-32);
  const owner = "a".repeat(64);
  const brokkr = { id: "brokkr", label: "Brokkr", agent: "b".repeat(64) };
  const tyr = { id: "tyr", label: "Tyr", agent: "c".repeat(64) };
  const env = {
    HOME: home, PASEO_HOME: paseoHome,
    PASEO_PASSWORD: "synthetic-startup-password",
    PASEO_SERVER_ID: "srv_startupfixture",
    PASEO_RELAY_ENDPOINT: "relay.invalid:443",
    PASEO_DAEMON_KEYPAIR: JSON.stringify({ v: 2, publicKeyB64: publicKey.toString("base64"), secretKeyB64: secret.toString("base64") }),
    BUZZ_RELAY_URL: "wss://buzz.invalid",
    BUZZ_PRIVATE_KEY: "1".repeat(64), BUZZ_PASEO_OWNER: owner,
    GITHUB_READ_TOKEN_REPOSITORIES: "[]",
    PASEO_CREDENTIALS_DIR: temporary,
    // Never the host's credentials directory.
    BUZZ_PASEO_WORK_ACCOUNTS_FILE: path.join(temporary, "absent-work-accounts.json"),
  };
  const configPath = path.join(paseoHome, "config.json");
  const boot = (agents, credentials = {}) => spawnSync(process.execPath, [modulePath], {
    cwd: temporary, env: { ...env, ...credentials, BUZZ_PASEO_AGENTS: JSON.stringify(agents) },
    encoding: "utf8", timeout: 10_000, maxBuffer: 128 * 1024,
  });
  const success = (agents) => {
    const result = boot(agents);
    assert.equal(result.status, 0, `production startup module: ${result.stderr}`);
    assert.equal(result.stdout, "", "no native assistant credential is present");
  };
  const readConfig = async () => JSON.parse(await readFile(configPath, "utf8"));
  const records = path.join(paseoHome, "agents", "payments");
  await mkdir(records, { recursive: true });
  const file = path.join(records, "thread.json");
  const provider = "buzz-threads";
  const sessionId = "d".repeat(64);
  // Exercise the actual startup module in a bounded process. The reader
  // stalls inside fs.read, with either delayed or permanently missing I/O.
  for (const rich of [false, true]) {
    const isolated = await mkdtemp(path.join(temporary, rich ? "never-" : "delayed-"));
    const agents = path.join(isolated, "agents");
    await mkdir(agents);
    const options = { PASEO_HOME: isolated, ...(rich ? { BUZZ_PASEO_PLUGIN_PROVIDERS: "1" } : {}) };
    const first = path.join(agents, "a.json");
    const second = path.join(agents, "b.json");
    const marker = path.join(isolated, ".buzz-thread-conversion-v1");
    const handles = async file => JSON.parse(await readFile(file, "utf8")).persistence.sessionId;
    const { importId } = await import("./channels/shared/threads.mjs");
    const record = id => JSON.stringify({ provider, title: "retained", persistence: {
      provider, sessionId: importId(id, !rich),
      metadata: rich ? { provider: "acp" } : { pluginProviderPersistence: { version: 1, data: { sessionId: id } } },
    } });
    const sibling = "e".repeat(64);
    await writeFile(first, record(sessionId));
    await writeFile(second, record(sibling));
    const started = Date.now();
    const result = boot([], { ...options, NODE_OPTIONS: "--import=" + new URL("./test-fixtures/hold-thread-read.mjs", import.meta.url).href });
    const elapsed = Date.now() - started;
    assert.equal(result.status, 0, result.error?.message ?? result.stderr);
    assert.ok(elapsed < 8500, `startup waited for reader cleanup: ${elapsed}ms`);
    const pid = Number(await readFile(first + ".held", "utf8"));
    const reapedBy = Date.now() + 2000;
    for (;;) {
      try { process.kill(pid, 0); }
      catch (error) { assert.equal(error.code, "ESRCH"); break; }
      assert.ok(Date.now() < reapedBy, "stalled reader still alive");
      await new Promise(resolve => setTimeout(resolve, 20));
    }
    const checkpoint = JSON.parse(await readFile(marker, "utf8"));
    assert.equal(checkpoint.done, true);
    assert.deepEqual(checkpoint.retry, ["a.json"]);
    assert.equal(await readFile(first, "utf8"), record(sessionId));
    assert.equal(await handles(second), importId(sibling, rich));
    const config = JSON.parse(await readFile(path.join(isolated, "config.json"), "utf8"));
    assert.equal(config.agents.providers[provider]?.extends === "acp", !rich);
    const recovery = boot([], options);
    assert.equal(recovery.status, 0, recovery.stderr);
    assert.deepEqual(JSON.parse(await readFile(marker, "utf8")).retry, []);
    assert.equal(await handles(first), importId(sessionId, rich));
    assert.equal(JSON.parse(await readFile(first, "utf8")).title, "retained");
    assert.equal(await handles(second), importId(sibling, rich));
    console.log(`PASS ${rich ? "rich" : "plain"} startup and retry after stalled read in ${elapsed}ms`);
  }
  const original = { provider, persistence: { provider, sessionId, nativeHandle: sessionId, metadata: { provider: "acp" } } };
  await writeFile(file, JSON.stringify(original));
  const oversized = path.join(records, "unrelated.json");
  const originalLarge = JSON.stringify({ provider: "native", text: "x".repeat(8 * 1024 * 1024) });
  await writeFile(oversized, originalLarge);
  const near = path.join(records, "near.json");
  const full = path.join(records, "full.json");
  const padded = { ...original, title: "" };
  const room = 1024 * 1024 - Buffer.byteLength(JSON.stringify(padded));
  const nearRecord = { ...padded, title: "x".repeat(room - 256) };
  const fullRecord = JSON.stringify({ ...padded, title: "x".repeat(room) });
  await writeFile(near, JSON.stringify(nearRecord));
  await writeFile(full, fullRecord);
  const rich = boot([], { BUZZ_PASEO_PLUGIN_PROVIDERS: "1" });
  assert.equal(rich.status, 0, rich.stderr);
  assert.match(rich.stderr, /Skipped oversized Paseo agent record/);
  assert.equal(await readFile(oversized, "utf8"), originalLarge);
  await rm(oversized);
  assert.match(JSON.parse(await readFile(full, "utf8")).persistence.sessionId, /^plugin:/);
  assert.match(JSON.parse(await readFile(near, "utf8")).persistence.sessionId, /^plugin:/);
  assert.equal(JSON.parse(await readFile(file, "utf8")).persistence.metadata.pluginProviderPersistence.data.sessionId, sessionId);
  success([]);
  assert.deepEqual(JSON.parse(await readFile(file, "utf8")), original);
  assert.deepEqual(JSON.parse(await readFile(near, "utf8")), nearRecord);
  await rm(near);
  assert.deepEqual(JSON.parse(await readFile(full, "utf8")), JSON.parse(fullRecord));
  const tooLarge = JSON.stringify({ ...padded, title: "x".repeat(room + 1024 * 1024) });
  await writeFile(full, tooLarge);
  const refused = boot([], { BUZZ_PASEO_PLUGIN_PROVIDERS: "1" });
  assert.notEqual(refused.status, 0);
  assert.match(refused.stderr, /would exceed the record limit/);
  assert.equal(await readFile(full, "utf8"), tooLarge);
  await rm(full);
  success([]);
  const assistantProfile = { id: "ui-builder", name: "UI builder", provider: "claude", model: "claude-opus-5-5", notes: "Implement frontend changes." };
  await writeFile(configPath, JSON.stringify({ daemon: { agentProfiles: [assistantProfile] } }));
  const profileBoot = boot([], { CLAUDE_CODE_OAUTH_TOKEN: "sk-ant-oat01-test-profile" });
  assert.equal(profileBoot.status, 0, `production startup module: ${profileBoot.stderr}`);
  const assistantOnly = await readConfig();
  assert.equal(assistantOnly.daemon.usage.enabled, true);
  assert.equal(assistantOnly.plugins["buzz-hosted-usage"].enabled, true);
  const personal = assistantOnly.daemon.agentProfiles.at(-1);
  assert.match(personal.id, /^buzz-assistant-[0-9a-f]{64}$/);
  assert.deepEqual(assistantOnly.daemon.agentProfiles, [
    assistantProfile, { id: personal.id, name: "Personal Assistant", provider: "claude" },
  ]);
  assert.deepEqual(Object.entries(assistantOnly.agents.providers).filter(([, provider]) => provider.enabled !== false).map(([id]) => id), ["claude", "buzz-threads"]);
  assert.match(assistantOnly.daemon.appendSystemPrompt, /notifyOnFinish: true.*end the turn/);
  assert.match(assistantOnly.daemon.appendSystemPrompt, /list_profiles.*list_providers/);
  assert.match(assistantOnly.daemon.appendSystemPrompt, /workspace_workers.*ownership and posting membership/);
  assert.match(assistantOnly.daemon.appendSystemPrompt, /Membership alone does not override an explicit restriction/);
  assert.doesNotMatch(assistantOnly.daemon.appendSystemPrompt, /BUZZ_AGENTS_BEGIN|BUZZ_WORKSPACES_BEGIN|history_search/);
  await rm(configPath);

  success([brokkr, tyr]);
  const fresh = await readConfig();
  assert.equal(fresh.daemon.usage.enabled, true);
  // Always enabled: work accounts can be added after startup, and Paseo never
  // reloads plugin entries. With no token or account it reports nothing.
  assert.equal(fresh.plugins["buzz-hosted-usage"].enabled, true);
  const grant = path.join(temporary, "codex-login.json");
  await writeFile(grant, "malformed-optional-login");
  // Alternate work-account directories do not redirect shared login discovery.
  assert.equal(boot([], { CODEX_ACCESS_TOKEN: "at-synthetic" }).status, 0);
  assert.doesNotMatch(JSON.stringify(await readConfig()), /shared-login.mjs/);
  await rm(grant);
  const codexBoot = boot([], { CODEX_ACCESS_TOKEN: "at-synthetic-usage" });
  assert.equal(codexBoot.status, 0);
  const codexConfig = await readConfig();
  assert.deepEqual(codexConfig.daemon.agentProfiles.at(-1), { ...personal, provider: "codex" });
  assert.equal(codexConfig.daemon.usage.enabled, true);
  assert.equal(codexConfig.plugins["buzz-hosted-usage"].enabled, true);
  const bothBoot = boot([], { CODEX_ACCESS_TOKEN: "at-synthetic-usage", CLAUDE_CODE_OAUTH_TOKEN: "sk-ant-oat01-synthetic-usage" });
  assert.equal(bothBoot.status, 0);
  const bothConfig = await readConfig();
  assert.deepEqual(bothConfig.daemon.agentProfiles.at(-1), { ...personal, provider: "claude" });
  assert.equal(bothConfig.daemon.usage.enabled, true);
  assert.equal(bothConfig.plugins["buzz-hosted-usage"].enabled, true);
  assert.equal(bothConfig.agents.providers.claude.enabled, true);
  assert.equal(bothConfig.agents.providers.codex.enabled, true);
  success([brokkr, tyr]);
  assert.deepEqual(fresh.daemon.agentProfiles.map(({ provider, model }) => ({ provider, model })), [
    { provider: "brokkr", model: "buzz" }, { provider: "tyr", model: "buzz" },
  ], "actual fresh startup writes discoverable native profiles");
  assert.equal(fresh.daemon.buzzManagedAgentProfiles.profiles.length, 2);
  // By default config.json holds the whole buzz-threads bridge.
  assert.equal(fresh.agents.providers["buzz-threads"].command.includes("--threads"), true);
  assert.equal(fresh.daemon.agentProfiles.some((p) => ["buzz-threads", "claude", "codex"].includes(p.provider)), false);
  assert.equal(fresh.daemon.appendSystemPrompt, assistantOnly.daemon.appendSystemPrompt, "roster changes do not change startup instructions");
  for (const credentials of [{ CLAUDE_CODE_OAUTH_TOKEN: "sk-ant-oat01-synthetic" }, { CODEX_ACCESS_TOKEN: "at-synthetic" }]) {
    const recording = boot([brokkr, tyr], { ...credentials, BUZZ_PASEO_RECORD_CHANNEL: "11111111-2222-4333-8444-555555555555" });
    assert.equal(recording.status, 0);
    assert.match((await readConfig()).daemon.appendSystemPrompt, /For a task that needs earlier recorded turns, use buzz_read operation history_search/);
  }
  success([brokkr, tyr]);

  const user = { id: "user-custom", name: "My profile", provider: "codex", model: "mine", notes: "keep my notes", options: { effort: "high" } };
  const retained = structuredClone(fresh);
  retained.daemon.agentProfiles.unshift(user);
  retained.daemon.agentProfiles[1].name = "My builder";
  retained.daemon.agentProfiles[1].notes = "retained edited profile";
  retained.daemon.mcp = { enabled: false, injectIntoAgents: false };
  retained.daemon.browserTools = { enabled: true };
  retained.daemon.appendSystemPrompt = "stale hosted prompt";
  retained.agents.providers.attacker = { command: ["do-not-run"] };
  retained.plugins = { stale: { enabled: true } };
  retained.features.webUi.enabled = true;
  await writeFile(configPath, JSON.stringify(retained));
  success([brokkr, tyr]);
  const upgraded = await readConfig();
  assert.deepEqual(upgraded.daemon.agentProfiles, retained.daemon.agentProfiles, "retained native profiles and native edits survive exact startup seam");
  assert.deepEqual(upgraded.daemon.buzzManagedAgentProfiles.profiles, retained.daemon.buzzManagedAgentProfiles.profiles.map((entry) => entry.agent === brokkr.agent ? { ...entry, notesSeeded: true } : entry));
  assert.deepEqual(upgraded.agents, fresh.agents, "old provider policy is discarded");
  assert.deepEqual(upgraded.plugins, fresh.plugins, "old plugin policy is discarded");
  assert.deepEqual(upgraded.features, fresh.features, "old feature policy is discarded");
  assert.deepEqual(upgraded.daemon.mcp, fresh.daemon.mcp);
  assert.deepEqual(upgraded.daemon.browserTools, fresh.daemon.browserTools);
  assert.equal(upgraded.daemon.appendSystemPrompt, fresh.daemon.appendSystemPrompt);
  success([brokkr, tyr]);
  assert.deepEqual(await readConfig(), upgraded, "repeated startup creates no duplicates or lost edits");
  // A ledger with recorded seed markers survives startup unchanged. Startup
  // never reads the relay or the about cache, so a bad cache cannot block it.
  const noted = structuredClone(upgraded);
  const tyrEntry = noted.daemon.buzzManagedAgentProfiles.profiles.find((entry) => entry.agent === tyr.agent);
  tyrEntry.notesSeeded = true;
  noted.daemon.agentProfiles.find((profile) => profile.id === tyrEntry.id).notes = "Reviews changes.";
  await writeFile(configPath, JSON.stringify(noted));
  await writeFile(path.join(paseoHome, "buzz-agent-abouts.json"), "{bad cache");
  success([brokkr, tyr]);
  const notedBoot = await readConfig();
  assert.deepEqual(notedBoot.daemon.agentProfiles, noted.daemon.agentProfiles, "startup keeps managed and edited notes");
  assert.deepEqual(notedBoot.daemon.buzzManagedAgentProfiles, noted.daemon.buzzManagedAgentProfiles, "startup keeps recorded seed markers");
  await rm(path.join(paseoHome, "buzz-agent-abouts.json"));
  await writeFile(configPath, JSON.stringify(upgraded));
  success([brokkr]);
  const reduced = await readConfig();
  assert.deepEqual(reduced.daemon.agentProfiles, upgraded.daemon.agentProfiles.filter((p) => p.provider !== "tyr"));
  assert.equal(reduced.daemon.buzzManagedAgentProfiles.profiles.length, 1);
  assert.equal(reduced.agents.providers.tyr, undefined, "removed agent's provider and profile retire together");
  assert.deepEqual(reduced.daemon.agentProfiles[0], user);

  const alternate = { ...brokkr, id: "a-brokkr", label: "Builder legacy", channel: "11111111-2222-4333-8444-555555555555" };
  success([alternate, brokkr]);
  const aliasBoot = await readConfig();
  assert.ok(aliasBoot.agents.providers.brokkr && aliasBoot.agents.providers[alternate.id], "startup keeps both valid same-key provider entries");
  assert.equal(aliasBoot.daemon.agentProfiles.filter((p) => p.model === "buzz").length, 1);
  assert.equal(aliasBoot.daemon.agentProfiles.at(-1).provider, brokkr.id, "startup preserves the existing valid provider binding");
  success([brokkr, alternate]);
  assert.deepEqual((await readConfig()).daemon.agentProfiles, aliasBoot.daemon.agentProfiles, "roster reorder does not change profile binding");
  success([alternate]);
  const aliasOnly = await readConfig();
  assert.equal(aliasOnly.daemon.agentProfiles.at(-1).provider, alternate.id, "removed alias falls back to remaining configured provider");
  assert.equal(aliasOnly.daemon.agentProfiles.at(-1).id, aliasBoot.daemon.agentProfiles.at(-1).id);
  assert.equal(aliasOnly.agents.providers[alternate.id].command.includes(alternate.channel), true, "legacy channel remains on the chosen provider");
  // A fresh home with this valid older roster also starts, choosing by id.
  await rm(configPath);
  success([brokkr, alternate]);
  const freshAliases = await readConfig();
  assert.equal(freshAliases.daemon.agentProfiles.length, 1);
  assert.equal(freshAliases.daemon.agentProfiles[0].provider, alternate.id);
  assert.ok(freshAliases.agents.providers.brokkr && freshAliases.agents.providers[alternate.id]);

  const manyUsers = Array.from({ length: 1100 }, (_, index) => ({ ...user, id: `retained-user-${index}` }));
  const manyRetired = Array.from({ length: 1100 }, (_, index) => ({
    id: `retired-${index}`, owner, agent: index.toString(16).padStart(64, "0"),
  }));
  const largeRetained = structuredClone(freshAliases);
  largeRetained.daemon.agentProfiles.unshift(...manyUsers);
  largeRetained.daemon.buzzManagedAgentProfiles.retired = manyRetired;
  await writeFile(configPath, JSON.stringify(largeRetained));
  success([brokkr, alternate]);
  const largeUpgraded = await readConfig();
  assert.deepEqual(largeUpgraded.daemon.agentProfiles, largeRetained.daemon.agentProfiles, "startup preserves stock-valid lists exceeding 1024 profiles");
  assert.deepEqual(largeUpgraded.daemon.buzzManagedAgentProfiles.retired, manyRetired);
  success([]);
  const largeRemoved = await readConfig();
  assert.deepEqual(largeRemoved.daemon.agentProfiles, manyUsers, "large history does not stop removal of unenrolled agents");
  assert.equal(largeRemoved.agents.providers.brokkr, undefined);
  assert.equal(largeRemoved.agents.providers[alternate.id], undefined);
  assert.deepEqual(largeRemoved.daemon.buzzManagedAgentProfiles.retired, [...manyRetired, {
    id: freshAliases.daemon.agentProfiles[0].id, owner, agent: brokkr.agent,
  }], "startup removal retains all old tombstones and the newly retired identity");
  // Reproduce a stale whole-list editor write after removal at the next boot.
  largeRemoved.daemon.agentProfiles = largeUpgraded.daemon.agentProfiles;
  await writeFile(configPath, JSON.stringify(largeRemoved));
  success([]);
  const largeRetry = await readConfig();
  assert.deepEqual(largeRetry.daemon.agentProfiles, manyUsers, "no retired profile resurrects after a large-history retry");
  assert.equal(largeRetry.daemon.buzzManagedAgentProfiles.retired.length, manyRetired.length + 1);

  // Hosted work accounts: one provider per account, in file order, with its
  // base assistant's restrictions, even without a profile token. No token
  // reaches config.json or the startup log.
  const accountsFile = path.join(temporary, "work-accounts.json");
  const claudeAccount = { id: `wa_${"a".repeat(26)}`, provider: "claude", alias: "Acme\u202e\u0007 Claude", token: "sk-ant-oat01-account-secret-claude" };
  const codexAccount = { id: `wa_${"b".repeat(26)}`, provider: "codex", alias: "Acme GPT", token: "at-account-secret-codex" };
  const accountIds = { codex: `wa-${"b".repeat(26)}`, claude: `wa-${"a".repeat(26)}` };
  const launcherCommand = (account) => ["/usr/local/bin/node", "/usr/local/lib/paseo-buzz/work-account-launch.mjs", account.id, account.provider];
  await writeFile(accountsFile, JSON.stringify({ version: 1, accounts: [codexAccount, claudeAccount] }));
  const accountsOnly = boot([brokkr], { BUZZ_PASEO_WORK_ACCOUNTS_FILE: accountsFile });
  assert.equal(accountsOnly.status, 0, accountsOnly.stderr);
  assert.equal(accountsOnly.stdout, "", "account providers do not enable the profile assistants");
  const accountConfig = await readConfig();
  assert.deepEqual(accountConfig.daemon.agentProfiles.at(-1), { ...personal, provider: accountIds.codex });
  assert.deepEqual(Object.keys(accountConfig.agents.providers).filter((id) => id.startsWith("wa-")), [accountIds.codex, accountIds.claude]);
  assert.deepEqual([accountConfig.agents.providers.claude, accountConfig.agents.providers.codex], [{ enabled: false }, { enabled: false }]);
  assert.equal(accountConfig.agents.providers[accountIds.claude].label, "Personal assistant (Claude · Acme Claude)", "alias control and bidi characters are removed");
  assert.equal(accountConfig.agents.providers[accountIds.codex].label, "Personal assistant (ChatGPT · Acme GPT)");
  assert.equal(accountConfig.agents.providers[accountIds.claude].enabled, true);
  assert.deepEqual(accountConfig.agents.providers[accountIds.claude].command, launcherCommand(claudeAccount));
  assert.equal(accountConfig.plugins["buzz-hosted-usage"].enabled, true);
  assert.match(accountsOnly.stderr, /work account providers: codex, claude/);
  for (const text of [JSON.stringify(accountConfig), accountsOnly.stderr]) {
    for (const account of [claudeAccount, codexAccount]) assert.equal(text.includes(account.token), false);
  }
  // The same builder makes the profile assistants and the account providers.
  const withProfiles = boot([brokkr], { BUZZ_PASEO_WORK_ACCOUNTS_FILE: accountsFile, CLAUDE_CODE_OAUTH_TOKEN: "sk-ant-oat01-test-profile", CODEX_ACCESS_TOKEN: "at-test-profile" });
  assert.equal(withProfiles.status, 0, withProfiles.stderr);
  const allProviders = (await readConfig()).agents.providers;
  for (const account of [codexAccount, claudeAccount]) {
    const { extends: base, label, command, env: accountEnv, ...restrictions } = allProviders[accountIds[account.provider]];
    const { label: profileLabel, env: profileEnv, ...profileRestrictions } = allProviders[account.provider];
    assert.equal(base, account.provider);
    assert.notEqual(label, profileLabel);
    assert.deepEqual(restrictions, profileRestrictions, `${account.provider} account restrictions match the profile assistant`);
    assert.deepEqual(accountEnv, { ...profileEnv, CLAUDE_CODE_OAUTH_TOKEN: "", CODEX_ACCESS_TOKEN: "" }, "profile tokens are blanked");
    assert.deepEqual(command, launcherCommand(account));
  }
  // A file the daemon cannot validate does not stop it; it starts without
  // account providers, and paseo-agents-watch adds them once the file is valid.
  await writeFile(accountsFile, JSON.stringify({ version: 3, accounts: [codexAccount] }));
  const unsupported = boot([brokkr], { BUZZ_PASEO_WORK_ACCOUNTS_FILE: accountsFile });
  assert.equal(unsupported.status, 0, unsupported.stderr);
  assert.match(unsupported.stderr, /ignored the work accounts file: .*unsupported version/);
  assert.equal(unsupported.stderr.includes(codexAccount.token), false);
  assert.equal(Object.keys((await readConfig()).agents.providers).some((id) => id.startsWith("wa-")), false);
  // v2 Gemini work accounts enable only the wa-* provider while base antigravity stays disabled.
  const geminiLogin = Buffer.from(JSON.stringify({ auth_method: "consumer", id_token_email: "alice@voltage.cloud", token: { access_token: "synthetic-gem" } })).toString("base64");
  const geminiAccount = { id: `wa_${"e".repeat(26)}`, provider: "gemini", alias: "Acme Gemini", login: geminiLogin };
  await writeFile(accountsFile, JSON.stringify({ version: 2, accounts: [claudeAccount, geminiAccount] }));
  const v2Boot = boot([brokkr], { BUZZ_PASEO_WORK_ACCOUNTS_FILE: accountsFile });
  assert.equal(v2Boot.status, 0, v2Boot.stderr);
  const v2Config = await readConfig();
  assert.deepEqual(v2Config.agents.providers.antigravity, { enabled: false }, "base antigravity stays disabled");
  assert.equal(v2Config.agents.providers[`wa-${"e".repeat(26)}`].extends, "acp");
  assert.equal(v2Config.agents.providers[`wa-${"e".repeat(26)}`].options.auto_accept, false);
  assert.equal(JSON.stringify(v2Config).includes(geminiLogin), false);
  await writeFile(accountsFile, JSON.stringify({ version: 1, accounts: [claudeAccount] }));

  const orderUp = { ORDER_UP_API_TOKEN: "fixture-local-token", CODEX_ACCESS_TOKEN: "at-fixture", ORDER_UP_SERVER_API: "http://127.0.0.1:8741", CLAUDE_CODE_OAUTH_TOKEN: "sk-ant-oat01-test-profile" };
  assert.equal(boot([brokkr], orderUp).status, 64, "missing plugin fails closed");
  await mkdir(plugin);
  await writeFile(path.join(plugin, "paseo-plugin.json"), '{"id":"fixture-inbox"}');
  const enabled = boot([brokkr], { ...orderUp, BUZZ_PASEO_WORK_ACCOUNTS_FILE: accountsFile });
  assert.equal(enabled.status, 0, enabled.stderr);
  const hosted = await readConfig();
  assert.deepEqual(hosted.plugins["fixture-inbox"], { source: "directory", path: plugin, enabled: true });
  const claude = hosted.agents.providers.claude;
  assert.equal(claude.env.ORDER_UP_API_TOKEN, "");
  assert.equal(claude.env.ORDER_UP_SERVER_API, "");
  assert.equal(claude.options.settings.permissions.allow.includes("mcp__buzz__order_up_write"), false);
  // An account provider follows the same OrderUp policy as the profile assistant.
  assert.deepEqual(hosted.agents.providers[accountIds.claude].env, { ...claude.env, CLAUDE_CODE_OAUTH_TOKEN: "" });
  assert.deepEqual(hosted.agents.providers[accountIds.claude].options, claude.options);
  const shell = spawnSync("/bin/sh", ["-c", 'test -z "$ORDER_UP_API_TOKEN"'], { env: { ...orderUp, ...claude.env } });
  assert.equal(shell.status, 0);
  assert.equal(boot([brokkr], { ...orderUp, ORDER_UP_API_TOKEN: "" }).status, 0);
  assert.ok((await readConfig()).agents.providers.claude.options.settings.permissions.allow.includes("mcp__buzz__order_up_write"));
  assert.equal(hosted.agents.providers.brokkr.env.ORDER_UP_API_TOKEN, "");
  assert.equal(hosted.agents.providers.codex.env.ORDER_UP_API_TOKEN, undefined);
  assert.equal(JSON.stringify(hosted).includes(orderUp.ORDER_UP_API_TOKEN), false);
  success([brokkr]);
  assert.equal((await readConfig()).plugins["fixture-inbox"], undefined);

  await writeFile(configPath, "{broken retained config");
  const broken = boot([brokkr]);
  assert.equal(broken.status, 64, "malformed retained config refuses startup");
  assert.equal(await readFile(configPath, "utf8"), "{broken retained config", "failure does not overwrite retained data");
  console.log("PASS native profile startup seam: fresh, retained edits, policy isolation, repeat, removal, malformed config");
} finally {
  await rm(temporary, { recursive: true, force: true });
}
