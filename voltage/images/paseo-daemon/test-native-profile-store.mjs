// Integration test against the installed, patched stock Paseo configuration store.
// Run: node test-native-profile-store.mjs [dist/server/server directory]
import assert from "node:assert/strict";
import { testProfileLookup } from "./test-profile-lookup.mjs";
import { checkOnce, createAboutRefresher } from "./agents-watch.mjs";
import { readAbouts } from "./managed-config.mjs";
import { workspaceWorkers } from "./channels/server/workspace-roster.mjs";
import { mkdtemp, readFile, rm, writeFile, mkdir } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";

const root = process.argv[2] ?? "/usr/local/lib/node_modules/@getpaseo/server/dist/server/server";
const { DaemonConfigStore, toWireDaemonConfig } = await import(pathToFileURL(path.join(root, "daemon-config-store.js")));
const { loadPersistedConfig, savePersistedConfigAsync } = await import(pathToFileURL(path.join(root, "persisted-config.js")));
const supervisorRoot = path.resolve(root, "../../src/server");
const { loadPersistedConfig: loadSupervisorConfig } = await import(pathToFileURL(path.join(supervisorRoot, "persisted-config.js")));
const home = await mkdtemp(path.join(os.tmpdir(), "buzz-native-store-"));
const envKeys = ["PASEO_HOME", "BUZZ_PASEO_OWNER", "BUZZ_PASEO_AGENTS_FILE"];
const savedEnv = Object.fromEntries(envKeys.map((key) => [key, process.env[key]]));
const owner = "a".repeat(64);
const roster = [{ id: "frigg", label: "Frigg", agent: "b".repeat(64) }];
const user = { id: "user-profile", name: "My profile", provider: "codex", notes: "Keep this" };

// These are the same mutable defaults used by stock's config-store reload tests;
// all persistence, validation, serialization, replacement and queue code is stock.
function mutable(config) {
  return {
    relay: { enabled: false }, mcp: { enabled: true, injectIntoAgents: false },
    usage: { enabled: false }, browserTools: { enabled: false },
    providers: config.agents?.providers ?? {}, metadataGeneration: { providers: [] },
    autoArchiveAfterMerge: false, enableTerminalAgentHooks: false,
    idleRuntimeCleanup: true, appendSystemPrompt: config.daemon?.appendSystemPrompt ?? "",
    agentProfiles: config.daemon?.agentProfiles, terminalProfiles: config.daemon?.terminalProfiles,
    cors: { allowedOrigins: [] }, trustedProxies: ["loopback"],
    git: { maxProcessesPerSecond: 64, maxProcessConcurrency: 8 },
    app: { baseUrl: "https://app.paseo.sh" }, pluginsEnabled: false, plugins: {},
  };
}
function storeForHome() {
  const persisted = loadPersistedConfig(home);
  return new DaemonConfigStore(home, mutable(persisted), undefined, {
    reloadSource: { resolve: (next) => ({ mutable: mutable(next), overrideControlledPaths: [] }) },
  });
}

try {
  process.env.PASEO_HOME = home;
  process.env.BUZZ_PASEO_OWNER = owner;
  process.env.BUZZ_PASEO_AGENTS_FILE = path.join(home, "roster.json");
  await writeFile(process.env.BUZZ_PASEO_AGENTS_FILE, JSON.stringify(roster));
  await savePersistedConfigAsync(home, { daemon: { agentProfiles: [user] } });
  const store = storeForHome();
  const beforeEnrollment = structuredClone(store.get().agentProfiles);
  const first = await store.reload();
  assert.ok(first.appliedPaths.includes("daemon.agentProfiles"));
  const profiles = toWireDaemonConfig(store.get()).agentProfiles;
  assert.equal(profiles.length, 2);
  const team = profiles.find((entry) => entry.provider === "frigg");
  assert.ok(team);
  assert.equal(team.model, "buzz");
  assert.equal(store.get().providers.frigg.command.includes(roster[0].agent), true);
  let persisted = loadPersistedConfig(home);
  assert.equal(persisted.daemon.buzzManagedAgentProfiles.profiles[0].id, team.id);
  assert.equal(persisted.daemon.agentProfiles.length, 2);
  assert.equal(loadSupervisorConfig(home).daemon.buzzManagedAgentProfiles.profiles[0].id, team.id);

  // A UI snapshot predating enrollment must not erase a later customization.
  await store.patch({ agentProfiles: store.get().agentProfiles.map((entry) => entry.id === team.id
    ? { ...entry, name: "Customized newly enrolled agent", notes: "Keep managed notes" } : entry) });
  await store.patch({ agentProfiles: beforeEnrollment.map((entry) => ({ ...entry, notes: "Unrelated stale UI edit" })) });
  await store.reload();
  assert.equal(store.get().agentProfiles.find((entry) => entry.id === team.id).name, "Customized newly enrolled agent");
  assert.equal(store.get().agentProfiles.find((entry) => entry.id === team.id).notes, "Keep managed notes");
  assert.equal(store.get().agentProfiles.find((entry) => entry.id === user.id).notes, "Unrelated stale UI edit");
  assert.equal(store.get().agentProfiles.length, 2);

  // The real UI sends a whole list and reconstructs the edited record with only
  // known fields. Queue both write orderings to catch external-writer regressions.
  for (const patchFirst of [true, false]) {
    const name = patchFirst ? "User edit before reload" : "User edit after reload";
    const edit = store.get().agentProfiles.map((entry) => entry.id === team.id
      ? { id: entry.id, name, provider: "frigg", model: "buzz", notes: "Native editor notes" }
      : entry.id === user.id ? { ...entry, name: `${name} personal` } : entry);
    const tasks = patchFirst
      ? [store.patch({ agentProfiles: edit }), store.reload()]
      : [store.reload(), store.patch({ agentProfiles: edit })];
    await Promise.all(tasks);
    await store.reload();
    assert.equal(store.get().agentProfiles.find((entry) => entry.id === team.id).name, name);
    assert.equal(store.get().agentProfiles.find((entry) => entry.id === team.id).notes, "Native editor notes");
    assert.equal(store.get().agentProfiles.find((entry) => entry.id === user.id).name, `${name} personal`);
    assert.equal(store.get().agentProfiles.length, 2);
    assert.deepEqual(loadPersistedConfig(home).daemon.agentProfiles, JSON.parse(JSON.stringify(store.get().agentProfiles)));
  }

  // Seed once through the real store; later snapshots and clears belong to the user.
  const aboutsPath = path.join(home, "buzz-agent-abouts.json");
  const teamProfile = () => store.get().agentProfiles.find((entry) => entry.id === team.id);
  const setAbout = (about) => writeFile(aboutsPath, JSON.stringify({ version: 1, enrollments: { [roster[0].agent]: loadPersistedConfig(home).daemon.buzzManagedAgentProfiles.profiles[0].enrollment }, abouts: { [roster[0].agent]: about } }));
  const editNotes = (notes) => store.patch({ agentProfiles: store.get().agentProfiles.map((entry) => entry.id === team.id
    ? { id: entry.id, name: entry.name, provider: entry.provider, model: entry.model, notes } : entry) });
  await setAbout("Plans work.");
  await store.reload();
  assert.equal(teamProfile().notes, "Native editor notes", "existing custom notes are preserved");
  assert.equal(loadPersistedConfig(home).daemon.buzzManagedAgentProfiles.profiles[0].notesSeeded, true);
  assert.equal(loadSupervisorConfig(home).daemon.buzzManagedAgentProfiles.profiles[0].notesSeeded, true);
  // Establish an old-ledger, empty-note fixture before its first known about.
  const unseeded = loadPersistedConfig(home);
  delete unseeded.daemon.agentProfiles.find((entry) => entry.id === team.id).notes;
  delete unseeded.daemon.buzzManagedAgentProfiles.profiles[0].notesSeeded;
  await savePersistedConfigAsync(home, unseeded);
  await rm(aboutsPath);
  await store.reload();
  let noteReloads = 0;
  let noteWatchState = { applied: JSON.stringify(roster) };
  const checkNotes = () => checkOnce({
    state: noteWatchState, owner, log: () => {},
    readAgents: async () => readFile(process.env.BUZZ_PASEO_AGENTS_FILE, "utf8"),
    readConfig: async () => JSON.parse(await readFile(path.join(home, "config.json"), "utf8")),
    readAbouts: () => readAbouts(process.env),
    reload: async () => { noteReloads++; await store.reload(); return true; },
  });
  assert.equal((await checkNotes()).outcome, "unchanged", "unknown about does not seed");
  await setAbout("Plans work.");
  const firstNote = await checkNotes();
  assert.equal(firstNote.outcome, "reloaded");
  noteWatchState = firstNote.state;
  assert.equal((await checkNotes()).outcome, "unchanged");
  assert.equal(noteReloads, 1, "first about seeds once and converges against raw disk JSON");
  assert.equal(teamProfile().notes, "Plans work.");
  const openEditor = structuredClone(store.get().agentProfiles);
  await setAbout("Plans more.");
  assert.equal((await checkNotes()).outcome, "unchanged", "later about changes are not managed drift");
  await store.patch({ agentProfiles: openEditor.map((entry) => entry.id === team.id ? { ...entry, name: "Edited name" } : entry) });
  await store.reload();
  assert.equal(teamProfile().notes, "Plans work.", "a name-only native snapshot keeps the one-time seed");
  await editNotes("Use for planning.");
  await store.reload();
  assert.equal(teamProfile().notes, "Use for planning.");
  await editNotes(undefined);
  await store.reload();
  assert.equal(teamProfile().notes, undefined, "intentional clear survives reconciliation");
  const notesRestart = storeForHome();
  await notesRestart.reload();
  assert.equal(notesRestart.get().agentProfiles.find((entry) => entry.id === team.id).notes, undefined,
    "intentional clear survives restart with a nonempty cached about");
  await writeFile(aboutsPath, "{bad cache");
  await store.reload();
  assert.equal(teamProfile().notes, undefined);
  await rm(aboutsPath);

  // Two native saves without a reload must persist the intentional clear.
  const eligible = loadPersistedConfig(home);
  delete eligible.daemon.buzzManagedAgentProfiles.profiles[0].notesSeeded;
  await savePersistedConfigAsync(home, eligible);
  await store.reload();
  await editNotes("Written before relay lookup");
  assert.equal(loadPersistedConfig(home).daemon.buzzManagedAgentProfiles.profiles[0].notesSeeded, true);
  await editNotes(undefined);
  await setAbout("Later relay description");
  await storeForHome().reload();
  assert.equal(loadPersistedConfig(home).daemon.agentProfiles.find((entry) => entry.id === team.id).notes, undefined,
    "consecutive native saves preserve explicit clear without intervening reload");
  // Remove/re-enroll entirely between watcher ticks, retaining old cache.
  const oldToken = loadPersistedConfig(home).daemon.buzzManagedAgentProfiles.profiles[0].enrollment;
  let completeLookup, startedLookup;
  const lookupStarted = new Promise((resolve) => { startedLookup = resolve; });
  const refresher = createAboutRefresher({
    readCache: () => readAbouts(process.env),
    readEnrollments: async () => ({ [roster[0].agent]: loadPersistedConfig(home).daemon.buzzManagedAgentProfiles.profiles[0].enrollment }),
    writeCache: (cache) => writeFile(aboutsPath, JSON.stringify(cache)), log: () => {},
    fetch: async () => { startedLookup(); return new Promise((resolve) => { completeLookup = resolve; }); },
  });
  const oldLookup = refresher.tick([roster[0].agent]);
  await lookupStarted;
  await writeFile(process.env.BUZZ_PASEO_AGENTS_FILE, "[]");
  await store.reload();
  await writeFile(process.env.BUZZ_PASEO_AGENTS_FILE, JSON.stringify(roster));
  await store.reload();
  assert.notEqual(loadPersistedConfig(home).daemon.buzzManagedAgentProfiles.profiles[0].enrollment, oldToken);
  assert.equal(teamProfile().notes, undefined, "retained cache cannot seed a new enrollment");
  completeLookup(new Map([[roster[0].agent, "Late old-enrollment lookup"]]));
  await oldLookup;
  await storeForHome().reload();
  assert.equal(loadPersistedConfig(home).daemon.agentProfiles.find((entry) => entry.id === team.id).notes, undefined, "old in-flight lookup remains bound to its prior enrollment");
  await setAbout("Fresh enrollment lookup");
  await store.reload();
  assert.equal(teamProfile().notes, "Fresh enrollment lookup");
  await rm(aboutsPath);

  // Invalid roster must neither persist partial output nor poison the queue.
  const before = await readFile(path.join(home, "config.json"), "utf8");
  const beforeMemory = structuredClone(store.get());
  await writeFile(process.env.BUZZ_PASEO_AGENTS_FILE, "{invalid");
  await assert.rejects(store.reload());
  assert.equal(await readFile(path.join(home, "config.json"), "utf8"), before);
  assert.deepEqual(store.get(), beforeMemory);
  await writeFile(process.env.BUZZ_PASEO_AGENTS_FILE, JSON.stringify(roster));
  await store.reload();
  await store.reload();
  assert.equal(store.get().agentProfiles.length, 2);
  const restarted = storeForHome();
  await restarted.reload();
  assert.deepEqual(JSON.parse(JSON.stringify(restarted.get().agentProfiles)), JSON.parse(JSON.stringify(store.get().agentProfiles)));

  const staleUiList = structuredClone(restarted.get().agentProfiles);
  await restarted.patch({ appendSystemPrompt: "Static assistant prompt" });
  await writeFile(process.env.BUZZ_PASEO_AGENTS_FILE, "[]");
  await restarted.reload();
  assert.equal(restarted.get().appendSystemPrompt, "Static assistant prompt");
  assert.equal(restarted.get().agentProfiles.length, 1);
  assert.equal(restarted.get().agentProfiles[0].id, user.id);
  assert.equal(restarted.get().providers.frigg, undefined);
  persisted = loadPersistedConfig(home);
  assert.deepEqual(persisted.daemon.buzzManagedAgentProfiles.profiles, []);
  assert.equal(persisted.daemon.buzzManagedAgentProfiles.retired[0].id, team.id);
  // A native editor may save a whole list captured before the roster removal.
  await restarted.patch({ agentProfiles: staleUiList.map((entry) => entry.id === user.id ? { ...entry, notes: "Late personal edit" } : entry) });
  await restarted.reload();
  assert.equal(restarted.get().agentProfiles.length, 1);
  assert.equal(restarted.get().agentProfiles[0].notes, "Late personal edit");
  assert.equal(loadSupervisorConfig(home).daemon.buzzManagedAgentProfiles.retired[0].id, team.id);
  // Historical tombstones must not cap future unenrollment or user profiles.
  await writeFile(process.env.BUZZ_PASEO_AGENTS_FILE, JSON.stringify(roster));
  await restarted.reload();
  const many = loadPersistedConfig(home);
  const oldRetired = Array.from({ length: 1100 }, (_, index) => ({
    id: `retired-${index}`, owner, agent: (index + 1).toString(16).padStart(64, "0"),
  }));
  many.daemon.buzzManagedAgentProfiles.retired = oldRetired;
  await savePersistedConfigAsync(home, many);
  assert.equal(loadSupervisorConfig(home).daemon.buzzManagedAgentProfiles.retired.length, 1100);
  const largeHistoryStore = storeForHome();
  await writeFile(process.env.BUZZ_PASEO_AGENTS_FILE, "[]");
  await largeHistoryStore.reload();
  const afterLargeRemoval = loadPersistedConfig(home);
  assert.equal(afterLargeRemoval.daemon.buzzManagedAgentProfiles.retired.length, 1101);
  assert.deepEqual(afterLargeRemoval.daemon.buzzManagedAgentProfiles.profiles, []);
  assert.equal(largeHistoryStore.get().agentProfiles.length, 1);
  assert.equal(largeHistoryStore.get().agentProfiles[0].id, user.id);
  assert.equal(largeHistoryStore.get().providers.frigg, undefined);
  assert.equal(loadSupervisorConfig(home).daemon.buzzManagedAgentProfiles.retired.length, 1101);
  // Compare actual stock-persisted JSON, not a helper-generated approximation.
  let idleCalls = 0, idleState = { applied: "[]" };
  const watch = async (watchOwner) => checkOnce({ state: idleState, owner: watchOwner, log: () => {},
    readAgents: async () => readFile(process.env.BUZZ_PASEO_AGENTS_FILE, "utf8"),
    readConfig: async () => JSON.parse(await readFile(path.join(home, "config.json"), "utf8")),
    reload: async () => { idleCalls++; await largeHistoryStore.reload(); return true; } });
  for (let i = 0; i < 3; i++) {
    const idle = await watch(owner);
    assert.equal(idle.outcome, "unchanged");
    idleState = idle.state;
  }
  assert.equal(idleCalls, 0);
  process.env.BUZZ_PASEO_OWNER = "";
  assert.equal((await watch("")).outcome, "unchanged");
  assert.equal(idleCalls, 0);
  console.log("PASS: stock store discovery, ledger schema, concurrent UI writes/reload, failed reload retry, restart and removal with 1100 retired profiles");

  // Simulate a registry rejection after persisting a replacement with the same ID.
  process.env.BUZZ_PASEO_OWNER = owner;
  await savePersistedConfigAsync(home, { daemon: { agentProfiles: [user] } });
  await writeFile(process.env.BUZZ_PASEO_AGENTS_FILE, JSON.stringify(roster));
  const registry = storeForHome();
  await registry.reload();
  const members = JSON.stringify({ directory: "sales", channel: "11111111-2222-4333-8444-555555555555",
    agents: [{ pubkey: roster[0].agent, name: "Before" }, { pubkey: "d".repeat(64), name: "After" }] });
  const lookup = async () => JSON.parse(await workspaceWorkers(members, ["sales"], owner)).workers;
  assert.equal((await lookup())[0].name, "Before");
  const unregister = registry.onApply(() => { throw new Error("registry refused replacement"); });
  await writeFile(process.env.BUZZ_PASEO_AGENTS_FILE, JSON.stringify([{ ...roster[0], agent: "d".repeat(64) }]));
  await assert.rejects(registry.reload());
  assert.equal(loadPersistedConfig(home).agents.providers.frigg.command[3], "d".repeat(64));
  assert.equal(registry.get().providers.frigg.command[3], roster[0].agent);
  await assert.rejects(lookup, /Could not verify/);
  unregister();
  await registry.reload();
  assert.equal((await lookup())[0].name, "After");
  await writeFile(process.env.BUZZ_PASEO_AGENTS_FILE, JSON.stringify(roster));
  await registry.reload();
  assert.equal((await lookup())[0].name, "Before");
  console.log("PASS: failed registry apply leaves workspace worker bindings unverified until retry");

  const base = loadPersistedConfig(home);
  base.agents.providers.claude = { enabled: true };
  await savePersistedConfigAsync(home, base);
  const withAssistant = storeForHome();
  await withAssistant.reload();
  const personal = toWireDaemonConfig(withAssistant.get()).agentProfiles.find((entry) => entry.name === "Personal Assistant");
  assert.equal(personal.provider, "buzz-assistant");
  assert.deepEqual(loadSupervisorConfig(home).daemon.buzzManagedAgentProfiles.assistants, [{ owner, id: personal.id }]);
  await withAssistant.patch({ agentProfiles: withAssistant.get().agentProfiles.map((entry) => entry.id === personal.id
    ? { ...entry, provider: "frigg", model: "buzz", name: "Overridden" } : entry) });
  const afterRestart = storeForHome();
  assert.deepEqual(toWireDaemonConfig(afterRestart.get()).agentProfiles.find((entry) => entry.id === personal.id), personal);
  console.log("PASS: personal assistant survives editor override and restart in the stock store");
} finally {
  for (const key of envKeys) {
    if (savedEnv[key] === undefined) delete process.env[key];
    else process.env[key] = savedEnv[key];
  }
  await rm(home, { recursive: true, force: true });
}

// test-image.sh runs this file with the image CLI on PATH and network disabled.
await testProfileLookup();
