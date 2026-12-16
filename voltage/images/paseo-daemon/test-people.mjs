// The People panel's roster model and server calls, with a fake `buzz` CLI.
import assert from "node:assert/strict";
import { test } from "node:test";
import { changeResult, peopleView, reasonText } from "./channels/shared/people.mjs";
import { createPeople } from "./channels/server/people.mjs";

const hex = (n) => n.toString(16).padStart(64, "0");
const [me, ana, bo, cy, gw, orphan, sleeper] = [hex(1), hex(2), hex(3), hex(4), hex(5), hex(6), hex(7)];
const channel = "11111111-1111-4111-8111-000000000001";
const identity = (pubkey, extra) => ({ pubkey, class: "person", ...extra });
const shown = (role, members, extra = {}, identities = []) => ({
  owner: me, acting_as: "gateway", community_known: true,
  channels: [{ channel_id: channel, name: "launch", private: true, archived: false, role, members }],
  identities: [identity(me, { class: "owner", name: "Me" }), identity(ana, { name: "Ana" }), identity(bo, { name: "Bo" }), identity(cy, { name: "Cy", community: true }), ...identities],
  warnings: [], ...extra,
});

test("the roster lists people by role, gateways under their person, and flags orphans and restricted gateways", () => {
  const snapshot = shown("admin", [
    { pubkey: me, role: "owner" }, { pubkey: ana, role: "member" }, { pubkey: bo, role: "guest" },
    { pubkey: gw, role: "member" }, { pubkey: orphan, role: "member" }, { pubkey: sleeper, role: "member" },
  ], {}, [
    { pubkey: gw, class: "gateway", owner: ana, live: true, bound: true },
    { pubkey: orphan, class: "gateway", owner: cy, live: false, bound: false },
    { pubkey: sleeper, class: "own_gateway", owner: bo, live: true, bound: true },
  ]);
  const view = peopleView(snapshot, channel);
  assert.deepEqual(view.people.map((p) => [p.name, p.role, p.editable]), [["Me", "owner", false], ["Ana", "member", true], ["Bo", "guest", true]]);
  assert.deepEqual(view.people[1].gateways.map((g) => [g.pubkey, g.flag]), [[gw, null]]);
  assert.deepEqual(view.people[2].gateways.map((g) => g.flag), ["person_restricted"]);
  assert.deepEqual(view.strays.map((g) => [g.pubkey, g.flag]), [[orphan, "person_gone"]]);
  assert.deepEqual(view.community, [{ pubkey: cy, name: "Cy" }]);
  assert.equal(view.canGuest, false, "a delegated gateway has no guest path");
});

test("edit rights follow the acting role and the channel's state; the owner key may assign guests", () => {
  const members = [{ pubkey: me, role: "owner" }, { pubkey: ana, role: "member" }];
  for (const [role, canEdit] of [["owner", true], ["admin", true], ["member", false], ["guest", false]]) {
    assert.equal(peopleView(shown(role, members), channel).canEdit, canEdit, role);
    assert.equal(peopleView(shown(role, members), channel).people.some((p) => p.editable), canEdit, role);
  }
  const archived = shown("owner", members);
  archived.channels[0].archived = true;
  assert.equal(peopleView(archived, channel).canEdit, false);
  assert.equal(peopleView(shown("owner", members, { acting_as: "owner", guest_assignment: true }), channel).canGuest, true);
  // Without the relay enforcing the owner's role on gateway posts, no guest.
  assert.equal(peopleView(shown("owner", members, { acting_as: "owner" }), channel).canGuest, false);
  assert.equal(peopleView(shown("owner", members, { acting_as: "owner", guest_assignment: false }), channel).canGuest, false);
  assert.equal(peopleView(shown("owner", members), "22222222-2222-4222-8222-000000000002"), null);
});

test("every reason has fixed wording and unknown codes never leak relay text", () => {
  assert.equal(reasonText("guest_from_setup"), "Assign guests from Ghost Kitchen Setup");
  assert.match(reasonText("own_key"), /yourself/);
  assert.match(reasonText("owner_role"), /Ownership/);
  assert.equal(reasonText("something the relay said"), "Buzz could not apply this change.");
  const result = changeResult({ pubkey: ana, ok: false, reason: "last_owner", detail: "relay text", gateways: [{ pubkey: gw, status: "unconfirmed", ok: false }, { pubkey: bo, status: "removed", ok: true }] });
  assert.deepEqual([result.reason, result.message, result.gateways.map((g) => g.pubkey)], ["last_owner", reasonText("last_owner"), [gw]]);
});

function fake(reply) {
  const calls = [];
  return { calls, cli: async (args, timeout, input) => { calls.push({ args, input }); return { code: 0, stdout: "", stderr: "", ...(await reply(args, input)) }; } };
}

test("read shows the CLI's roster, and falls back to a read-only member list", async () => {
  const members = [{ pubkey: me, role: "owner" }, { pubkey: ana, role: "member" }];
  const ok = fake(() => ({ stdout: JSON.stringify(shown("owner", members)) }));
  const people = createPeople({ cli: ok.cli, owner: me, members: async () => { throw new Error("unused"); } });
  assert.equal((await people.read({ channel })).canEdit, true);
  assert.deepEqual(ok.calls[0].args, ["--format", "json", "paseo", "channel-members", "show", "--owner=" + me]);
  // A guest is not in the owner's postable channels: the plain list, read only.
  const none = fake(() => ({ stdout: JSON.stringify({ channels: [] }) }));
  const reader = createPeople({ cli: none.cli, owner: me, members: async () => ({ members: [{ pubkey: ana, name: "Ana", role: "member" }] }) });
  const list = await reader.read({ channel });
  assert.equal(list.canEdit, false);
  assert.deepEqual(list.people.map((p) => [p.name, p.editable]), [["Ana", false]]);
});

test("apply sends the stdin changes API and reports each reason; a change to yourself never leaves the daemon", async () => {
  const f = fake(() => ({ stdout: JSON.stringify({ results: [
    { pubkey: ana, ok: true, reason: null, gateways: [] },
    { pubkey: bo, ok: false, reason: "demote_first", gateways: [] },
  ] }) }));
  const people = createPeople({ cli: f.cli, owner: me, members: async () => ({ members: [] }) });
  const { results } = await people.apply({ channel, changes: [{ pubkey: ana, role: "admin" }, { pubkey: bo, role: "absent" }] });
  assert.deepEqual(f.calls[0].args, ["--format", "json", "paseo", "channel-members", "set", "--owner=" + me]);
  assert.deepEqual(JSON.parse(f.calls[0].input), { changes: [{ channel_id: channel, pubkey: ana, role: "admin" }, { channel_id: channel, pubkey: bo, role: "absent" }] });
  assert.deepEqual(results.map((r) => [r.ok, r.reason]), [[true, null], [false, "demote_first"]]);
  const self = await people.apply({ channel, changes: [{ pubkey: me, role: "absent" }] });
  assert.equal(self.results[0].reason, "own_key");
  assert.equal(f.calls.length, 1, "the self change was not sent");
  const down = createPeople({ cli: fake(() => ({ code: 1, stderr: "grant does not include" })).cli, owner: me, members: async () => ({ members: [] }) });
  assert.equal((await down.apply({ channel, changes: [{ pubkey: ana, role: "member" }] })).results[0].reason, "permission_missing");
});
