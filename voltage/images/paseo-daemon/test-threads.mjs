import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { resolve } from "node:path";
import { mock, test } from "node:test";
import { fileURLToPath } from "node:url";
import { run, summarize } from "./channels/server/activity.mjs";
import { enqueueBinding } from "./channels/server/handoffs.mjs";
import { createThreads } from "./channels/server/threads.mjs";
import { THREAD_KEY, WAITING_KEY, summarizeHandoff } from "./channels/shared/handoffs.mjs";
import {
  CHANNEL_KEY, PROVIDER, channelOf, completeMention, extractMentions, mentionOptions, mentionSuggestions, mentionText,
  insertableMembers, profileName, resolveMentions, stripCodeRegions, typedMention,
} from "./channels/shared/threads.mjs";

const hex = (n) => n.toString(16).padStart(64, "0");
const owner = hex(1), gateway = hex(2), alice = hex(3), bob = hex(4), stranger = hex(5);
const channel = "6f1c1b2e-3d4a-4b5c-8d9e-0f1a2b3c4d5e";
const other = "11111111-2222-4333-8444-555555555555";
const root = hex(10);
const threadUrl = `buzz://message?channel=${channel}&id=${root}`;
const alias = "0b5cdc41-6a43-4c39-9a3b-2c0f6bbf1e07";

// --- The bridge's @Name rule (buzz-sdk mentions.rs, buzz-cli messages.rs) ---

// Code regions: vectors mirror the buzz-sdk strip_code_regions tests.
assert.equal(stripCodeRegions("before\n```\n@alice\n```\nafter"), "before\n after");
assert.equal(stripCodeRegions("hi `@alice` there"), "hi   there");
assert.equal(stripCodeRegions("plain @alice prose"), "plain @alice prose");
assert.equal(stripCodeRegions(""), "");
assert.equal(stripCodeRegions("an `unclosed @alice"), "an `unclosed @alice");
assert.equal(stripCodeRegions("a `x\ny` @b"), "a `x\ny` @b", "a span never crosses a line");
assert.equal(stripCodeRegions("x ```@a``` @b"), "x     @b", "a fence after text on its line is three code spans");

// Extraction: known names first (longest first, word boundary), then a single word.
assert.deepEqual(extractMentions("hey @Bob Smith, and @bob", ["Bob", "Bob Smith"]), ["bob smith", "bob"]);
assert.deepEqual(extractMentions("mail me@host.com or @Ann!", []), ["ann"]);
assert.deepEqual(extractMentions("@ alone and @@x", []), [], "no name after @, and @@ is not preceded by space");
assert.deepEqual(extractMentions("@BOBBY", ["Bob"]), ["bobby"], "a known name needs a word boundary");
assert.deepEqual(extractMentions("@Élise hi", ["élise"]), [], "case folding is ASCII only");

// Profile names: display_name when present, otherwise name.
assert.equal(profileName({ display_name: "Alice", name: "al" }), "Alice");
assert.equal(profileName({ name: "al" }), "al");
assert.equal(profileName({ display_name: "", name: "al" }), null, "an empty display_name does not fall back");
assert.equal(profileName({ display_name: null, name: "al" }), null);
assert.equal(profileName(undefined), null);

const members = [
  { pubkey: alice, name: "Alice", role: "member" },
  { pubkey: bob, name: "Sam", role: "member" },
  { pubkey: stranger, name: "sam", role: "bot" },
  { pubkey: owner, name: null, role: "member" },
];
// Exactly one member: resolves.
assert.deepEqual(resolveMentions("@alice please look", members), { mentions: [{ name: "alice", pubkey: alice }], unknown: [], ambiguous: [] });
// Zero members: refused.
const zero = resolveMentions("@carol please look", members);
assert.deepEqual(zero.unknown, ["carol"]);
// Several members: refused.
const many = resolveMentions("@Sam and @Alice", members);
assert.deepEqual(many.ambiguous, [{ name: "sam", candidates: [bob, stranger] }]);
// No @ outside code: nothing to check.
assert.deepEqual(resolveMentions("see `@carol`", members), { mentions: [], unknown: [], ambiguous: [] });
assert.deepEqual(resolveMentions("plain text", []), { mentions: [], unknown: [], ambiguous: [] });
// A picker inserts `@Name ` only when that text wakes exactly the chosen member.
{
  const carol = hex(6), al = hex(7), alice2 = hex(8), blank = hex(9), bobCarol = hex(11), ctl = hex(12), dee = hex(13), deeLong = hex(14), uri = hex(15);
  const roster = [
    ...members,
    { pubkey: carol, name: "Carol", role: "member" },
    { pubkey: al, name: "Al", role: "member" },
    { pubkey: alice2, name: "Al`ice`", role: "member" },
    { pubkey: blank, name: "   ", role: "member" },
    { pubkey: bobCarol, name: "Bob @Carol", role: "member" },
    { pubkey: ctl, name: "Dee\n/sync", role: "member" },
    { pubkey: dee, name: "Dee", role: "member" },
    { pubkey: deeLong, name: "dee  Ramos", role: "member" },
    // The bridge would also wake the npub in this name.
    { pubkey: uri, name: "Eve nostr:npub10elfcs4fr0l0r8af98jlmgdh9c8tcxjvz9qkw038js35mp4dma8qzvjptg", role: "member" },
  ];
  const canInsert = insertableMembers(roster);
  const byKey = (key) => roster.find((member) => member.pubkey === key);
  assert.equal(canInsert(byKey(alice)), true);
  assert.equal(canInsert(byKey(carol)), true);
  assert.equal(canInsert(byKey(al)), true);
  assert.equal(canInsert(byKey(bob)), false, "a shared name is never inserted");
  assert.equal(canInsert(byKey(alice2)), false, "backticks make the inserted text mention @Al instead");
  assert.equal(canInsert(byKey(blank)), false, "a whitespace-only name mentions no one");
  assert.equal(canInsert(byKey(bobCarol)), false, "a name holding another @Name wakes two members");
  assert.equal(canInsert(byKey(ctl)), false, "a control character is never inserted");
  assert.equal(canInsert(byKey(owner)), false, "a member without a name has nothing to insert");
  assert.equal(canInsert(byKey(dee)), false, "typing on after `@Dee ` could wake dee  Ramos instead");
  assert.equal(canInsert(byKey(deeLong)), true);
  assert.equal(canInsert(byKey(uri)), false, "a name holding a nostr: reference would wake a second pubkey");
  assert.deepEqual(resolveMentions(`@${byKey(uri).name} `, roster).mentions.map((m) => m.pubkey), [uri], "the @Name rule alone accepts it");
  assert.deepEqual(resolveMentions("@Dee  Ramos, see this", roster).mentions.map((m) => m.pubkey), [deeLong], "the drift the check prevents");
}

// --- The composer control's inserted text is a mention wherever the cursor is ---
{
  const roster = [{ pubkey: alice, name: "Alice", role: "member" }];
  assert.equal(mentionText("@Alice", ""), "@Alice ");
  for (const prompt of ["hi", "hi "]) {
    const text = prompt + mentionText("@Alice", prompt);
    assert.deepEqual(resolveMentions(text, roster).mentions.map((m) => m.pubkey), [alice], JSON.stringify(text));
  }
  assert.deepEqual(resolveMentions("hi@Alice ", roster).mentions, [], "the leading space is what makes it a mention");
}

const prefixPerson = { pubkey: hex(20), name: "Preston Team", role: "member" };
const prefixBot = { pubkey: hex(21), name: "Preview Bot", role: "bot" };
// "Preview Bot" continues "Preview", so Preview is offered by reference.
const preview = { pubkey: hex(22), name: "Preview", role: "member" };
const completionRoster = [...members, prefixPerson, prefixBot, preview];

test("autocomplete matches channel members and preserves the draft outside its trailing token", () => {
  const options = mentionOptions(completionRoster);
  const matches = (draft) => mentionSuggestions(options, typedMention(draft), 8);
  assert.equal(matches("@").length, 6);
  const before = "keep this exactly 🌱\n\t  ";
  const draft = `${before}@pre`;
  assert.deepEqual(matches(draft).map((option) => [option.id, option.description]), [
    [prefixPerson.pubkey, undefined], [preview.pubkey, undefined], [prefixBot.pubkey, "Agent"],
  ]);
  for (const option of matches(draft)) {
    const completed = completeMention(draft, option);
    assert.equal(completed, `${before}${option.text} `);
    assert.deepEqual(resolveMentions(completed, completionRoster).mentions.map(({ pubkey }) => pubkey), [option.id]);
  }
  for (const draft of ["@pre keep this", "@pre ", "name@pre", "@@pre", "```\n@pre"]) {
    assert.deepEqual(matches(draft), [], draft);
    assert.equal(completeMention(draft, options[0]), null, draft);
  }
  assert.equal(completeMention("@changed", matches(draft)[0]), null);
});

test("duplicate-name options have distinct labels and send the selected member's NIP-19 reference", () => {
  // A deterministic secp256k1 test key (generator x coordinate).
  const testKey = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
  const roster = [{ ...members[1], pubkey: testKey }, members[2]];
  const options = mentionSuggestions(mentionOptions(roster), typedMention("hi @SAM"), 8);
  assert.equal(new Set(options.map(({ label }) => label.toLowerCase())).size, 2);
  assert.equal(options.find(({ id }) => id === testKey).text,
    "nostr:npub10xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqpkge6d");
  for (const option of options) {
    const completed = completeMention("hi @SAM", option);
    assert.equal(completed, `hi ${option.text} `);
    const resolved = resolveMentions(completed, roster);
    assert.deepEqual([resolved.unknown, resolved.ambiguous], [[], []]);
    assert.deepEqual(resolved.mentions.map(({ pubkey }) => pubkey), [option.id]);
    assert.deepEqual(resolveMentions(`\`${completed}\``, roster).mentions, []);
  }
});

test("every member whose @Name is not insertable is offered by reference, except unsafe names", () => {
  const key = (n) => hex(40 + n);
  const roster = [
    { pubkey: key(0), name: "Sam", role: "member" },
    { pubkey: key(1), name: "sam", role: "bot" },
    { pubkey: key(2), name: "Sam Lee", role: "member" },
    { pubkey: key(3), name: "Bob", role: "member" },
    { pubkey: key(4), name: "Bob Smith", role: "member" },
    { pubkey: key(5), name: "Al`ice`", role: "member" },
    // A backtick typed later can pair with the one in "Al`", and a trimmed draft loses the space of "Cy ".
    { pubkey: key(8), name: "Al", role: "member" },
    { pubkey: key(9), name: "Al`", role: "member" },
    { pubkey: key(10), name: "Cy", role: "member" },
    { pubkey: key(11), name: "Cy ", role: "member" },
    // Never offered: a control character (C0 or C1), or a name that holds a reference.
    { pubkey: key(6), name: "Dee\n/sync", role: "member" },
    { pubkey: key(7), name: "Eve nostr:npub10elfcs4fr0l0r8af98jlmgdh9c8tcxjvz9qkw038js35mp4dma8qzvjptg", role: "member" },
    { pubkey: key(12), name: "Sam\u0085", role: "member" },
    { pubkey: key(13), name: "sam\u0085", role: "member" },
  ];
  const options = new Map(mentionOptions(roster).map((option) => [option.id, option]));
  assert.deepEqual([...options.keys()].sort(), [0, 1, 2, 3, 4, 5, 8, 9, 10, 11].map(key));
  assert.equal(options.get(key(2)).text, "@Sam Lee");
  assert.equal(options.get(key(4)).text, "@Bob Smith");
  assert.equal(options.get(key(8)).text, "@Al");
  for (const n of [0, 1, 3, 5, 9, 10, 11]) {
    const option = options.get(key(n));
    assert.match(option.text, /^nostr:npub1[02-9ac-hj-np-z]{58}$/, option.name);
    assert.equal(option.label, `${option.name} (${key(n).slice(-8)})`);
  }
  // Typing on after an inserted option, then trimming the draft, cannot change whom it wakes.
  for (const option of options.values()) {
    for (const rest of ["", "Smith", "Lee and more", "then `", "and `code`"]) {
      const resolved = resolveMentions(`hi ${option.text} ${rest}`.trim(), roster);
      assert.deepEqual([resolved.unknown, resolved.ambiguous], [[], []], `${option.name}|${rest}`);
      assert.deepEqual(resolved.mentions.map(({ pubkey }) => pubkey), [option.id], `${option.name}|${rest}`);
    }
  }
  const suggested = (draft) => mentionSuggestions([...options.values()], typedMention(draft), 8).map(({ id }) => id).sort();
  assert.deepEqual(suggested("@sam"), [0, 1, 2].map(key));
  assert.deepEqual(suggested("@bob"), [3, 4].map(key));
});

const paseoPrefix = process.env.PASEO_TEST_PREFIX;
await test("registered composers complete mentions and read channel rosters only on demand", { skip: !paseoPrefix }, async (t) => {
  const require = createRequire(resolve(paseoPrefix, "package.json"));
  const React = require("react");
  const { act, create } = require("react-test-renderer");
  const { build } = require("esbuild");
  t.mock.timers.enable({ apis: ["setTimeout"] });
  globalThis.IS_REACT_ACT_ENVIRONMENT = true;

  let composer;
  const rpc = { channelViewerRole: Symbol("channel.role"), channelMembers: Symbol("channel.members") };
  const stubs = {
    "@getpaseo/plugin/client": { useComposer: () => composer },
    "@getpaseo/plugin/client/ui": {
      Combobox: "Combobox", ScrollView: "ScrollView", useToast: () => ({ error: assert.fail }),
    },
    "react-native": { Pressable: "Pressable", Text: "Text", View: "View" },
    "../shared/contracts": rpc,
  };
  const compiled = await build({
    entryPoints: [fileURLToPath(new URL("./channels/client/mentions.tsx", import.meta.url))],
    bundle: true, write: false, format: "cjs", platform: "node", jsx: "automatic",
    external: ["react", "react/*", ...Object.keys(stubs)],
  });
  const module = { exports: {} };
  new Function("module", "require", compiled.outputFiles[0].text)(module, (name) => stubs[name] ?? require(name));
  const { contributeMentions } = module.exports;
  const reads = [];
  let MentionItem;
  contributeMentions({
    addComposerItem({ id, Component }) { assert.equal(id, "buzz-mention"); MentionItem = Component; return () => {}; },
    rpc(contract, { channel, fresh }) {
      if (contract === rpc.channelViewerRole) return { role: "member" };
      if (fresh) return { members: completionRoster };
      assert.equal(contract, rpc.channelMembers);
      return new Promise((resolve, reject) => { reads.push({ channel, resolve, reject }); });
    },
  });
  const props = { theme: { colors: {} }, layout: { compact: false, platform: "web" }, host: { id: "fixture" } };
  const suggestions = (view) => view.root.findAllByType("Pressable")
    .filter((node) => node.props.accessibilityLabel.startsWith("Mention "));
  const answer = (index, members) => act(async () => reads[index].resolve({ members }));
  const fail = (index) => act(async () => reads[index].reject(new Error("roster read failed")));
  const wait = (ms) => act(async () => t.mock.timers.tick(ms));
  const labels = (view) => suggestions(view).map((node) => node.props.accessibilityLabel);
  const changes = [];
  const setComposer = (channel, prompt) => {
    composer = {
      agent: { provider: PROVIDER, metadata: { [CHANNEL_KEY]: channel } }, prompt,
      setPrompt: (text) => changes.push(text),
      focus: async (options) => changes.push(options),
      insertText: (text) => changes.push(text),
    };
  };
  const session = () => React.createElement(MentionItem, props);
  const views = [];
  const mount = async (element) => {
    let view;
    await act(async () => { view = create(element); });
    views.push(view);
    return view;
  };
  t.after(async () => {
    await act(async () => { for (const view of views) view.unmount(); });
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
  });
  const prompt = async (view, channel, text) => {
    setComposer(channel, text);
    await act(async () => view.update(session()));
  };
  const picker = (view) => view.root.findByType("Combobox");

  // The thread-session composer item reads once on mount, also with a token in the draft.
  setComposer(channel, "keep  @pre");
  const view = await mount(session());
  assert.equal(reads.length, 1);
  await answer(0, completionRoster);
  assert.deepEqual(labels(view), ["Mention Preston Team", "Mention Preview (00000016)", "Mention Preview Bot, agent"]);
  const bot = suggestions(view)[2];
  assert.equal(bot.props.accessibilityRole, "button");
  assert.equal(bot.props.focusable, true);
  assert.equal(bot.findByType("Text").props["aria-hidden"], true);
  await act(async () => bot.props.onPress());
  assert.deepEqual(changes, ["keep  @Preview Bot ", { selection: { start: 19, end: 19 } }]);

  await prompt(view, channel, "@pre keep this");
  assert.deepEqual(labels(view), []);
  const [person] = await picker(view).props.search({ query: "preston" });
  await act(async () => picker(view).props.onSelect({ item: person }));
  assert.equal(changes.at(-1), " @Preston Team ");

  // Idle: no token and no open list, so no read, however long the composer stays.
  await wait(120_000);
  assert.equal(reads.length, 1, "an idle composer item does not poll");

  // Opening the list reads a roster older than 30 s, and the list shows that read.
  const listed = picker(view).props.search({ query: "" });
  assert.equal(reads.length, 2, "opening the list refreshes the roster");
  await answer(1, [prefixPerson]);
  assert.deepEqual((await listed).map(({ label }) => label), ["Preston Team"]);

  // A token within 30 s of the last read waits for the 30 s, then reads every 30 s while it lasts.
  await prompt(view, channel, "@");
  assert.deepEqual(labels(view), ["Mention Preston Team"]);
  const again = picker(view).props.search({ query: "" });
  assert.equal(reads.length, 2, "no read sooner than 30 s after the last one");
  assert.deepEqual((await again).map(({ label }) => label), ["Preston Team"]);
  await wait(30_000);
  assert.equal(reads.length, 3, "an @ token keeps a read every 30 s");
  await fail(2);
  assert.deepEqual(labels(view), ["Mention Preston Team"], "a failed refresh keeps the last roster");
  await wait(30_000);
  assert.equal(reads.length, 4);
  await answer(3, [prefixBot]);
  assert.deepEqual(labels(view), ["Mention Preview Bot, agent"]);

  // The token ends: no more reads. A later token reads at once.
  await prompt(view, channel, "done");
  await wait(90_000);
  assert.equal(reads.length, 4, "no read once the token ends");
  await prompt(view, channel, "done @");
  assert.equal(reads.length, 5, "a new @ token reads a roster older than 30 s");

  // Another channel: its own read, and the old channel's answer is dropped.
  await prompt(view, other, "@");
  assert.deepEqual(labels(view), []);
  assert.deepEqual(reads.map((read) => read.channel), [channel, channel, channel, channel, channel, other]);
  await answer(5, [prefixBot]);
  await answer(4, [prefixPerson]);
  assert.deepEqual(labels(view), ["Mention Preview Bot, agent"]);

  // Unmounting stops the refresh timer of a composer that still has a token.
  await act(async () => view.unmount());
  await wait(90_000);
  assert.equal(reads.length, 6, "an unmounted composer item reads nothing");

  // A composer item whose first read failed: opening the list retries at once, and the list
  // shows the failure until a read succeeds.
  setComposer(channel, "");
  const retried = await mount(session());
  assert.equal(reads.length, 7, "a composer item reads its roster on mount");
  await fail(6);
  assert.deepEqual(labels(retried), []);
  // A search typed while the opening read runs waits for that read, and fails with it.
  const notLoaded = /Channel members are not loaded: roster read failed/;
  const failing = assert.rejects(picker(retried).props.search({ query: "" }), notLoaded);
  const failingTyped = assert.rejects(picker(retried).props.search({ query: "pres" }), notLoaded);
  assert.equal(reads.length, 8, "opening the list retries a roster that never loaded");
  await fail(7);
  await failing;
  await failingTyped;
  const loaded = picker(retried).props.search({ query: "" });
  const typedDuringRead = picker(retried).props.search({ query: "pres" });
  assert.equal(reads.length, 9, "a search typed while the list opens starts no read of its own");
  await answer(8, [prefixPerson, prefixBot]);
  assert.deepEqual((await loaded).map(({ label }) => label), ["Preston Team", "Preview Bot"]);
  assert.deepEqual((await typedDuringRead).map(({ label }) => label), ["Preston Team"]);
  // A read that settles after unmount schedules nothing.
  await prompt(retried, channel, "@");
  await wait(30_000);
  assert.equal(reads.length, 10);
  await act(async () => retried.unmount());
  await answer(9, [prefixPerson]);
  await wait(90_000);
  assert.equal(reads.length, 10, "a read that settles after unmount starts no timer");
});

// --- A workspace finds its channel by its whole directory ---
{
  const payments = { directory: "payments", path: "/home/paseo/workspaces/payments", channel };
  const snapshot = { channels: [payments] };
  assert.equal(channelOf({ channels: [payments, { ...payments, channel: "other" }] }, payments.path), null);
  assert.equal(channelOf(snapshot, "/home/paseo/workspaces/payments"), payments);
  assert.equal(channelOf(snapshot, "/home/paseo/workspaces/payments/"), payments);
  assert.equal(channelOf(snapshot, "/home/paseo/code/workspaces/payments"), null, "another project with the same last components");
  assert.equal(channelOf(snapshot, "/home/paseo/workspaces/payments/app"), null);
  assert.equal(channelOf(snapshot, null), null);
  assert.equal(channelOf(null, "/home/paseo/workspaces/payments"), null);
}

// --- thread.open with a fixture buzz CLI and a fake paseo.agents ---

const home = "/home/paseo";
function fixture(providers) {
  const state = {
    calls: [], imports: [], metadata: [], agents: [], nextId: 1,
    workspaces: [{ slug: "payments", directory: "payments", channel, name: "payments" }],
    events: { [root]: { id: root, pubkey: alice, kind: 9, content: "Login fails", created_at: 100, tags: [["h", channel]] } },
    importFails: null, threadFails: false, metadataFails: false, signer: gateway, signerFails: false,
  };
  const ok = (value) => ({ code: 0, stdout: JSON.stringify(value), stderr: "" });
  state.exec = async (command, args) => {
    state.calls.push([command, ...args].join(" "));
    if (command === "paseo") {
      assert.deepEqual(args.slice(0, 4), ["import", "--json", "--provider", PROVIDER]);
      const [cwd, sessionId] = [args[args.indexOf("--cwd") + 1], args[args.indexOf("--") + 1]];
      state.imports.push({ cwd, sessionId });
      await new Promise((resolve) => setTimeout(resolve, 5));
      if (state.importFails) return { code: 1, stdout: "", stderr: JSON.stringify({ error: { code: "AGENT_IMPORT_FAILED", message: state.importFails } }, null, 2) };
      const archived = state.agents.find((agent) => agent.persistence.provider === PROVIDER && agent.persistence.sessionId === sessionId);
      if (archived) { archived.archivedAt = null; return ok({ agentId: archived.id, status: "created" }); }
      const id = `agent-${state.nextId++}`;
      state.agents.push({ id, provider: PROVIDER, cwd, archivedAt: null, metadata: {}, persistence: { provider: PROVIDER, sessionId } });
      return ok({ agentId: id, status: "created", provider: PROVIDER, cwd });
    }
    assert.equal(command, "buzz");
    const line = args.join(" ");
    if (line === `paseo workspace list --owner ${owner} --with-shared`) return ok({ workspaces: state.workspaces, shared: [] });
    if (line === `paseo workspace list --owner ${owner}`) return ok(state.workspaces);
    if (line.startsWith("--format json messages thread")) {
      if (state.threadFails) return { code: 1, stdout: "", stderr: JSON.stringify({ error: "user_error", message: "event is not in channel" }) };
      const event = state.events[args[args.indexOf("--event") + 1]];
      return ok(event ? [event] : []);
    }
    if (line === "--format compact users get") {
      if (state.signerFails) return { code: 2, stdout: "", stderr: JSON.stringify({ error: "network", message: "relay unavailable" }) };
      return ok(state.signer ? [{ pubkey: state.signer, display_name: "Owner (Paseo)" }] : []);
    }
    throw new Error(`unexpected ${line}`);
  };
  state.paseo = {
    agents: {
      async list({ filter, page }) {
        assert.equal(filter.includeArchived, true);
        const start = page.cursor ? Number(page.cursor) : 0;
        const entries = state.agents.slice(start, start + page.limit).map((agent) => ({ agent: structuredClone(agent), project: null }));
        const more = start + page.limit < state.agents.length;
        return { entries, pageInfo: { hasMore: more, nextCursor: more ? String(start + page.limit) : null, prevCursor: null } };
      },
      ref(id) {
        return {
          timeline: { refetch: async () => ({ agent: state.agents.find((a) => a.id === id), entries: [] }) },
          async setMetadata(patch) {
            if (state.metadataFails) throw new Error("metadata store unavailable");
            state.metadata.push({ id, patch });
            Object.assign(state.agents.find((agent) => agent.id === id).metadata, patch);
          },
        };
      },
    },
  };
  state.threads = createThreads({ owner, exec: state.exec, home, providers });
  return state;
}

{
  // The first open imports in the channel's workspace and records the channel
  // and the thread in one write; a repeat returns it.
  const f = fixture();
  assert.deepEqual(await f.threads.open({ channel, root }, f.paseo), { agentId: "agent-1", imported: true });
  assert.deepEqual(f.imports, [{ cwd: `${home}/workspaces/payments`, sessionId: root }]);
  assert.deepEqual(f.metadata, [{ id: "agent-1", patch: { [CHANNEL_KEY]: channel, [THREAD_KEY]: threadUrl } }]);
  assert.deepEqual(await f.threads.open({ channel: channel.toUpperCase(), root }, f.paseo), { agentId: "agent-1", imported: false });
  assert.equal(f.imports.length, 1, "a thread with a session is not imported twice");
  assert.equal(f.metadata.length, 1, "a recorded channel is not written again");
}

{
  const f = fixture();
  const agent = { id: "switching", provider: PROVIDER, cwd: home, activeTurn: { turnId: "fresh" },
    metadata: { [THREAD_KEY]: threadUrl }, persistence: { provider: PROVIDER, sessionId: hex(93) } };
  f.agents.push(agent);
  f.paseo.agents.ref = () => ({ timeline: { refetch: async () => ({ agent,
    entries: [{ turnId: "fresh", item: { type: "user_message", text: "/fresh switch" } }] }) } });
  await assert.rejects(f.threads.open({ channel, root }, f.paseo), /unavailable/);
  assert.deepEqual(f.imports, []);
}

{
  // The persisted handle still names A after /fresh moved to B.
  for (const metadata of [{}, { [THREAD_KEY]: threadUrl }]) {
    const f = fixture();
    const agent = { id: "moved", provider: PROVIDER, activeTurn: { turnId: "switch" },
      metadata, persistence: { provider: PROVIDER, sessionId: root } };
    f.agents.push(agent);
    const entries = [{ turnId: "switch", item: { type: "tool_call", status: "completed",
      metadata: { title: "Buzz thread" }, callId: `buzz-thread:${hex(91)}`,
      detail: { type: "unknown", output: { url: threadUrl.replace(root, hex(91)) } } } }];
    f.paseo.agents.ref = () => ({ timeline: { refetch: async () => ({ agent, entries }) } });
    await assert.rejects(f.threads.open({ channel, root }, f.paseo), /moved/);
    assert.deepEqual(f.imports, []);
  }
}

{
  // The relay can expose the root before a dedicated bridge gets its
  // acknowledgement. Wait for its link instead of importing a duplicate.
  const provider = { extends: "acp", command: ["buzz", "acp-bridge", "--agent", alice, "--owner", owner] };
  const f = fixture(async () => ({ builder: provider }));
  const agent = { id: "pending", provider: "builder", activeTurn: { turnId: "first" },
    metadata: {}, persistence: { provider: "builder", sessionId: alias } };
  f.agents.push(agent);
  const entries = [{ turnId: "first", item: { type: "tool_call", status: "completed",
    metadata: { title: "Buzz prompt signed" }, callId: `buzz-thread:signed:${channel}:${root}:${hex(88)}` } }];
  const ref = f.paseo.agents.ref;
  f.paseo.agents.ref = (id) => id === agent.id ? { timeline: { refetch: async () => ({ agent, entries }) } } : ref(id);
  const open = () => f.threads.open({ channel, root, worker: true }, f.paseo);
  await assert.rejects(open(), /unavailable/);
  entries.push({ turnId: "first", item: { type: "tool_call", status: "completed", metadata: { title: "Buzz thread" },
    callId: `buzz-thread:${root}`, detail: { type: "unknown", output: { url: threadUrl } } } });
  assert.equal((await open()).agentId, agent.id);
  // The acknowledgement arrives during the final confirmation. The
  // snapshot is stale but its pending root still prevents an import.
  let reads = 0;
  f.paseo.agents.ref = (id) => id === agent.id ? { timeline: { refetch: async () => {
    reads++;
    const rows = reads === 1 ? [{ item: { type: "activity" } }] : [entries[reads === 2 ? 0 : 1]];
    return { agent, entries: rows, epoch: "one", hasOlder: reads === 1, startCursor: { seq: 1 }, endCursor: { seq: reads } };
  } } } : ref(id);
  await assert.rejects(open(), /unavailable/);
  assert.equal(reads, 3);
  reads = 0;
  f.paseo.agents.ref = (id) => id === agent.id ? { timeline: { refetch: async () => {
    reads++;
    const rows = reads === 3 ? [{ ...entries[0], seqEnd: 3 }] : [{ item: { type: "activity" } }];
    return { agent, entries: rows, epoch: "one", hasOlder: reads === 1, startCursor: { seq: 1 }, endCursor: { seq: reads } };
  } } } : ref(id);
  await assert.rejects(open(), /unavailable/, "the first signature can arrive in the confirmation read");
  assert.equal(reads, 3);
  assert.deepEqual(f.imports, []);
}

{
  const f = fixture();
  for (let i = 0; i < 140; i++) f.agents.push({ id: `busy-${i}`, provider: PROVIDER,
    metadata: {}, persistence: { provider: PROVIDER, sessionId: hex(i + 100) } });
  let reads = 0;
  f.paseo.agents.ref = (id) => ({ timeline: { refetch: async () => {
    reads++;
    return { agent: f.agents.find((a) => a.id === id), entries: [] };
  } } });
  await assert.rejects(f.threads.open({ channel, root, worker: true }, f.paseo), /incomplete/);
  assert.equal(reads, 128);
  assert.deepEqual(f.imports, []);
}

{
  // Owned bridges have their own provider and session id. Their exact
  // recorded route is useful only to an explicit worker chat action.
  const provider = { extends: "acp", command: ["buzz", "acp-bridge", "--agent", alice, "--owner", owner] };
  const f = fixture(async () => ({ builder: provider }));
  const agent = { id: "worker", provider: "builder", cwd: home, archivedAt: null,
    metadata: { [THREAD_KEY]: threadUrl }, persistence: { provider: "builder", sessionId: alias } };
  f.agents.push(agent);
  const open = () => f.threads.open({ channel, root, worker: true }, f.paseo);
  assert.deepEqual(await open(), { agentId: "worker", imported: false });
  assert.deepEqual(f.imports, []);
  f.threadFails = true;
  await assert.rejects(open(), /thread read failed/);
  f.threadFails = false;
  agent.archivedAt = "2026-11-30T00:00:00Z";
  // The worker's UUID may now load another root. Replay exactly this
  // event on the thread provider without disturbing the archived worker.
  const results = await Promise.all([open(), open()]);
  assert.ok(results.every((r) => r.agentId === "agent-1"));
  assert.equal((await open()).agentId, "agent-1");
  assert.deepEqual(f.imports, [{ cwd: `${home}/workspaces/payments`, sessionId: root }]);
  assert.ok(agent.archivedAt);
  assert.equal(f.agents.length, 2);
  assert.ok(!f.calls.some((call) => /prompt|send|run /.test(call)));
}

{
  const f = fixture();
  const agent = { id: "existing", provider: PROVIDER, cwd: home, activeTurn: { turnId: "reply" },
    metadata: { [CHANNEL_KEY]: channel, [THREAD_KEY]: threadUrl }, persistence: { provider: PROVIDER, sessionId: root } };
  f.agents.push(agent);
  assert.equal((await f.threads.open({ channel, root }, f.paseo)).agentId, agent.id);
  agent.metadata = {};
  assert.equal((await f.threads.open({ channel, root }, f.paseo)).agentId, agent.id);
  assert.deepEqual(f.metadata, []);
  assert.equal(f.imports.length, 0);
}

{
  // A direct action for B must not import a second session during /fresh.
  const provider = { extends: "acp", command: ["buzz", "acp-bridge", "--agent", alice, "--owner", owner] };
  for (const name of ["builder", PROVIDER]) {
    const f = fixture(async () => ({ builder: provider }));
    f.events[root] = { ...f.events[root], pubkey: gateway, tags: [["h", channel], ["d", `buzz-acp:${hex(77)}`]] };
    f.events[hex(77)] = { ...f.events[root], id: hex(77), tags: [["h", channel]] };
    const agent = { id: "busy", provider: name, activeTurn: { turnId: "fresh" },
      persistence: { provider: name, sessionId: hex(77) },
      metadata: { [CHANNEL_KEY]: channel, [THREAD_KEY]: threadUrl.replace(root, hex(77)) } };
    f.agents.push(agent);
    const unrelated = { ...agent, id: "other", metadata: { [THREAD_KEY]: threadUrl.replace(root, hex(88)) } };
    f.paseo.agents.ref = (id) => ({ timeline: { refetch: async ({ direction }) => id === "other"
      ? { agent: unrelated, entries: [] } : ({
      agent, epoch: "one", hasOlder: direction === "tail", startCursor: { seq: 2 },
      entries: direction === "tail" ? [{ item: { type: "assistant_message", text: "working" } }] : [{ turnId: "fresh", item: {
        type: "tool_call", status: "completed", metadata: { title: "Buzz thread" },
        callId: `buzz-thread:${root}`, detail: { type: "unknown", output: { url: threadUrl } },
      } }],
    }) } });
    const open = () => f.threads.open({ channel, root, worker: true }, f.paseo);
    if (name === PROVIDER) assert.equal((await f.threads.open({ channel, root }, f.paseo)).agentId, "busy",
      "a trusted hex alias locates a moved thread even before metadata catches up");
    for (const result of await Promise.all([open(), open()])) assert.equal(result.agentId, "busy");
    await assert.rejects(f.threads.open({ channel, root: hex(77), worker: true }, f.paseo), /moved/);
    f.agents.unshift(unrelated);
    assert.equal((await open()).agentId, "busy");
    agent.activeTurn = null;
    assert.equal((await open()).agentId, "busy", "idle before the recorder catches up");
    agent.metadata[THREAD_KEY] = threadUrl;
    assert.equal((await open()).agentId, "busy");
    f.agents.pop();
    await assert.rejects(open(), /unavailable/);
    assert.deepEqual(f.imports, []);
    assert.ok(!f.calls.some((call) => /prompt|send|run /.test(call)));
  }
}

{
  // The original chat action after a confirmed startup failure is read-only.
  const f = fixture(async () => ({ builder: { extends: "acp", command: ["buzz", "acp-bridge", "--agent", alice, "--owner", owner] } }));
  const agent = { id: "original", provider: "builder", status: "idle", persistence: { provider: "builder", sessionId: alias },
    metadata: { [THREAD_KEY]: threadUrl, [WAITING_KEY]: { kind: "ended", text: "Startup failed" } } };
  const entries = [{ turnId: "failed", item: { type: "tool_call", status: "completed",
    metadata: { title: "Buzz prompt signed" }, callId: `buzz-thread:signed:${channel}:${root}:${hex(88)}` } },
    { turnId: "failed", item: { type: "tool_call", status: "completed", metadata: { title: "Buzz thread" },
      callId: `buzz-thread:${root}:${hex(88)}`, detail: { type: "unknown", output: { url: threadUrl } } } }];
  f.agents.push(agent);
  f.paseo.agents.ref = () => ({ timeline: { refetch: async () => ({ agent, entries }) } });
  assert.equal(summarizeHandoff(agent, entries).status, "Ended");
  const open = () => f.threads.open({ channel, root, worker: true }, f.paseo);
  for (const result of [...await Promise.all([open(), open()]), await open()]) {
    assert.deepEqual(result, { agentId: agent.id, imported: false });
  }
  assert.deepEqual(f.imports, []);
  assert.ok(!f.calls.some(call => /prompt|send|run /.test(call)));
}

{
  // Failed switches block only the implicated root and its trusted aliases.
  const f = fixture();
  const otherRoot = hex(80);
  f.events[otherRoot] = { ...f.events[root], id: otherRoot };
  f.events[root] = { ...f.events[root], pubkey: gateway, tags: [["h", channel], ["d", `buzz-acp:${alias}`]] };
  const agent = { id: "alias", provider: PROVIDER, metadata: { [THREAD_KEY]: threadUrl },
    persistence: { provider: PROVIDER, sessionId: alias } };
  f.agents.push(agent);
  const entries = [{ turnId: "switch", item: { type: "user_message", text: "/fresh" } }];
  const ref = f.paseo.agents.ref;
  f.paseo.agents.ref = (id) => id === agent.id ? { timeline: { refetch: async () => ({ agent, entries }) } } : ref(id);
  const open = (id) => f.threads.open({ channel, root: id, worker: true }, f.paseo);
  await assert.rejects(open(root), /unavailable/);
  assert.equal((await open(otherRoot)).agentId, "agent-1");
  await assert.rejects(open(root), /unavailable/);
  // The live alias now positively names B. Its stale list entry must not
  // stop A opening in a separate exact-root session or select B for A.
  entries.push({ turnId: "switch", item: { type: "tool_call", status: "completed",
    metadata: { title: "Buzz thread" }, callId: `buzz-thread:${hex(91)}`,
    detail: { type: "unknown", output: { url: threadUrl.replace(root, hex(91)) } } } });
  for (const result of await Promise.all([open(root), open(root)])) assert.equal(result.agentId, "agent-2");
  assert.equal((await open(root)).agentId, "agent-2");
  assert.deepEqual(f.imports.map((entry) => entry.sessionId), [otherRoot, root]);
  assert.ok(!f.calls.some((call) => /prompt|send|run /.test(call)));
}

{
  // Concurrent opens of one thread share one import.
  const f = fixture();
  const results = await Promise.all([1, 2, 3].map(() => f.threads.open({ channel, root }, f.paseo)));
  assert.deepEqual(results.map((result) => result.agentId), ["agent-1", "agent-1", "agent-1"]);
  assert.equal(f.imports.length, 1);
}

{
  // A root the gateway started in Paseo carries its session alias: that session is returned.
  const f = fixture();
  f.events[root] = { ...f.events[root], pubkey: gateway, tags: [["h", channel], ["d", `buzz-acp:${alias}`]] };
  f.agents.push({ id: "started-in-paseo", provider: PROVIDER, cwd: `${home}/workspaces/payments`, archivedAt: null, metadata: { [CHANNEL_KEY]: channel },
    persistence: { provider: PROVIDER, sessionId: alias } });
  assert.deepEqual(await f.threads.open({ channel, root }, f.paseo), { agentId: "started-in-paseo", imported: false });
  assert.equal(f.imports.length, 0);
  assert.deepEqual(f.metadata, [], "a session found by its alias may have moved on; its turns record its thread");
  // The same alias on someone else's root names no session of this daemon.
  const g = fixture();
  g.events[root] = { ...g.events[root], pubkey: stranger, tags: [["h", channel], ["d", `buzz-acp:${alias}`]] };
  g.agents.push(structuredClone(f.agents[0]));
  assert.deepEqual(await g.threads.open({ channel, root }, g.paseo), { agentId: "agent-1", imported: true });
  // A failed gateway read fails the open: guessing "not the gateway" would import a second session.
  const h = fixture();
  h.events[root] = structuredClone(f.events[root]);
  h.agents.push(structuredClone(f.agents[0]));
  h.signerFails = true;
  await assert.rejects(h.threads.open({ channel, root }, h.paseo), /gateway profile read failed: relay unavailable/);
  assert.equal(h.imports.length, 0);
  h.signerFails = false;
  assert.deepEqual(await h.threads.open({ channel, root }, h.paseo), { agentId: "started-in-paseo", imported: false }, "a failed read is not cached");
  // A gateway without a profile starts no roots, so its alias is not trusted.
  const k = fixture();
  k.events[root] = structuredClone(f.events[root]);
  k.agents.push(structuredClone(f.agents[0]));
  k.signer = null;
  assert.deepEqual(await k.threads.open({ channel, root }, k.paseo), { agentId: "agent-1", imported: true });
}

{
  // Only buzz-threads sessions count: a thread started on an agent provider gets a thread session.
  const f = fixture();
  f.agents.push({ id: "agent-mode", provider: "brokkr", cwd: `${home}/workspaces/payments`, archivedAt: null, metadata: {},
    persistence: { provider: "brokkr", sessionId: root } });
  assert.deepEqual(await f.threads.open({ channel, root }, f.paseo), { agentId: "agent-1", imported: true });
  // A live session wins over an archived one listed before it.
  const g = fixture();
  g.agents.push({ id: "old", provider: PROVIDER, cwd: `${home}/buzz`, archivedAt: "2026-11-30T00:00:00Z", metadata: {}, persistence: { provider: PROVIDER, sessionId: root } });
  g.agents.push({ id: "live", provider: PROVIDER, cwd: `${home}/workspaces/payments`, archivedAt: null, metadata: {}, persistence: { provider: PROVIDER, sessionId: root } });
  assert.deepEqual(await g.threads.open({ channel, root }, g.paseo), { agentId: "live", imported: false });
  assert.equal(g.imports.length, 0);
}

{
  // A workspace directory must be one plain path component.
  for (const directory of ["a/b", ".hidden"]) {
    const f = fixture();
    f.workspaces = [{ slug: "payments", directory, channel, name: "payments" }];
    await assert.rejects(f.threads.open({ channel, root }, f.paseo), /invalid workspace list output/, directory);
    assert.equal(f.imports.length, 0);
  }
}

{
  // An archived session is revived at its recorded cwd, which the daemon requires.
  const f = fixture();
  f.agents.push({ id: "old", provider: PROVIDER, cwd: `${home}/buzz`, archivedAt: "2026-11-30T00:00:00Z", metadata: {},
    persistence: { provider: PROVIDER, sessionId: root } });
  assert.deepEqual(await f.threads.open({ channel, root }, f.paseo), { agentId: "old", imported: true });
  assert.deepEqual(f.imports, [{ cwd: `${home}/buzz`, sessionId: root }]);
  assert.deepEqual(f.metadata, [{ id: "old", patch: { [CHANNEL_KEY]: channel, [THREAD_KEY]: threadUrl } }]);
  // A thread the session recorded since, after a `/fresh` turn, stays recorded.
  const g = fixture();
  const newer = `buzz://message?channel=${channel}&id=${hex(77)}`;
  g.agents.push({ id: "moved", provider: PROVIDER, cwd: `${home}/workspaces/payments`, archivedAt: null,
    metadata: { [CHANNEL_KEY]: channel, [THREAD_KEY]: newer }, persistence: { provider: PROVIDER, sessionId: root } });
  await assert.rejects(g.threads.open({ channel, root }, g.paseo), /moved/);
  g.events[hex(77)] = { ...g.events[root], id: hex(77) };
  assert.deepEqual(await g.threads.open({ channel, root: hex(77) }, g.paseo), { agentId: "moved", imported: false });
  assert.deepEqual(g.imports, []);
  assert.deepEqual(g.metadata, []);
  g.agents[0].metadata[CHANNEL_KEY] = other;
  assert.equal((await g.threads.open({ channel, root: hex(77) }, g.paseo)).agentId, "moved");
  assert.deepEqual(g.metadata, [{ id: "moved", patch: { [CHANNEL_KEY]: channel } }]);
  g.agents[0].archivedAt = "2026-11-30T00:00:00Z";
  const exact = await g.threads.open({ channel, root: hex(77) }, g.paseo);
  assert.equal(exact.agentId, "agent-1");
  assert.deepEqual(g.imports, [{ cwd: `${home}/workspaces/payments`, sessionId: hex(77) }]);
  assert.equal((await g.threads.open({ channel, root: hex(77) }, g.paseo)).agentId, exact.agentId);
}

{
  // A UUID can identify multiple roots after /fresh. An archived alias
  // never proves which history the bridge would replay, even with metadata.
  const f = fixture();
  const next = hex(77);
  for (const id of [root, next]) {
    f.events[id] = { ...f.events[root], id, pubkey: gateway, tags: [["h", channel], ["d", `buzz-acp:${alias}`]] };
  }
  f.agents.push({ id: "stale", provider: PROVIDER, cwd: home, archivedAt: "2026-11-30T00:00:00Z",
    metadata: { [THREAD_KEY]: threadUrl }, persistence: { provider: PROVIDER, sessionId: alias } });
  for (const id of [root, next, root]) {
    const opened = await f.threads.open({ channel, root: id, worker: true }, f.paseo);
    assert.equal(f.agents.find((a) => a.id === opened.agentId).persistence.sessionId, id);
  }
  assert.deepEqual(f.imports.map((item) => item.sessionId), [root, next]);
  assert.ok(f.agents[0].archivedAt);
  assert.ok(!f.calls.some((call) => /prompt|send|run /.test(call)));
}

{
  for (const archivedAt of [null, "2026-11-30T00:00:00Z"]) {
    for (const handle of [{ sessionId: root }, { sessionId: alias, nativeHandle: root }]) {
      const f = fixture();
      f.agents.push({ id: "moved", provider: PROVIDER, cwd: home, archivedAt,
        metadata: { [THREAD_KEY]: threadUrl.replace(root, hex(77)) }, persistence: { provider: PROVIDER, ...handle } });
      await assert.rejects(f.threads.open({ channel, root, worker: true }, f.paseo), /moved/);
      assert.deepEqual(f.imports, []);
      assert.deepEqual(f.metadata, []);
      assert.ok(!f.calls.some((call) => call.startsWith("paseo ") || /prompt|send|run /.test(call)));
    }
  }
}

{
  // A lone root marker is top-level in Buzz, so the message opens by its own id.
  const f = fixture();
  f.events[root].tags = [["h", channel], ["e", hex(9), "", "root"]];
  assert.deepEqual(await f.threads.open({ channel, root }, f.paseo), { agentId: "agent-1", imported: true });
  assert.equal(f.imports[0].sessionId, root);
}

{
  // A root the gateway started in a workspace names it among the channel's workspaces.
  const f = fixture();
  f.workspaces = [{ slug: "newer", directory: "newer", channel }, { slug: "payments", directory: "payments", channel }];
  f.events[root].pubkey = gateway;
  f.events[root].tags.push(["paseo-workspace", "payments"]);
  await f.threads.open({ channel, root }, f.paseo);
  assert.equal(f.imports[0].cwd, `${home}/workspaces/payments`);
  const g = fixture();
  g.workspaces = [{ slug: "newer", directory: "newer", channel }, { slug: "payments", directory: "payments", channel }];
  await g.threads.open({ channel, root }, g.paseo);
  assert.equal(g.imports[0].cwd, `${home}/workspaces/newer`, "otherwise the newest workspace");
  // A root that names no workspace opens in the workspace the request came
  // from, when that workspace is bound to the channel.
  const h = fixture();
  h.workspaces = [{ slug: "newer", directory: "newer", channel }, { slug: "payments", directory: "payments", channel },
    { slug: "docs", directory: "docs", channel: other }];
  await h.threads.open({ channel, root, directory: "payments" }, h.paseo);
  assert.equal(h.imports[0].cwd, `${home}/workspaces/payments`);
  const k = fixture();
  k.workspaces = h.workspaces;
  await k.threads.open({ channel, root, directory: "docs" }, k.paseo);
  assert.equal(k.imports[0].cwd, `${home}/workspaces/newer`, "a workspace of another channel is not used");
  const m = fixture();
  m.workspaces = h.workspaces;
  m.events[root].pubkey = owner;
  m.events[root].tags.push(["paseo-workspace", "newer"]);
  await m.threads.open({ channel, root, directory: "payments" }, m.paseo);
  assert.equal(m.imports[0].cwd, `${home}/workspaces/newer`, "the root's own workspace wins");
  assert.ok(!m.calls.includes("buzz --format compact users get"), "an owner's root needs no gateway read");
  // A channel member's root, or a root with two workspace tags, chooses no workspace.
  for (const [pubkey, tags] of [[alice, [["paseo-workspace", "newer"]]], [owner, [["paseo-workspace", "newer"], ["paseo-workspace", "newer"]]],
    [owner, [["paseo-workspace", ""]]]]) {
    const n = fixture();
    n.workspaces = h.workspaces;
    n.events[root].pubkey = pubkey;
    n.events[root].tags.push(...tags);
    await n.threads.open({ channel, root, directory: "payments" }, n.paseo);
    assert.equal(n.imports[0].cwd, `${home}/workspaces/payments`, JSON.stringify([pubkey.slice(-2), tags]));
  }
}

{
  // The search pages through the whole agent list.
  const f = fixture();
  for (let i = 0; i < 250; i++) {
    f.agents.push({ id: `x${i}`, provider: "claude", cwd: "/", archivedAt: null, metadata: {}, persistence: { provider: "claude", sessionId: `s${i}` } });
  }
  f.agents.push({ id: "late", provider: PROVIDER, cwd: "/", archivedAt: null, metadata: { [CHANNEL_KEY]: channel }, persistence: { provider: PROVIDER, sessionId: root } });
  assert.deepEqual(await f.threads.open({ channel, root }, f.paseo), { agentId: "late", imported: false });
}

{
  // Errors reach the caller with the reason.
  const f = fixture();
  await assert.rejects(f.threads.open({ channel: other, root }, f.paseo), /no Paseo workspace is bound to channel/);
  await assert.rejects(f.threads.open({ channel, root: "not-hex" }, f.paseo), /needs a channel UUID/);
  f.events[root].tags = [["h", other]];
  await assert.rejects(f.threads.open({ channel, root }, f.paseo), /is not in channel/);
  f.events[root].tags = [["h", channel], ["e", hex(9), "", "root"], ["e", hex(9), "", "reply"]];
  await assert.rejects(f.threads.open({ channel, root }, f.paseo), /is not a thread root/);
  f.events[root] = { ...f.events[root], kind: 40002, tags: [["h", channel]] };
  await assert.rejects(f.threads.open({ channel, root }, f.paseo), /only chat threads \(kind 9\) open as a session; .* is kind 40002/);
  f.events[root].kind = 9;
  f.events[root].tags = [["h", channel]];
  f.threadFails = true;
  await assert.rejects(f.threads.open({ channel, root }, f.paseo), /thread read failed: event is not in channel/);
  f.threadFails = false;
  f.importFails = "session is not a thread for this channel and agent";
  await assert.rejects(f.threads.open({ channel, root }, f.paseo), /import failed: session is not a thread for this channel and agent/);
  assert.equal(f.agents.length, 0);
  f.importFails = null;
  f.metadataFails = true;
  await assert.rejects(f.threads.open({ channel, root }, f.paseo), /thread session agent-1 is open, but recording its channel failed: metadata store unavailable; retry/);
  f.metadataFails = false;
  assert.deepEqual(await f.threads.open({ channel, root }, f.paseo), { agentId: "agent-1", imported: false }, "a retry records the channel");
  assert.equal(f.metadata.length, 1);
}

{
  const f = fixture();
  const open = () => f.threads.open({ channel, root, worker: true }, f.paseo);
  f.metadataFails = true;
  await assert.rejects(open(), /metadata store unavailable/);
  f.metadataFails = false;
  assert.equal((await open()).agentId, "agent-1");
  assert.equal(f.agents[0].metadata[THREAD_KEY], threadUrl);
  assert.equal(f.imports.length, 1);
}

{
  const f = fixture();
  const ref = f.paseo.agents.ref;
  let seq = 501, submitted = null;
  f.paseo.agents.ref = (id) => ({ ...ref(id), timeline: { refetch: async ({ limit }) => ({
    agent: { ...f.agents.find((a) => a.id === id), lastUserMessageAt: submitted }, epoch: "history", endCursor: { seq },
    hasOlder: true, startCursor: { seq: seq - limit }, entries: Array.from({ length: limit }, () => ({ seqEnd: seq, item: {} })),
  }) } });
  const open = () => f.threads.open({ channel, root, worker: true }, f.paseo);
  assert.equal((await open()).agentId, "agent-1");
  assert.equal((await open()).agentId, "agent-1");
  seq += 550;
  assert.equal((await open()).agentId, "agent-1", "incoming history does not move an untouched session");
  assert.equal(f.agents[0].metadata["buzz-channels.import-position"].seq, 501);
  submitted = "now";
  await assert.rejects(open(), /unavailable/);
  assert.equal(f.imports.length, 1);
}

{
  // A persisted exact handle survives both failures, even after plugin restart.
  for (const failure of ["write", "read", "workspace", "none"]) {
    const f = fixture();
    const ref = f.paseo.agents.ref;
    let failRead = failure === "read" || failure === "workspace";
    let local = false, offline = false, reply = false;
    f.paseo.agents.ref = (id) => ({ ...ref(id),
      refresh: async () => ({ agent: { ...f.agents.find((a) => a.id === id), lastUserMessageAt: local ? "now" : null } }),
      timeline: { refetch: async ({ limit, cursor }) => {
        if (offline && id === "agent-1") throw new Error("timeline temporarily offline");
        if (failRead) { failRead = false; throw new Error("tail unavailable"); }
        const agent = f.agents.find((a) => a.id === id);
        const switched = (local || reply) && id === "agent-1";
        const end = cursor?.seq ?? (switched ? 502 : 501);
        const entries = Array.from({ length: limit }, (_, index) => ({
          seqStart: end - limit + index + 1, seqEnd: end - limit + index + 1, item: { type: "assistant_message" },
        }));
        entries.at(-1).item = { type: "user_message", text: "/fresh original post" };
        if (switched) {
          entries.at(-1).turnId = "live";
          if (entries.length > 1) entries.at(-2).item = { type: "user_message", text: "/fresh historical" };
          if (reply) entries.at(-1).item.text = "ordinary message";
        }
        return { agent: { ...agent, lastUserMessageAt: switched ? "now" : null }, epoch: id,
          endCursor: { seq: end }, startCursor: { seq: end - limit + 1 }, hasOlder: true, entries };
      } } });
    const open = (id = root, worker = true) => f.threads.open({ channel, root: id, worker }, f.paseo);
    f.metadataFails = failure === "write";
    if (f.metadataFails) await assert.rejects(open(), /metadata store unavailable/);
    else if (failRead) await assert.rejects(open(root, failure !== "workspace"), /confirm the imported history/);
    else await open();
    f.metadataFails = false;
    f.threads = createThreads({ owner, exec: f.exec, home });
    const otherRoot = hex(222);
    f.events[otherRoot] = { ...f.events[root], id: otherRoot };
    offline = true;
    assert.equal((await open(otherRoot)).agentId, "agent-2", "unrelated import is independent");
    offline = false;
    if (failure === "workspace") {
      assert.equal((await open(root, false)).agentId, "agent-1");
      assert.equal(f.agents[0].metadata["buzz-channels.import-position"].seq, 501);
    }
    for (const result of await Promise.all([open(), open()])) assert.equal(result.agentId, "agent-1");
    assert.equal(f.agents[0].metadata[THREAD_KEY], threadUrl);
    assert.equal(f.agents[0].metadata["buzz-channels.import-position"]?.seq, 501);
    assert.equal((await open()).agentId, "agent-1", "replayed command text stays history");
    reply = true;
    assert.equal((await open()).agentId, "agent-1", "ordinary local reply does not reclassify history");
    reply = false;
    local = true;
    await assert.rejects(open(), /unavailable/, "an unconfirmed live command invalidates the replay");
    assert.deepEqual(f.imports.map((entry) => entry.sessionId), [root, otherRoot]);
    assert.ok(!f.calls.some((call) => /prompt|send|run /.test(call)));
  }
}

{
  // A retry cannot repair the old metadata over a new confirmed route.
  const f = fixture();
  const open = () => f.threads.open({ channel, root, worker: true }, f.paseo);
  f.metadataFails = true;
  await assert.rejects(open(), /metadata store unavailable/);
  f.metadataFails = false;
  const ref = f.paseo.agents.ref;
  const newer = `buzz://message?channel=${other}&id=${hex(88)}`;
  let reads = 0;
  f.paseo.agents.ref = (id) => ({ ...ref(id), timeline: { refetch: async () => {
    if (++reads === 2) f.agents[0].metadata = { [CHANNEL_KEY]: other, [THREAD_KEY]: newer };
    return { agent: structuredClone(f.agents[0]), entries: [] };
  } } });
  await assert.rejects(open(), /changed/);
  assert.deepEqual(f.agents[0].metadata, { [CHANNEL_KEY]: other, [THREAD_KEY]: newer });
  assert.deepEqual(f.metadata, []);
  assert.equal(f.imports.length, 1);
}

{
  // A refused import returns the session another client imported meanwhile.
  const f = fixture();
  f.importFails = "Provider session is already imported";
  const original = f.paseo.agents.list;
  let calls = 0;
  f.paseo.agents.list = async (options) => {
    calls += 1;
    if (calls === 2) f.agents.push({ id: "raced", provider: PROVIDER, cwd: "/", archivedAt: null, metadata: {}, persistence: { provider: PROVIDER, sessionId: root } });
    return original(options);
  };
  assert.deepEqual(await f.threads.open({ channel, root }, f.paseo), { agentId: "raced", imported: false });
  // An archived session found after a refused import is not an open session: the import error stands.
  const g = fixture();
  g.agents.push({ id: "old", provider: PROVIDER, cwd: `${home}/buzz`, archivedAt: "2026-11-30T00:00:00Z", metadata: {}, persistence: { provider: PROVIDER, sessionId: root } });
  g.importFails = "cwd does not match";
  await assert.rejects(g.threads.open({ channel, root }, g.paseo), /import failed: cwd does not match/);
}

// --- channel.members: the names @Name resolves against ---
{
  const keys = Array.from({ length: 250 }, (_, i) => hex(100 + i));
  const reads = [];
  let failProfiles = false;
  const exec = async (command, args) => {
    const line = args.join(" ");
    if (line === `--format json channels members --channel ${channel}`) {
      return { code: 0, stdout: JSON.stringify([...keys.map((pubkey, i) => ({ pubkey, role: i === 0 ? "bot" : "member" })), { pubkey: keys[0], role: "member" }, { pubkey: "bad" }]), stderr: "" };
    }
    if (line.startsWith("--format json users get")) {
      reads.push(args.filter((arg) => arg !== "--pubkey").slice(4));
      // A log line precedes the error line; the last JSON line gives the reason.
      if (failProfiles) {
        return { code: 2, stdout: "", stderr: `${JSON.stringify({ level: "warn", message: "retrying" })}\n${JSON.stringify({ error: "network", message: "relay unavailable" })}\n` };
      }
      const asked = args.filter((_, i) => args[i - 1] === "--pubkey");
      const profiles = asked.filter((key) => key !== keys[2]).map((pubkey, i) => (
        i === 1 ? { pubkey, display_name: "", name: "ignored" } : { pubkey, name: `m${pubkey.slice(-3)}` }));
      // A profile for a key this batch did not ask for is ignored.
      if (!asked.includes(keys[2])) profiles.push({ pubkey: keys[2], name: "stray" });
      return { code: 0, stdout: JSON.stringify(profiles), stderr: "" };
    }
    throw new Error(`unexpected ${line}`);
  };
  const threads = createThreads({ owner, exec, home });
  const { members: listed } = await threads.members({ channel });
  assert.equal(listed.length, 250, "duplicate and invalid member rows are dropped");
  assert.deepEqual(reads.map((batch) => batch.length), [200, 50], "profiles are read in bounded batches");
  assert.deepEqual(listed[0], { pubkey: keys[0], name: `m${keys[0].slice(-3)}`, role: "bot" });
  assert.equal(listed[1].name, null, "an empty display_name is no name");
  assert.equal(listed[2].name, null, "a member without a profile has no name");
  failProfiles = true;
  await assert.rejects(threads.members({ channel }), /profile read failed: relay unavailable/);
  await assert.rejects(threads.members({ channel: "nope" }), /needs a channel UUID/);
  const crowded = createThreads({ owner, home, exec: async () => ({ code: 0, stdout: JSON.stringify(Array.from({ length: 1001 }, (_, i) => ({ pubkey: hex(i) }))), stderr: "" }) });
  await assert.rejects(crowded.members({ channel }), /more than 1000 members/);
}

// --- The shared runner keeps a bounded stderr for error messages ---
{
  const failed = await run(process.execPath, ["-e", "process.stderr.write(JSON.stringify({error:{message:'boom'}})); process.exit(3)"]);
  assert.equal(failed.code, 3);
  assert.equal(JSON.parse(failed.stderr).error.message, "boom");
  const noisy = await run(process.execPath, ["-e", "process.stderr.write('x'.repeat(200000)); process.stdout.write('ok')"]);
  assert.equal(noisy.code, 0);
  assert.equal(noisy.stdout, "ok");
  assert.equal(noisy.stderr.length, 64 * 1024);
  const controller = new AbortController();
  const started = Date.now();
  const pending = run(process.execPath, ["-e", "setTimeout(() => {}, 60000)"], 120_000, controller.signal);
  setTimeout(() => controller.abort(), 50);
  assert.equal((await pending).code, -1, "an aborted run fails");
  assert.ok(Date.now() - started < 10_000, "an aborted run stops its process at once");
  assert.equal((await run(process.execPath, ["-e", "0"], 1000, controller.signal)).code, -1, "an aborted signal starts nothing");
}

// --- Activity summaries carry the starter and participants by pubkey ---
{
  const names = { [alice]: "Alice", [bob]: "Bob" };
  const reply = (to) => [["e", to, "", "root"], ["e", to, "", "reply"]];
  const { threads } = summarize([
    { id: root, kind: 9, pubkey: alice, created_at: 100, content: "Login fails", tags: [] },
    { id: hex(20), kind: 9, pubkey: bob, created_at: 200, content: "Same here", tags: reply(root) },
    { id: hex(21), kind: 9, pubkey: bob, created_at: 150, content: "Reply to an older thread", tags: reply(hex(30)) },
    { id: hex(22), kind: 40002, pubkey: bob, created_at: 140, content: "A stream message", tags: [] },
    { id: hex(23), kind: 40002, pubkey: bob, created_at: 130, content: "Stream reply", tags: reply(hex(31)) },
  ], (key) => names[key]);
  assert.deepEqual(threads.map((thread) => [thread.root, thread.openable]), [[root, true], [hex(30), true], [hex(22), false], [hex(31), false]],
    "only kind 9 threads open as a session; an unseen root counts when its messages are kind 9");
  assert.deepEqual(threads[0].starter, { pubkey: alice, name: "Alice" });
  assert.deepEqual(threads[0].participants, [{ pubkey: alice, name: "Alice" }, { pubkey: bob, name: "Bob" }]);
  assert.equal(threads[1].starter, null, "a root outside the window has no known starter");
  const mixed = summarize([
    { id: root, kind: 9, pubkey: alice, created_at: 100, content: "Root", tags: [] },
    { id: hex(24), kind: 9, pubkey: bob, created_at: 110, content: "Reply", tags: reply(root.toUpperCase()) },
  ], (key) => names[key]).threads;
  assert.deepEqual(mixed.map((thread) => [thread.root, thread.messages, thread.openable]), [[root, 2, true]],
    "a reply that spells the root in uppercase joins the root's thread");
}

{
  // Alternating modes must reserve queue slots before waiting on the same root.
  const f = fixture();
  const requests = Array.from({ length: 20 }, (_, n) =>
    f.threads.open({ channel, root, worker: Boolean(n % 2) }, f.paseo));
  for (let n = 0; n < 20; n++) requests.push(f.threads.open({ channel, root }, f.paseo));
  const results = await Promise.allSettled(requests);
  assert.equal(results.filter((r) => r.status === "rejected" && /too many/.test(r.reason.message)).length, 20);
  assert.equal(results.filter((r) => r.status === "fulfilled" && r.value.agentId === "agent-1").length, 20);
  assert.equal(f.imports.length, 1);
}

// --- Bounds: concurrent requests, coalesced roster reads, shutdown ---
{
  const gates = [];
  const signals = [];
  let rosterReads = 0;
  // Like run(): an aborted signal fails the command at once.
  const exec = (command, args, _timeoutMs, signal) => {
    signals.push(signal);
    if (args.includes("members")) rosterReads += 1;
    if (signal.aborted) return Promise.resolve({ code: -1, stdout: "", stderr: "" });
    return new Promise((resolve) => {
      signal.addEventListener("abort", () => resolve({ code: -1, stdout: "", stderr: "" }), { once: true });
      gates.push(() => resolve({ code: 0, stdout: JSON.stringify(args.includes("members") ? [] : [{ slug: "p", directory: "p", channel }]), stderr: "" }));
    });
  };
  const threads = createThreads({ owner, exec, home });
  const paseo = fixture().paseo;
  const roster = [threads.members({ channel }), threads.members({ channel: channel.toUpperCase() })];
  const opens = Array.from({ length: 19 }, (_, i) => threads.open({ channel, root: hex(100 + i) }, paseo));
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(gates.length, 4, "four requests run helpers at once");
  assert.equal(rosterReads, 1, "concurrent roster reads of one channel share one read");
  await assert.rejects(threads.open({ channel, root: hex(200) }, paseo), /too many Ghost Kitchen channel requests are running; retry/);
  assert.ok(signals.every((signal) => signal instanceof AbortSignal && !signal.aborted));
  threads.close();
  assert.ok(signals.every((signal) => signal.aborted), "closing stops running helpers");
  const settled = await Promise.allSettled([...roster, ...opens]);
  assert.ok(settled.every((result) => result.status === "rejected"), "nothing completes after close");
  const stopped = settled.filter((result) => /plugin is stopping/.test(result.reason.message));
  assert.equal(stopped.length, 16, "closing drops every waiting request");
  await assert.rejects(threads.members({ channel }), /plugin is stopping/);
}

{
  const f = fixture();
  let release;
  const ref = f.paseo.agents.ref;
  f.paseo.agents.ref = (id) => ({ ...ref(id), timeline: { refetch: () =>
    new Promise((resolve) => { release = () => resolve({ agent: f.agents[0], entries: [] }); }),
  } });
  const pending = f.threads.open({ channel, root, worker: true }, f.paseo);
  while (!release) await new Promise((resolve) => setImmediate(resolve));
  f.threads.close();
  await assert.rejects(pending, /plugin is stopping/);
  release();
  assert.equal(f.metadata.length, 0, "closing during replay verification prevents repair");
}

{
  const f = fixture();
  const now = Date.now;
  f.paseo.agents.list = async () => {
    Date.now = () => now() + 11_000;
    return { entries: [], pageInfo: { hasMore: false } };
  };
  try {
    await assert.rejects(f.threads.open({ channel, root, worker: true }, f.paseo), /incomplete/);
    assert.deepEqual(f.imports, []);
  } finally {
    Date.now = now;
  }
}

for (const shutdown of [true, false]) {
  // Expired or cancelled joins must not write after the recorder resumes.
  if (!shutdown) mock.timers.enable({ apis: ["setTimeout"] });
  const f = fixture();
  const agent = { id: "queued", provider: PROVIDER, metadata: {}, persistence: { provider: PROVIDER, sessionId: root } };
  f.agents.push(agent);
  let release;
  const recording = enqueueBinding(agent.id, () => new Promise((resolve) => { release = resolve; }));
  const opened = new Promise((resolve) => {
    const ref = f.paseo.agents.ref;
    f.paseo.agents.ref = id => { resolve(); return ref(id); };
  });
  const pending = f.threads.open({ channel, root }, f.paseo);
  await opened;
  await new Promise((resolve) => setImmediate(resolve));
  if (shutdown) f.threads.close();
  else mock.timers.tick(10_001);
  await assert.rejects(pending, shutdown ? /plugin is stopping/ : /incomplete/);
  if (!shutdown) mock.timers.reset();
  release();
  await recording;
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(f.metadata, []);
}

// --- An open that resumes after shutdown changes nothing ---
for (const live of [true, false]) {
  const f = fixture();
  if (live) f.agents.push({ id: "live", provider: PROVIDER, cwd: "/", archivedAt: null, metadata: {}, persistence: { provider: PROVIDER, sessionId: root } });
  let release;
  const list = f.paseo.agents.list;
  f.paseo.agents.list = (options) => new Promise((resolve) => { release = () => resolve(list(options)); });
  const pending = f.threads.open({ channel, root }, f.paseo);
  while (!release) await new Promise((resolve) => setImmediate(resolve));
  f.threads.close();
  await assert.rejects(pending, /plugin is stopping/);
  release();
  assert.equal(f.metadata.length, 0, "no metadata write after close");
  assert.equal(f.imports.length, 0, "no import after close");
}

console.log("test-threads: ok");

{
  // Paseo 0.21 with the plugin owning buzz-threads: an import takes only the
  // encoded persistence handle and stores the session id in its metadata. The
  // first open imports with the handle; the repeat finds that session again.
  const previous = process.env.BUZZ_PASEO_PLUGIN_PROVIDERS;
  process.env.BUZZ_PASEO_PLUGIN_PROVIDERS = "1";
  try {
    const f = fixture();
    const bare = f.exec;
    f.threads = createThreads({ owner, home, exec: async (command, args) => {
      if (command !== "paseo") return bare(command, args);
      const id = args[args.indexOf("--") + 1];
      if (!id.startsWith("plugin:")) return { code: 1, stdout: "", stderr: "Invalid plugin provider persistence handle" };
      const persistence = JSON.parse(id.slice("plugin:".length));
      f.imports.push({ sessionId: persistence.data.sessionId });
      f.agents.push({ id: "plugin-1", provider: PROVIDER, cwd: "/", archivedAt: null, metadata: {},
        persistence: { provider: PROVIDER, sessionId: id, metadata: { pluginProviderPersistence: persistence } } });
      return { code: 0, stdout: JSON.stringify({ agentId: "plugin-1" }), stderr: "" };
    } });
    assert.deepEqual(await f.threads.open({ channel, root }, f.paseo), { agentId: "plugin-1", imported: true });
    assert.deepEqual(f.imports, [{ sessionId: root }]);
    assert.deepEqual(f.metadata, [{ id: "plugin-1", patch: { [CHANNEL_KEY]: channel, [THREAD_KEY]: threadUrl } }]);
    assert.deepEqual(await f.threads.open({ channel, root }, f.paseo), { agentId: "plugin-1", imported: false });
    assert.equal(f.imports.length, 1, "the plugin session is found by the id in its handle, not imported again");
  } finally {
    if (previous === undefined) delete process.env.BUZZ_PASEO_PLUGIN_PROVIDERS; else process.env.BUZZ_PASEO_PLUGIN_PROVIDERS = previous;
  }
}

{
  // Order Up background workers are discovered via includeBackground and must
  // never be duplicated into visible foreground sessions by importNew or open.
  const f = fixture();
  const listOrig = f.paseo.agents.list;
  let sawIncludeBackground = false;
  f.paseo.agents.list = async (opts) => {
    if (opts?.filter?.includeBackground === true) sawIncludeBackground = true;
    return listOrig(opts);
  };
  f.agents.push({
    id: "bg-worker-1",
    provider: "buzz-codex",
    cwd: "/home/paseo/assistant",
    archivedAt: null,
    background: true,
    labels: { "order-up.run": "11111111-1111-4111-8111-111111111111" },
    metadata: {},
    persistence: { provider: "buzz-codex", sessionId: root },
  });
  const imported = await f.threads.importNew({ channel, root }, f.paseo);
  assert.equal(sawIncludeBackground, true, "threads list must include background agents");
  assert.deepEqual(imported, { agentId: "bg-worker-1", imported: false, background: true });
  assert.equal(f.imports.length, 0, "importNew must not create a visible foreground copy of an Order Up worker");
  await assert.rejects(
    f.threads.open({ channel, root, worker: true }, f.paseo),
    /background Order Up worker/,
  );
  assert.equal(f.imports.length, 0, "open must not foreground-import an Order Up background worker");

  // Even without a local Paseo record, an owner-authored Order Up worker root is skipped by importNew.
  const f2 = fixture();
  f2.events[root] = { id: root, kind: 9, pubkey: owner, created_at: 1, content: "[order-up-worker run=11111111 role=implement]\nDo work", tags: [["h", channel]] };
  const skipped = await f2.threads.importNew({ channel, root }, f2.paseo);
  assert.deepEqual(skipped, { agentId: null, imported: false, background: true });
  assert.equal(f2.imports.length, 0, "owner-authored Order Up worker thread must not auto-import into foreground");
}

function largeHome(count) {
  const f = fixture();
  f.agents = Array.from({ length: count }, (_, i) => ({
    id: `native-${i}`, provider: "native", metadata: {}, archivedAt: i % 2 ? "old" : null,
    persistence: { provider: "native", sessionId: String(i) },
  }));
  return f;
}

for (const size of [1999, 2000, 2001, 2085, 10001]) {
  test(`Open at ${size} records prefers the last live binding and revalidates repeat opens`, async () => {
    const f = largeHome(size);
    f.events[root].pubkey = owner;
    f.events[root].tags.push(["d", `buzz-acp:${alias}`]);
    const live = { id: "live", provider: PROVIDER, metadata: { [THREAD_KEY]: threadUrl },
      persistence: { provider: PROVIDER, sessionId: root } };
    f.agents[size - 2] = { ...live, id: "old", archivedAt: "old", persistence: { provider: PROVIDER, sessionId: alias } };
    f.agents[size - 1] = live;
    const open = () => f.threads.open({ channel, root }, f.paseo);
    assert.equal((await open()).agentId, live.id);
    const list = f.paseo.agents.list;
    f.paseo.agents.list = () => assert.fail("verified repeat needs no list");
    assert.equal((await open()).agentId, live.id);
    f.paseo.agents.list = list;
    live.metadata[THREAD_KEY] = `buzz://message?channel=${other}&id=${hex(99)}`;
    await assert.rejects(open(), /moved/);
    assert.equal(f.imports.length, 0);
  });
}

// Retries a paused search the way the Board's Retry does, within a fixed bound.
async function retried(open, limit = 40) {
  for (let call = 1; ; call++) {
    try { return await open(); }
    catch (error) {
      if (call === limit || !/Retry to continue|Search incomplete/i.test(error.message)) throw error;
    }
  }
}

test("resumed missing and archived opens import only once after a complete search", async () => {
  for (const archived of [true, false]) {
    const f = largeHome(13001);
    if (archived) f.agents[500] = { id: "archive", provider: PROVIDER, cwd: home, archivedAt: "old",
      metadata: {}, persistence: { provider: PROVIDER, sessionId: root } };
    const open = () => f.threads.open({ channel, root }, f.paseo);
    await assert.rejects(open(), /Retry to continue/);
    assert.equal(f.imports.length, 0);
    await assert.rejects(open(), /Confirmed 12800 of 13001/);
    const [a, b] = await Promise.all([open(), open()]);
    assert.equal(a.agentId, archived ? "archive" : "agent-1");
    assert.deepEqual(a, b);
    assert.equal(f.imports.length, 1);
    assert.equal(f.agents.filter(agent => agent.persistence.sessionId === root && !agent.archivedAt).length, 1);
  }
});

test("a session added behind a paused search's cursor blocks the import", async () => {
  const f = largeHome(13001);
  f.events[root].pubkey = owner;
  f.events[root].tags.push(["d", `buzz-acp:${alias}`]);
  const open = () => f.threads.open({ channel, root }, f.paseo);
  await assert.rejects(open(), /Retry to continue/);
  // Both page boundaries of the processed prefix stay as they were.
  f.agents[500] = { id: "interior", provider: PROVIDER, metadata: { [THREAD_KEY]: threadUrl },
    persistence: { provider: PROVIDER, sessionId: alias } };
  await assert.rejects(retried(open), /history changed/);
  assert.equal(f.imports.length, 0);
  assert.equal((await open()).agentId, "interior");
  assert.equal(f.imports.length, 0);
});

test("routine activity and reordering do not invalidate a paused search", async () => {
  const f = largeHome(13001);
  const open = () => f.threads.open({ channel, root }, f.paseo);
  await assert.rejects(open(), /Retry to continue/);
  f.agents[0].updatedAt = "later";
  f.agents[0].status = "running";
  [f.agents[1], f.agents[2]] = [f.agents[2], f.agents[1]];
  assert.equal((await retried(open)).agentId, "agent-1");
  assert.equal(f.imports.length, 1);
});

test("a confirmation that times out examines the last page again", async () => {
  const f = largeHome(13001);
  const open = () => f.threads.open({ channel, root }, f.paseo);
  await assert.rejects(open(), /Retry to continue/);
  const list = f.paseo.agents.list;
  f.paseo.agents.list = async query => {
    if (!query.page.cursor) throw Object.assign(new Error("slow list"), { name: "TimeoutError" });
    return list(query);
  };
  await assert.rejects(open(), /could not confirm them in time/);
  assert.equal(f.imports.length, 0);
  f.paseo.agents.list = list;
  f.agents[13000] = { id: "late", provider: PROVIDER, metadata: { [THREAD_KEY]: threadUrl },
    persistence: { provider: PROVIDER, sessionId: root } };
  assert.equal((await open()).agentId, "late");
  assert.equal(f.imports.length, 0);
});

test("invalidated continuation, changed generation and truncated totals cannot authorize import", async () => {
  const f = largeHome(13001);
  const open = () => f.threads.open({ channel, root }, f.paseo);
  await assert.rejects(open(), /Retry to continue/);
  f.agents[0].id = "replaced";
  await assert.rejects(retried(open), /history changed/);
  const list = f.paseo.agents.list;
  f.paseo.agents.list = async query => ({ ...await list(query), sync: { generation: query.page.cursor ?? "first" } });
  await assert.rejects(open(), /history changed/);
  f.paseo.agents.list = async () => ({ entries: [], pageInfo: { hasMore: false, totalCount: 1 } });
  await assert.rejects(open(), /history changed/);
  assert.equal(f.imports.length, 0);
});

for (const archived of [true, false]) test(`a running agent cannot block a multi-page Open (archived=${archived})`, async () => {
  const f = largeHome(2085);
  if (archived) f.agents[500] = { id: "archive", provider: PROVIDER, cwd: home, archivedAt: "old",
    metadata: {}, persistence: { provider: PROVIDER, sessionId: root } };
  const list = f.paseo.agents.list;
  let calls = 0;
  f.paseo.agents.list = query => {
    Object.assign(f.agents[0], { updatedAt: String(++calls), status: "running", lastUserMessageAt: String(calls),
      activeTurn: { turnId: String(calls) } });
    return list(query);
  };
  assert.equal((await f.threads.open({ channel, root }, f.paseo)).agentId, archived ? "archive" : "agent-1");
  assert.equal(f.imports.length, 1);
});

test("a search paused inside a page skips no session when activity reorders it", async t => {
  const f = largeHome(3);
  let clock = Date.now();
  t.mock.method(Date, "now", () => clock);
  f.agents[2] = { id: "live", provider: PROVIDER, metadata: { [THREAD_KEY]: threadUrl },
    persistence: { provider: PROVIDER, sessionId: root } };
  const list = f.paseo.agents.list;
  let stall = true;
  f.paseo.agents.list = async query => {
    const page = await list(query);
    // The deadline passes while the second row is examined.
    const second = page.entries[1].agent, persistence = second.persistence;
    if (stall) Object.defineProperty(second, "persistence", { enumerable: true, get: () => {
      if (stall) clock += 9_500;
      stall = false;
      return persistence;
    } });
    return page;
  };
  const open = () => f.threads.open({ channel, root }, f.paseo);
  await assert.rejects(open(), /Retry to continue/);
  // The unexamined match moves ahead of the rows already examined.
  f.agents.unshift(f.agents.pop());
  assert.equal((await open()).agentId, "live");
  assert.equal(f.imports.length, 0);
});

// The head reread keeps the same first row while the listing grows behind it.
for (const [name, change] of [
  ["snapshot and total", page => ({ ...page.pageInfo, snapshotId: "second", totalCount: 3 })],
  ["total", page => ({ ...page.pageInfo, totalCount: 3 })],
  ["snapshot", page => ({ ...page.pageInfo, snapshotId: "second" })],
  ["pagination", page => ({ ...page.pageInfo, hasMore: false, nextCursor: null })],
]) test(`a confirmation read with a changed ${name} imports nothing`, async () => {
  const f = fixture();
  const rows = [0, 1].map(n => ({ entry: { agent: { id: `other-${n}`, provider: PROVIDER, metadata: {},
    persistence: { provider: PROVIDER, sessionId: `other-${n}` } } } }));
  let heads = 0;
  f.paseo.agents.list = async ({ page: { cursor } }) => {
    const page = { entries: [rows[cursor ? 1 : 0].entry],
      pageInfo: { hasMore: !cursor, nextCursor: cursor ? null : "1", snapshotId: "first", totalCount: 2 } };
    return !cursor && ++heads > 1 ? { ...page, pageInfo: change(page) } : page;
  };
  await assert.rejects(f.threads.open({ channel, root }, f.paseo), /history changed/);
  assert.equal(heads, 2);
  assert.equal(f.imports.length, 0);
});

test("a resumed confirmation rejects a snapshot that changes on a later read", async () => {
  const f = largeHome(13001);
  const list = f.paseo.agents.list;
  let snapshot = "first";
  f.paseo.agents.list = async query => {
    const page = await list(query);
    return { ...page, pageInfo: { ...page.pageInfo, snapshotId: snapshot } };
  };
  const open = () => f.threads.open({ channel, root }, f.paseo);
  await assert.rejects(open(), /Retry to continue/);
  await assert.rejects(open(), /Confirmed/);
  snapshot = "second";
  await assert.rejects(open(), /history changed/);
  assert.equal(f.imports.length, 0);
});

for (const archived of [false, true]) test(`slow pages finish across deadlines and import once (archived=${archived})`, async t => {
  const f = largeHome(13001);
  if (archived) f.agents[500] = { id: "archive", provider: PROVIDER, cwd: home, archivedAt: "old",
    metadata: {}, persistence: { provider: PROVIDER, sessionId: root } };
  let clock = Date.now(), reads = 0, calls = 0;
  t.mock.method(Date, "now", () => clock);
  const list = f.paseo.agents.list;
  // About ten pages fit a deadline; one walk needs 66.
  f.paseo.agents.list = async query => { reads++; clock += 1_000; return list(query); };
  const opened = await retried(() => { calls++; return f.threads.open({ channel, root }, f.paseo); });
  assert.equal(opened.agentId, archived ? "archive" : "agent-1");
  assert.equal(f.imports.length, 1);
  assert.ok(calls > 10 && calls < 25, `${calls} calls`);
  assert.ok(reads < 180, `${reads} page reads`);
});
