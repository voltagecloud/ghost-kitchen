import assert from "node:assert/strict";
import { test } from "node:test";
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { reconcileManagedConfig, configuredOwnedAgents, preserveOmittedManagedProfiles } from "./managed-config.mjs";
import { patchNativeProfiles, patchPackageRoots } from "./patch-native-profiles.mjs";
import { withAgents } from "./providers.mjs";

const owner = "a".repeat(64);
const agent = { id: "frigg", label: "Frigg", agent: "b".repeat(64) };
const env = { BUZZ_PASEO_OWNER: owner, PASEO_HOME: "/test", BUZZ_PASEO_AGENTS_FILE: "/roster" };
const missing = async () => { throw Object.assign(new Error("missing"), { code: "ENOENT" }); };

test("missing mount derives current owned roster, never stale startup environment", async () => {
  const config = withAgents({ daemon: {} }, [agent], owner);
  const next = await reconcileManagedConfig(config, { env: { ...env, BUZZ_PASEO_AGENTS: "[]" }, read: missing });
  assert.equal(next.agents.providers.frigg.command[2], "--agent");
  assert.equal(next.daemon.agentProfiles.length, 1);
  assert.equal(next.daemon.agentProfiles[0].provider, "frigg");
  assert.equal(next.daemon.agentProfiles[0].model, "buzz");
});

test("the threads entry follows BUZZ_PASEO_PLUGIN_PROVIDERS in the given env, not the process env", async () => {
  const roster = async (file) => file === "/roster" ? JSON.stringify([agent]) : missing();
  const full = await reconcileManagedConfig({ daemon: {} }, { env, read: roster });
  assert.equal(full.agents.providers["buzz-threads"].extends, "acp");
  assert.ok(full.agents.providers["buzz-threads"].command.includes("--threads"));
  const override = await reconcileManagedConfig(full, { env: { ...env, BUZZ_PASEO_PLUGIN_PROVIDERS: "1" }, read: roster });
  assert.equal(override.agents.providers["buzz-threads"].extends, undefined);
  assert.equal(override.agents.providers["buzz-threads"].command, undefined);
});

test("invalid or unreadable input fails without mutating existing config", async () => {
  const config = withAgents({ daemon: {} }, [agent], owner);
  const snapshot = JSON.stringify(config);
  await assert.rejects(reconcileManagedConfig(config, { env, read: async () => "{bad" }));
  await assert.rejects(reconcileManagedConfig(config, { env, read: async () => { throw Object.assign(new Error("denied"), { code: "EACCES" }); } }));
  assert.equal(JSON.stringify(config), snapshot);
});

test("empty authoritative list removes generated profiles but preserves user profile", async () => {
  const config = await reconcileManagedConfig({ daemon: { agentProfiles: [{ id: "user", name: "Mine", provider: "codex" }] } }, { env, read: async (file) => file === "/roster" ? JSON.stringify([agent]) : missing() });
  const next = await reconcileManagedConfig(config, { env, read: async (file) => file === "/roster" ? "[]" : missing() });
  assert.deepEqual(next.daemon.agentProfiles, [{ id: "user", name: "Mine", provider: "codex" }]);
});

test("stock adapter fails closed on changed seam or repeated patch", () => {
  const store = '    const daemon = mergeMutableDaemonPatch(persisted.daemon, patch, persistRelayEnabled);\n' + '        return this.enqueue(() => this.applySupportedPatch(pickSupportedPatchFields(MutableDaemonConfigPatchSchema.parse(typeof partial === "function" ? partial(this.current) : partial))));\n' + "        const persisted = await loadPersistedConfigAsync(this.paseoHome, this.logger);\n        const resolved = this.reloadSource.resolve(persisted);";
  const persisted = "agentProfiles: z.array(AgentProfileSchema).optional(),";
  const patched = patchNativeProfiles(store, persisted);
  assert.match(patched.store, /await reconcileManagedConfig/);
  assert.match(patched.persisted, /buzzManagedAgentProfiles/);
  assert.match(patched.persisted, /defaultName: z\.string\(\), notesSeeded: z\.boolean\(\)\.optional\(\),/);
  assert.throws(() => patchNativeProfiles(patched.store, patched.persisted), /already applied/);
  assert.throws(() => patchNativeProfiles("changed", persisted), /Review Paseo/);
});


test("owned roster extraction excludes assistants, shared threads and another owner", () => {
  const config = withAgents({ daemon: {} }, [agent], owner);
  config.agents.providers.assistant = { extends: "codex" };
  config.agents.providers.foreign = { ...config.agents.providers.frigg, command: ["buzz", "acp-bridge", "--agent", "c".repeat(64), "--owner", "d".repeat(64)] };
  assert.deepEqual(configuredOwnedAgents(config, owner), [agent]);
});

test("changes to the roster keep the static prompt and never read the old workspace file", async () => {
  const inputs = [];
  const config = await reconcileManagedConfig({ daemon: { appendSystemPrompt: "Static assistant prompt" } }, {
    env, read: async (file) => {
      inputs.push(file);
      return file === "/roster" ? JSON.stringify([agent]) : missing();
    },
  });
  assert.equal(config.daemon.appendSystemPrompt, "Static assistant prompt");
  assert.equal(config.daemon.agentProfiles.length, 1);
  assert.ok(!inputs.some((file) => file.endsWith("buzz-workspaces-prompt.txt")));
});

test("package adapter validates both compilation trees before writes", () => {
  const home = mkdtempSync(path.join(os.tmpdir(), "profile-patch-"));
  const roots = [path.join(home, "server/server"), path.join(home, "src/server")];
  const store = '    const daemon = mergeMutableDaemonPatch(persisted.daemon, patch, persistRelayEnabled);\n' + '        return this.enqueue(() => this.applySupportedPatch(pickSupportedPatchFields(MutableDaemonConfigPatchSchema.parse(typeof partial === "function" ? partial(this.current) : partial))));\n' + "        const persisted = await loadPersistedConfigAsync(this.paseoHome, this.logger);\n        const resolved = this.reloadSource.resolve(persisted);";
  const schema = "agentProfiles: z.array(AgentProfileSchema).optional(),";
  try {
    for (const root of roots) {
      mkdirSync(root, { recursive: true });
      if (root === roots[0]) writeFileSync(path.join(root, "daemon-config-store.js"), store);
      writeFileSync(path.join(root, "persisted-config.js"), schema);
    }
    writeFileSync(path.join(roots[1], "persisted-config.js"), "unexpected schema");
    assert.throws(() => patchPackageRoots(roots), /Review Paseo/);
    assert.equal(readFileSync(path.join(roots[0], "daemon-config-store.js"), "utf8"), store);
    writeFileSync(path.join(roots[1], "persisted-config.js"), schema);
    patchPackageRoots(roots);
    for (const root of roots) {
      if (root === roots[0]) assert.match(readFileSync(path.join(root, "daemon-config-store.js"), "utf8"), /reconcileManagedConfig/);
      assert.match(readFileSync(path.join(root, "persisted-config.js"), "utf8"), /retired: z.array/);
    }
  } finally { rmSync(home, { recursive: true, force: true }); }
});


test("native stale-list protection keeps only omitted active managed entries", () => {
  const active = { id: "active", name: "Custom", provider: "frigg" };
  const retired = { id: "retired", name: "Gone", provider: "gone" };
  const user = { id: "user", name: "User", provider: "codex" };
  const current = { agentProfiles: [active, retired, user] };
  const persisted = { daemon: { buzzManagedAgentProfiles: { profiles: [{ id: "active" }], retired: [{ id: "retired" }] } } };
  assert.deepEqual(preserveOmittedManagedProfiles(current, { agentProfiles: [] }, persisted), { agentProfiles: [active] });
  const edit = { ...active, name: "Explicit edit" };
  assert.deepEqual(preserveOmittedManagedProfiles(current, { agentProfiles: [edit] }, persisted), { agentProfiles: [edit] });
});

test("reload applies cached abouts as notes; an unreadable cache keeps notes and never blocks removal", async () => {
  const cachePath = "/test/buzz-agent-abouts.json";
  const files = (roster, cache) => async (file) => file === "/roster" ? JSON.stringify(roster) : file === cachePath ? cache() : missing();
  const enrolled = await reconcileManagedConfig({ daemon: {} }, { env, read: files([agent], missing) });
  const cached = async () => JSON.stringify({ version: 1, enrollments: { [agent.agent]: enrolled.daemon.buzzManagedAgentProfiles.profiles[0].enrollment }, abouts: { [agent.agent]: "Plans work.\nSecond line" } });
  const noted = await reconcileManagedConfig(enrolled, { env, read: files([agent], cached) });
  assert.equal(noted.daemon.agentProfiles[0].notes, "Plans work. Second line");
  assert.equal(noted.daemon.buzzManagedAgentProfiles.profiles[0].notesSeeded, true);
  for (const cache of [missing, async () => "{bad", async () => { throw Object.assign(new Error("denied"), { code: "EACCES" }); }, async () => "x".repeat(256 * 1024 + 1)]) {
    assert.deepEqual(await reconcileManagedConfig(noted, { env, read: files([agent], cache) }), noted);
    const removed = await reconcileManagedConfig(noted, { env, read: files([], cache) });
    assert.deepEqual(removed.daemon.agentProfiles, []);
  }
  const withoutHome = await reconcileManagedConfig(noted, { env: { ...env, PASEO_HOME: undefined }, read: files([agent], cached) });
  assert.deepEqual(withoutHome.daemon.agentProfiles, noted.daemon.agentProfiles);
});

test("reload rebuilds work account providers from the mounted file and never touches user providers", async () => {
  const accountsPath = "/accounts.json";
  const account = { id: `wa_${"a".repeat(26)}`, provider: "codex", alias: "Acme GPT", token: "at-synthetic-account" };
  const providerId = `wa-${"a".repeat(26)}`;
  const accountsEnv = { BUZZ_PASEO_WORK_ACCOUNTS_FILE: accountsPath };
  const files = (accounts) => async (file) => file === accountsPath && accounts !== null ? accounts : missing();
  const user = { extends: "claude", label: "Mine" };
  const start = { daemon: {}, agents: { providers: { codex: { enabled: false }, "wa-user": user, [`wa-${"z".repeat(26)}`]: { label: "stale" } } } };
  // Accounts apply without an enrolled owner.
  const added = await reconcileManagedConfig(start, { env: accountsEnv, read: files(JSON.stringify({ version: 1, accounts: [account] })) });
  assert.deepEqual(Object.keys(added.agents.providers), ["codex", "wa-user", providerId]);
  assert.equal(added.agents.providers[providerId].extends, "codex");
  assert.equal(added.agents.providers[providerId].label, "Personal assistant (ChatGPT · Acme GPT)");
  assert.equal(JSON.stringify(added).includes(account.token), false, "config.json never holds a token");
  // With an owner, Buzz agents and accounts reconcile together.
  const both = await reconcileManagedConfig(added, { env: { ...env, ...accountsEnv }, read: async (file) =>
    file === "/roster" ? JSON.stringify([agent]) : files(JSON.stringify({ version: 1, accounts: [account] }))(file) });
  assert.ok(both.agents.providers.frigg && both.agents.providers[providerId]);
  // v2 accounts (Codex broker grant + Gemini) reconcile without leaking secrets.
  const geminiId = `wa_${"e".repeat(26)}`;
  const geminiProviderId = `wa-${"e".repeat(26)}`;
  const geminiLogin = Buffer.from(JSON.stringify({ auth_method: "consumer", id_token_email: "alice@voltage.cloud", token: { access_token: "synthetic-gem" } })).toString("base64");
  const codexGrantAccount = {
    id: account.id, provider: "codex", alias: "Acme Broker",
    grant: { url: "https://codex-refresh.buzz-sandbox-manager.svc.cluster.local:8443/oauth/token", ca_certificate: "-----BEGIN CERTIFICATE-----\nfixture", refresh_token: `${account.id}.${"f".repeat(32)}.seed` },
  };
  const v2 = await reconcileManagedConfig(start, {
    env: accountsEnv,
    read: files(JSON.stringify({ version: 2, accounts: [codexGrantAccount, { id: geminiId, provider: "gemini", alias: "Acme Gemini", login: geminiLogin }] })),
  });
  assert.equal(v2.agents.providers[providerId].extends, "codex");
  assert.equal(v2.agents.providers[geminiProviderId].extends, "acp");
  assert.equal(v2.agents.providers[geminiProviderId].label, "Personal assistant (Gemini · Acme Gemini)");
  assert.equal(v2.agents.providers[geminiProviderId].options.auto_accept, false);
  assert.equal(JSON.stringify(v2).includes(geminiLogin), false, "config.json never holds a Gemini login");
  assert.equal(JSON.stringify(v2).includes(codexGrantAccount.grant.refresh_token), false, "config.json never holds a broker grant");
  // An invalid file keeps the current account providers; reload still succeeds.
  for (const invalid of ['{"version":3,"accounts":[]}', "{bad", "x".repeat(256 * 1024 + 1)]) {
    assert.deepEqual(await reconcileManagedConfig(added, { env: accountsEnv, read: files(invalid) }), added);
  }
  assert.deepEqual(await reconcileManagedConfig(added, { env: accountsEnv, read: async () => { throw Object.assign(new Error("denied"), { code: "EACCES" }); } }), added);
  // A missing file means no accounts: only the reserved ids are removed.
  const removed = await reconcileManagedConfig(added, { env: accountsEnv, read: files(null) });
  assert.deepEqual(removed.agents.providers, { codex: { enabled: false }, "wa-user": user });
  // No accounts and none configured: the config object is returned unchanged.
  const plain = { daemon: {} };
  assert.equal(await reconcileManagedConfig(plain, { env: accountsEnv, read: files(null) }), plain);
});

test("claude-managed-settings.json blocks untrusted repository hooks and project MCP servers", () => {
  const settings = JSON.parse(readFileSync(new URL("./claude-managed-settings.json", import.meta.url), "utf8"));
  assert.equal(settings.allowManagedHooksOnly, true);
  assert.equal(settings.enableAllProjectMcpServers, false);
});
