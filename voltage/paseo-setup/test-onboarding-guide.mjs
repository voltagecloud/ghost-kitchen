import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";

// The guide names buttons and states exactly as the plugin renders them.
const guide = (await readFile(new URL("../onboarding.md", import.meta.url), "utf8")).replace(/[ \t]*\n[ \t]*/g, " ");
const source = async (name) => readFile(new URL(`./client/${name}`, import.meta.url), "utf8");
const shared = await readFile(new URL("./shared/channel-agents.ts", import.meta.url), "utf8");

test("guide labels for one agent in one channel exist in the plugin", async () => {
  const agents = await source("channel-agents.tsx");
  for (const label of ["Shared with channel", "Not in channel", "In channel, private"]) {
    assert.ok(shared.includes(`label: "${label}"`), label);
    assert.ok(guide.includes(`**${label}**`), `guide names ${label}`);
  }
  assert.ok(agents.includes("Add an agent to ${"), "Add an agent to <channel>");
  assert.ok(agents.includes('actionLabel="Review team"'));
  assert.ok(agents.includes("Apply changes"));
  for (const phrase of ["**Add an agent to `<channel>`**", "**Review team**", "**Apply changes**", "Members can still read an agent's messages"]) {
    assert.ok(guide.includes(phrase), phrase);
  }
  assert.match(guide, /Shared with channel\*\*, so eligible teammates/);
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
