import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";

// The guide names buttons and states exactly as the plugin renders them.
const guide = (await readFile(new URL("../onboarding.md", import.meta.url), "utf8")).replace(/[ \t]*\n[ \t]*/g, " ");
const source = async (name) => readFile(new URL(`./client/${name}`, import.meta.url), "utf8");
const shared = await readFile(new URL("./shared/channel-agents.ts", import.meta.url), "utf8");

// A guide section: from its heading to the next heading of the same or a higher level.
const raw = await readFile(new URL("../onboarding.md", import.meta.url), "utf8");
const section = (heading) => {
  const level = heading.match(/^#+/)[0].length;
  const start = raw.indexOf(`${heading}\n`);
  assert.ok(start >= 0, `guide has ${heading}`);
  const rest = raw.slice(start + heading.length);
  const next = rest.search(new RegExp(`\\n#{1,${level}} `));
  return (next < 0 ? rest : rest.slice(0, next)).replace(/[ \t]*\n[ \t]*/g, " ");
};
const inOrder = (text, labels, where) => {
  let at = -1;
  for (const label of labels) {
    const found = text.indexOf(label, at + 1);
    assert.ok(found > at, `${where}: ${label} appears after the previous label`);
    at = found;
  }
};

test("guide labels for one agent in one channel exist in the plugin, and the single-agent path has no Review team", async () => {
  const agents = await source("channel-agents.tsx");
  for (const label of ["Shared with channel", "Not in channel", "In channel, private"]) {
    assert.ok(shared.includes(`label: "${label}"`), label);
    assert.ok(guide.includes(`**${label}**`), `guide names ${label}`);
  }
  assert.ok(agents.includes("Add an agent to ${"), "Add an agent to <channel>");
  assert.ok(agents.includes("Apply changes"));
  const single = section("### Channels, sharing and permissions");
  const one = single.slice(single.indexOf("**Add one agent to just one channel.**"), single.indexOf("**Model defaults and one agent"));
  assert.ok(one.length > 200, "found the single-agent steps");
  for (const phrase of ["**Add an agent to `<channel>`**", "**Apply changes**", "Members can still read an agent's messages", "no unrelated pending edits", "exactly one change", "**In channel, private**", "**Not in channel**"])
    assert.ok(one.includes(phrase), phrase);
  assert.doesNotMatch(one, /Review team|Agents joining/, "the single-agent steps never send the owner through Review team");
  inOrder(one, ["no unrelated pending edits", "**Add an agent to `<channel>`**", "**Shared with channel**", "**In channel, private**", "pending list", "**Apply changes**"], "single agent");
  assert.match(guide, /Shared with channel\*\*, so eligible teammates/);
});

test("guide describes Review team only as the whole-team path, matching what the plugin does", async () => {
  const agents = await source("channel-agents.tsx");
  assert.ok(agents.includes('actionLabel="Review team"'));
  assert.ok(agents.includes("!pending.length"), "Review team disappears once anything is pending");
  const team = section("### Add a whole team to one channel");
  for (const phrase of ["**Agents joining (N)**", "**Review team**", "does not count pending joins", "disappears", "**In channel, private**", "Members already in the channel are not changed"])
    assert.ok(team.includes(phrase), phrase);
});

test("guide level and model-default path matches the rendered labels", async () => {
  const routing = await source("automatic-routing.tsx");
  const policy = await source("model-policy.tsx");
  assert.ok(routing.includes("Routing & personas"));
  assert.ok(routing.includes("`Edit ${name}`"));
  assert.ok(routing.includes("`Level for ${name}`"));
  assert.ok(routing.includes("`Save level for ${name}`"));
  assert.ok(routing.includes('"Edit model defaults"'));
  assert.ok(policy.includes('actionLabel="Save model defaults"'));
  const flat = guide;
  assert.ok(flat.includes("**Routing & personas → Edit model defaults → Save model defaults**"));
  assert.ok(flat.includes("**Routing & personas → Edit `<name>` → Level for `<name>` → Save level for `<name>`**"));
  assert.match(flat, /\*\*Remote agent settings → Save settings\*\* does not change a routed agent’s level/);
});

test("first enrollment follows the displayed status path through a hosted reply", async () => {
  const setup = await source("setup.tsx");
  const steps = await source("first-chat.ts");
  const invited = await source("invited-team.tsx");
  const agentsView = await source("agents.tsx");
  let flow = guide.slice(guide.indexOf("### First enrollment"));
  for (const label of ["Run setup", "Show pairing QR code", "Copy pairing link", "Ghost Kitchen status", "Refresh Ghost Kitchen access and channels",
    "Open channels and agents", "Deploy starter team", "Check invitations", "Approve team",
    "Open maintenance", "Refresh Ghost Kitchen access and channels", "Your agents", "Import custom team", "Prepare a workspace", "Prepare workspace",
    "Ready: open your workspace to start a chat.", "Workspaces", "Open"]) {
    assert.ok(setup.includes(label) || steps.includes(label) || invited.includes(label) || agentsView.includes(label), label);
    const next = flow.indexOf("**" + label + "**");
    assert.ok(next >= 0, label);
    flow = flow.slice(next + label.length + 4);
  }
  assert.match(flow, /Reopen the thread and confirm the agent’s reply/);
  assert.match(flow, /proves labels and order, not delivery/);
});

test("hosted workspace creation counts selected agents before creation", () => {
  const workspace = section("### Shared workspace");
  inOrder(workspace, ["**Agents joining** counts the agents selected to join", "**Advanced**", "**Exclude all**", "count is zero"], "hosted selection");
});
