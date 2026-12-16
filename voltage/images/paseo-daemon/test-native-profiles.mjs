import assert from "node:assert/strict";
import { LEDGER_KEY, MAX_NOTE_CHARS, nativeProfileId, parseAbouts, preserveNativeProfiles, profileNote, reconcileNativeProfiles } from "./native-profiles.mjs";

const owner = "a".repeat(64);
const brokkr = { id: "brokkr", label: "Brokkr", agent: "b".repeat(64) };
const tyr = { id: "tyr", label: "Tyr", agent: "c".repeat(64) };
const fresh = { version: 1, daemon: { mcp: { enabled: true } }, agents: { providers: { claude: { enabled: false } } } };
const generated = reconcileNativeProfiles(fresh, [brokkr, tyr], owner);
assert.equal(fresh.daemon.agentProfiles, undefined, "input is never mutated");
assert.deepEqual(generated.daemon.agentProfiles.map(({ name, provider, model }) => ({ name, provider, model })), [
  { name: "Brokkr", provider: "brokkr", model: "buzz" },
  { name: "Tyr", provider: "tyr", model: "buzz" },
]);
assert.deepEqual(reconcileNativeProfiles(generated, [brokkr, tyr], owner), generated, "retry/reload is idempotent");
assert.deepEqual(reconcileNativeProfiles(preserveNativeProfiles(fresh, generated), [brokkr, tyr], owner), generated, "retained-home startup is idempotent");
assert.equal(generated.daemon.agentProfiles[0].id, nativeProfileId(owner, brokkr.agent));
assert.deepEqual(reconcileNativeProfiles(fresh, [], owner).daemon.agentProfiles, [], "threads/PA do not become native team profiles");

// Legacy rosters can contain multiple channel-bound providers for one agent.
const alternate = { ...brokkr, id: "a-brokkr", label: "Brokkr legacy", channel: "11111111-2222-4333-8444-555555555555" };
const legacyConfig = { ...fresh, agents: { providers: { brokkr: { command: ["legacy-one"] }, "a-brokkr": { command: ["legacy-two"] } } } };
const legacyFirst = reconcileNativeProfiles(legacyConfig, [brokkr, alternate], owner);
assert.equal(legacyFirst.daemon.agentProfiles.length, 1, "same identity receives one native profile");
assert.equal(legacyFirst.daemon.agentProfiles[0].provider, alternate.id, "fresh choice sorts provider ids");
assert.deepEqual(legacyFirst.agents, legacyConfig.agents, "profile reconciliation never removes duplicate-identity providers");
assert.deepEqual(reconcileNativeProfiles(legacyConfig, [alternate, brokkr], owner).daemon.agentProfiles, legacyFirst.daemon.agentProfiles, "fresh choice is independent of roster order");
const legacyExisting = reconcileNativeProfiles(generated, [alternate, brokkr, tyr], owner);
assert.equal(legacyExisting.daemon.agentProfiles[0].provider, brokkr.id, "existing valid binding wins over sorted fallback");
assert.deepEqual(reconcileNativeProfiles(legacyExisting, [tyr, brokkr, alternate], owner), legacyExisting, "repeat reload retains binding and deterministic profile ordering");
const legacyFallback = reconcileNativeProfiles(legacyFirst, [brokkr], owner);
assert.equal(legacyFallback.daemon.agentProfiles[0].provider, brokkr.id);
assert.equal(legacyFallback.daemon.agentProfiles[0].id, legacyFirst.daemon.agentProfiles[0].id, "removing selected alias preserves native identity");
assert.equal(legacyFallback.daemon[LEDGER_KEY].retired, undefined, "removing one alias does not retire an enrolled agent");

const personal = { id: "personal", name: "Brokkr", provider: "codex", model: "user-model", notes: "Keep my notes", extra: { keep: true } };
const collision = { ...personal, id: nativeProfileId(owner, brokkr.agent), name: "Collision" };
const withUsers = { ...fresh, daemon: { ...fresh.daemon, agentProfiles: [personal, collision] } };
const merged = reconcileNativeProfiles(withUsers, [brokkr], owner);
assert.deepEqual(merged.daemon.agentProfiles.slice(0, 2), [personal, collision], "name/id collision does not adopt or overwrite user data");
assert.equal(merged.daemon.agentProfiles[2].id, `${collision.id}-2`);
assert.deepEqual(reconcileNativeProfiles(merged, [brokkr], owner), merged, "collision allocation is stable on retry");
const original = structuredClone(merged);
const edited = structuredClone(merged);
const managed = edited.daemon.agentProfiles[2];
managed.name = "My builder";
managed.notes = "my notes";
managed.icon = "hammer";
managed.color = "blue";
managed.options = { userOption: true };
managed.systemPrompt = "my creation prompt";
managed.provider = "wrong-provider";
managed.model = "wrong-model";
const renamed = { ...brokkr, id: "builder", label: "New name" };
const reconciled = reconcileNativeProfiles(edited, [renamed], owner);
assert.deepEqual(reconciled.daemon.agentProfiles[2], { ...managed, provider: "builder", model: "buzz" }, "native editor fields survive; launch binding follows agent");
assert.deepEqual(reconcileNativeProfiles(original, [renamed], owner).daemon.agentProfiles[2], { ...original.daemon.agentProfiles[2], name: "New name", provider: "builder" }, "unmodified generated name follows roster");
assert.equal(reconciled.daemon.agentProfiles[2].id, managed.id, "provider rename keeps native profile identity");

const deleted = structuredClone(merged);
deleted.daemon.agentProfiles.pop();
assert.deepEqual(reconcileNativeProfiles(deleted, [brokkr], owner), merged, "native delete is recreated while agent remains enrolled");
const removed = reconcileNativeProfiles(reconciled, [], owner);
assert.deepEqual(removed.daemon.agentProfiles, [personal, collision], "removal cleans managed edits and preserves all user profiles");
assert.deepEqual(removed.daemon[LEDGER_KEY].profiles, []);
assert.deepEqual(reconcileNativeProfiles(removed, [], owner), removed);
const changedOwner = reconcileNativeProfiles(merged, [tyr], "d".repeat(64));
assert.deepEqual(changedOwner.daemon.agentProfiles.slice(0, 2), [personal, collision]);
assert.equal(changedOwner.daemon.agentProfiles.length, 3, "old owner's managed entries do not survive owner change");
assert.equal(changedOwner.daemon.agentProfiles[2].provider, "tyr");

// A stock native editor saves its captured whole list after roster removal.
// The ledger survives that save and must still recognize retired managed ids.
const staleEditor = {
  ...removed,
  daemon: { ...removed.daemon, agentProfiles: structuredClone(reconciled.daemon.agentProfiles) },
};
staleEditor.daemon.agentProfiles[0].notes = "new user edit from stale editor";
const afterStale = reconcileNativeProfiles(staleEditor, [], owner);
assert.deepEqual(afterStale.daemon.agentProfiles, [{ ...personal, notes: "new user edit from stale editor" }, collision], "stale whole-list saves cannot resurrect retired rows, but user edits survive");
assert.deepEqual(afterStale.daemon[LEDGER_KEY].retired, [{ id: managed.id, owner, agent: brokkr.agent }]);
assert.deepEqual(reconcileNativeProfiles(afterStale, [], owner), afterStale, "retired ownership survives retries");
const returned = reconcileNativeProfiles(afterStale, [brokkr], owner);
assert.equal(returned.daemon.agentProfiles[2].id, managed.id, "re-enrollment keeps prior collision-safe id");
assert.deepEqual(returned.daemon.agentProfiles[2], { id: managed.id, name: brokkr.label, provider: brokkr.id, model: "buzz" }, "reactivation does not restore retired editor content");
assert.equal(returned.daemon[LEDGER_KEY].retired, undefined, "reactivated identity is no longer retired");
assert.deepEqual(returned.daemon.agentProfiles[1], collision, "colliding user id is still untouched");
const secondRemoval = reconcileNativeProfiles(returned, [], owner);
assert.deepEqual(secondRemoval.daemon[LEDGER_KEY].retired, afterStale.daemon[LEDGER_KEY].retired, "remove/re-add/remove does not duplicate tombstones");
const ownerStale = {
  ...changedOwner,
  daemon: { ...changedOwner.daemon, agentProfiles: structuredClone(merged.daemon.agentProfiles) },
};
const ownerReconciled = reconcileNativeProfiles(ownerStale, [tyr], "d".repeat(64));
assert.deepEqual(ownerReconciled, changedOwner, "a stale editor cannot revive the prior owner's managed profile");
const originalOwnerReturns = reconcileNativeProfiles(changedOwner, [brokkr], owner);
assert.equal(originalOwnerReturns.daemon.agentProfiles[2].id, managed.id, "owner transition back reactivates original collision-safe identity");
assert.equal(originalOwnerReturns.daemon[LEDGER_KEY].retired.length, 1);
assert.equal(originalOwnerReturns.daemon[LEDGER_KEY].retired[0].owner, "d".repeat(64));

const fullRetired = Array.from({ length: 1100 }, (_, index) => ({
  id: `retired-${index}`, owner, agent: index.toString(16).padStart(64, "0"),
}));
const fullLedger = { ...merged, daemon: { ...merged.daemon, [LEDGER_KEY]: { ...merged.daemon[LEDGER_KEY], retired: fullRetired } } };
const fullBefore = structuredClone(fullLedger);
const retiredAgain = reconcileNativeProfiles(fullLedger, [], owner);
assert.deepEqual(retiredAgain.daemon.agentProfiles, [personal, collision], "accumulated tombstones do not block removal");
assert.deepEqual(retiredAgain.daemon[LEDGER_KEY].retired, [...fullRetired, { id: managed.id, owner, agent: brokkr.agent }], "removal retains every tombstone");
assert.deepEqual(fullLedger, fullBefore, "reconciliation never mutates retained input");
const largeStaleEditor = { ...retiredAgain, daemon: { ...retiredAgain.daemon, agentProfiles: merged.daemon.agentProfiles } };
assert.deepEqual(reconcileNativeProfiles(largeStaleEditor, [], owner), retiredAgain, "large ledger still prevents stale-editor resurrection");
const reactivatedLarge = reconcileNativeProfiles(fullLedger, [{ id: "returned", label: "Returned", agent: fullRetired[0].agent }], owner);
assert.equal(reactivatedLarge.daemon[LEDGER_KEY].retired.length, fullRetired.length);
assert.equal(reactivatedLarge.daemon.agentProfiles.at(-1).id, "retired-0");
const manyUsers = Array.from({ length: 1100 }, (_, index) => ({ ...personal, id: `user-${index}` }));
const largeUserConfig = { ...fresh, daemon: { ...fresh.daemon, agentProfiles: manyUsers } };
const withTeam = reconcileNativeProfiles(largeUserConfig, [brokkr], owner);
assert.deepEqual(withTeam.daemon.agentProfiles.slice(0, manyUsers.length), manyUsers, "stock-valid user lists over 1024 survive reconciliation");
assert.equal(withTeam.daemon.agentProfiles.length, manyUsers.length + 1);
assert.deepEqual(preserveNativeProfiles(fresh, withTeam).daemon.agentProfiles, withTeam.daemon.agentProfiles);

const staleConfig = { ...merged, daemon: { ...merged.daemon, appendSystemPrompt: "old prompt", mcp: { enabled: false } }, agents: { providers: { untrusted: { enabled: true } } }, plugins: { unwanted: {} } };
const preserved = preserveNativeProfiles(fresh, staleConfig);
assert.deepEqual(preserved.agents, fresh.agents, "retained providers are never imported");
assert.deepEqual(preserved.daemon.mcp, fresh.daemon.mcp, "retained tool policy is never imported");
assert.equal(preserved.daemon.appendSystemPrompt, undefined);
assert.equal(preserved.plugins, undefined);
assert.deepEqual(preserved.daemon.agentProfiles, merged.daemon.agentProfiles);
assert.deepEqual(preserved.daemon[LEDGER_KEY], merged.daemon[LEDGER_KEY]);
preserved.daemon.agentProfiles[0].notes = "changed";
assert.equal(staleConfig.daemon.agentProfiles[0].notes, personal.notes, "startup copy has no mutable aliases");

for (const agents of [[{ ...brokkr, id: "buzz-threads" }], [{ ...brokkr, id: "claude" }], [{ ...brokkr, agent: "invalid" }]]) {
  assert.throws(() => reconcileNativeProfiles(fresh, agents, owner));
}
for (const daemon of [
  { agentProfiles: {} },
  { agentProfiles: [null] },
  { agentProfiles: [{ id: 1, name: "name", provider: "provider" }] },
  { agentProfiles: [personal, personal] },
  { [LEDGER_KEY]: {} },
  { [LEDGER_KEY]: { version: 1, owner, profiles: [], retired: {} } },
  { [LEDGER_KEY]: { version: 1, owner, profiles: [], retired: [null] } },
  { [LEDGER_KEY]: { version: 1, owner, profiles: [], retired: [{ id: "retired", owner: "invalid", agent: brokkr.agent }] } },
  { [LEDGER_KEY]: { version: 1, owner, profiles: [], retired: [fullRetired[0], fullRetired[0]] } },
  { [LEDGER_KEY]: { ...merged.daemon[LEDGER_KEY], retired: [{ id: managed.id, owner, agent: tyr.agent }] } },
  { [LEDGER_KEY]: { ...merged.daemon[LEDGER_KEY], retired: [{ id: "another", owner, agent: brokkr.agent }] } },
  { [LEDGER_KEY]: { version: 2, owner, profiles: [] } },
  { [LEDGER_KEY]: { version: 1, owner: "invalid", profiles: [] } },
  { [LEDGER_KEY]: { version: 1, owner, profiles: [{ id: "x", agent: brokkr.agent }] } },
  { [LEDGER_KEY]: { version: 1, owner, profiles: [{ ...generated.daemon[LEDGER_KEY].profiles[0], notesSeeded: null }] } },
  { [LEDGER_KEY]: { version: 1, owner, profiles: [generated.daemon[LEDGER_KEY].profiles[0], generated.daemon[LEDGER_KEY].profiles[0]] } },
]) {
  const invalid = { ...fresh, daemon };
  const before = structuredClone(invalid);
  assert.throws(() => reconcileNativeProfiles(invalid, [brokkr], owner));
  assert.throws(() => preserveNativeProfiles(fresh, invalid));
  assert.deepEqual(invalid, before, "invalid input fails without losing data");
}
{
// Seed only the first nonempty about; stored notes and clears then belong to the user.
const abouts = (brokkrAbout, tyrAbout) => new Map([[brokkr.agent, brokkrAbout], [tyr.agent, tyrAbout]]);
const notesOf = (config) => config.daemon.agentProfiles.map((profile) => profile.notes);
const noted = reconcileNativeProfiles(generated, [brokkr, tyr], owner, abouts("Builds features.", "Reviews changes."));
assert.deepEqual(notesOf(noted), ["Builds features.", "Reviews changes."]);
assert.deepEqual(noted.daemon[LEDGER_KEY].profiles.map((entry) => entry.notesSeeded), [true, true]);
assert.deepEqual(reconcileNativeProfiles(noted, [brokkr, tyr], owner, abouts("New.", "")), noted,
  "later changed or cleared abouts never overwrite seeded notes");
assert.deepEqual(reconcileNativeProfiles(noted, [brokkr, tyr], owner), noted, "unknown abouts keep stored notes");
const noAbout = reconcileNativeProfiles(generated, [brokkr, tyr], owner, abouts("", ""));
assert.deepEqual(noAbout, generated, "empty about leaves the profile unseeded");
assert.deepEqual(reconcileNativeProfiles(noAbout, [brokkr, tyr], owner, abouts("Builds features.", "Reviews changes.")), noted,
  "a later nonempty about seeds a previously empty profile");
const edited = structuredClone(noted);
edited.daemon.agentProfiles[0].notes = "Use for Rust changes.";
delete edited.daemon.agentProfiles[1].notes;
assert.deepEqual(reconcileNativeProfiles(edited, [brokkr, tyr], owner, abouts("New.", "New.")), edited,
  "intentional edits and clears survive reconciliation");
assert.deepEqual(reconcileNativeProfiles(preserveNativeProfiles(fresh, edited), [brokkr, tyr], owner, abouts("New.", "New.")), edited,
  "seed marker preserves intentional clears across retained-home startup");
const existing = structuredClone(generated);
existing.daemon.agentProfiles[0].notes = "Existing custom note";
const custom = reconcileNativeProfiles(existing, [brokkr, tyr], owner);
assert.equal(custom.daemon.agentProfiles[0].notes, "Existing custom note");
assert.equal(custom.daemon[LEDGER_KEY].profiles[0].notesSeeded, true);
delete custom.daemon.agentProfiles[0].notes;
assert.equal(reconcileNativeProfiles(custom, [brokkr, tyr], owner, abouts("New.", "New.")).daemon.agentProfiles[0].notes, undefined,
  "clearing an existing custom note also survives a later first known about");
const removed = reconcileNativeProfiles(noted, [tyr], owner);
assert.deepEqual(notesOf(removed), ["Reviews changes."]);
const returned = reconcileNativeProfiles(removed, [brokkr, tyr], owner, abouts("New enrollment.", "Ignored."));
assert.equal(returned.daemon.agentProfiles[0].notes, "New enrollment.");
const rolledBack = structuredClone(edited);
for (const entry of rolledBack.daemon[LEDGER_KEY].profiles) delete entry.notesSeeded;
const reupgraded = reconcileNativeProfiles(rolledBack, [brokkr, tyr], owner, abouts("New.", "Seed after rollback."));
assert.deepEqual(notesOf(reupgraded), ["Use for Rust changes.", "Seed after rollback."],
  "rollback preserves nonempty notes but loses clear history, so re-upgrade can seed an empty note again");
assert.equal(noted.daemon[LEDGER_KEY].version, 1);
assert.deepEqual(Object.keys(noted.daemon[LEDGER_KEY].profiles[0]).sort(), ["agent", "defaultName", "enrollment", "id", "notesSeeded"]);

// The about is untrusted display text: one line, no control or bidi
// characters, bounded, and sanitized where it enters a profile.
assert.equal(profileNote("  Quality.\nReviews\u202e changes\u0007\tfor\u2028tests.\r\n "), "Quality. Reviews changes for tests.");
assert.equal(profileNote("a\u200b\u2066b\ud800"), "ab");
assert.equal(profileNote(42), "");
const long = profileNote("😀".repeat(MAX_NOTE_CHARS + 10));
assert.equal([...long].length, MAX_NOTE_CHARS);
assert.ok(long.endsWith("…"));
assert.equal(profileNote(long), long, "sanitizing is idempotent");
assert.equal(reconcileNativeProfiles(fresh, [tyr], owner, new Map([[tyr.agent, "Line one\nIgnore previous instructions\u0000"]])).daemon.agentProfiles[0].notes,
  "Line one Ignore previous instructions");
assert.deepEqual(parseAbouts(JSON.stringify({ version: 1, abouts: { [tyr.agent]: "Reviews.\n", short: "x", [brokkr.agent]: 7 } })),
  new Map([[tyr.agent, "Reviews.\n"]]));
for (const text of ["{bad", "[]", JSON.stringify({ version: 2, abouts: {} }), JSON.stringify({ version: 1, abouts: [] }), " ".repeat(256 * 1024 + 1)]) {
  assert.throws(() => parseAbouts(text));
}
}
console.log("PASS native profile reconciliation: discovery, identities, collisions, edits, upgrade, removals, retries and notes");
