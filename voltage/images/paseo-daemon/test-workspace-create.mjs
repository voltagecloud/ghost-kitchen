// The hosted daemon's team workspace create, with a fake `buzz` CLI: the
// exact commands it runs, what it reports, and its fixed wording.
import assert from "node:assert/strict";
import { test } from "node:test";
import { accessFrom, addTeammates, createFailure, createTeamWorkspace, definiteRefusal, readTeam, requestArgs, teammateFailure } from "./channels/server/workspace-create.mjs";

const hex = (n) => n.toString(16).padStart(64, "0");
const owner = hex(1);
const [frigg, tyr, graham, stephen] = [hex(2), hex(3), hex(4), hex(5)];
const request = "11111111-1111-4111-8111-000000000001";

/** `channel-members show` output where `channel` has `members` (pubkey to role). */
const shown = (members) => ({ stdout: JSON.stringify({ channels: [{ channel_id: request,
  members: Object.entries(members).map(([pubkey, role]) => ({ pubkey, role })) }] }) });

/** A fake CLI: `reply(args, input)` returns the result; every call is recorded. */
function fake(reply) {
  const calls = [];
  const cli = async (args, timeout, input) => {
    calls.push({ args, input });
    return { code: 0, stdout: "", stderr: "", ...(await reply(args, input)) };
  };
  return { cli, calls };
}

test("access reads the delegation's create and member permissions, and fails closed", () => {
  assert.deepEqual(accessFrom(JSON.stringify({ permissions: ["channel-create"] })), { create: true, members: false });
  assert.deepEqual(accessFrom(JSON.stringify({ permissions: ["channel-create", "channel-members"] })), { create: true, members: true });
  assert.deepEqual(accessFrom("not json"), { create: false, members: false });
  assert.deepEqual(accessFrom(JSON.stringify({ permissions: "channel-create" })), { create: false, members: false });
});

test("the team read lists the owner's agents and, with Manage channel members, only community people", async () => {
  const { cli, calls } = fake((args) => args.includes("owner-agents")
    ? { stdout: JSON.stringify({ agents: [{ pubkey: tyr, name: "Tyr" }, { pubkey: frigg, name: "Frigg" }, { pubkey: "bad", name: "x" }] }) }
    : { stdout: JSON.stringify({ community_known: true, identities: [
      { pubkey: owner, class: "person", community: true },
      { pubkey: graham, class: "person", community: true, name: "Graham" },
      { pubkey: stephen, class: "person" },
      { pubkey: frigg, class: "own_agent", community: true },
      { pubkey: hex(9), class: "gateway", community: true },
    ] }) });
  const team = await readTeam({ cli, owner, members: true });
  assert.deepEqual(team.agents, [{ pubkey: frigg, name: "Frigg" }, { pubkey: tyr, name: "Tyr" }]);
  assert.deepEqual(team.people, [{ pubkey: graham, name: "Graham" }], "never the owner, an agent, a gateway or a non-member");
  assert.deepEqual(calls.map(({ args }) => args), [
    ["--format", "json", "paseo", "workspace", "owner-agents", "--owner=" + owner],
    ["--format", "json", "paseo", "channel-members", "show", "--owner=" + owner],
  ]);

  // Without the permission nobody is listed and the roster read never runs.
  const solo = fake(() => ({ stdout: JSON.stringify({ agents: [] }) }));
  assert.deepEqual(await readTeam({ cli: solo.cli, owner, members: false }), { agents: [], agentsError: null, people: null, peopleError: null });
  assert.equal(solo.calls.length, 1);

  // A failed read is an error, never an empty list.
  const failed = fake(() => ({ code: 2, stderr: "SECRET relay text" }));
  const broken = await readTeam({ cli: failed.cli, owner, members: true });
  assert.match(broken.agentsError, /could not be loaded/);
  assert.match(broken.peopleError, /could not be loaded/);
  assert.doesNotMatch(JSON.stringify(broken), /SECRET/);
});

test("a create sends exactly the chosen agents, then adds each teammate through the grant", async () => {
  const { cli, calls } = fake((args) => args.includes("create-for-owner")
    ? { stdout: JSON.stringify({ accepted: true, directory: "launch", agents: { joined: [frigg], not_joined: [] } }) }
    : args.includes("show") ? shown({ [owner]: "owner" })
      : { stdout: JSON.stringify({ results: [{ pubkey: graham, ok: true }] }) });
  const result = await createTeamWorkspace({ cli, owner, input: {
    name: "Launch", request, createdAt: 1_700_000_000, agents: [frigg], teammates: [graham],
  } });
  assert.deepEqual(result, { accepted: true, directory: "launch", joined: [frigg], teammates: [{ pubkey: graham, ok: true, message: null }] });
  assert.deepEqual(calls[0], {
    args: ["--format", "json", "paseo", "workspace", "create-for-owner", "--owner=" + owner, "--request=" + request,
      "--created-at=1700000000", "--agents=" + frigg],
    input: "Launch",
  });
  assert.deepEqual(calls[1].args, ["--format", "json", "paseo", "channel-members", "show", "--owner=" + owner]);
  assert.deepEqual(calls[2].args, ["--format", "json", "paseo", "channel-members", "set", "--owner=" + owner]);
  assert.deepEqual(JSON.parse(calls[2].input), { changes: [{ channel_id: request, pubkey: graham, role: "member" }] });
});

test("a solo create selects no agent explicitly and runs no member change", async () => {
  const { cli, calls } = fake(() => ({ stdout: JSON.stringify({ accepted: true, directory: "solo", agents: { joined: [], not_joined: [] } }) }));
  const result = await createTeamWorkspace({ cli, owner, input: { name: "Solo", request, createdAt: 1, agents: [], teammates: [] } });
  assert.equal(calls.length, 1);
  assert.equal(calls[0].args.at(-1), "--agents", "an empty list, never the older enroll-everyone request");
  assert.deepEqual(result.teammates, []);
});

test("partial failures come back per teammate, and a refused create throws fixed wording", async () => {
  const partial = fake((args) => args.includes("create-for-owner")
    ? { stdout: JSON.stringify({ accepted: true, directory: "launch", agents: null }) }
    : args.includes("show") ? shown({ [owner]: "owner" })
    : { code: 4, stderr: "some channel member changes did not complete", stdout: JSON.stringify({ results: [
      { pubkey: graham, ok: false, reason: "person_refuses_additions" },
      { pubkey: stephen, ok: true },
    ] }) });
  const result = await createTeamWorkspace({ cli: partial.cli, owner, input: {
    name: "Launch", request, createdAt: 1, agents: [frigg], teammates: [graham, stephen],
  } });
  assert.equal(result.joined, null, "an unreadable roster is unknown, never 'not joined'");
  assert.deepEqual(result.teammates.map(({ ok }) => ok), [false, true]);
  assert.match(result.teammates[0].message, /channel-add setting refuses/);

  const noGrant = fake((args) => args.includes("create-for-owner")
    ? { stdout: JSON.stringify({ accepted: true, directory: "launch", agents: { joined: [], not_joined: [] } }) }
    : { code: 3, stderr: "error: the owner's grant does not include Manage channel members" });
  // (show is refused the same way, so no set runs)
  const refused = await createTeamWorkspace({ cli: noGrant.cli, owner, input: { name: "Launch", request, createdAt: 1, agents: [], teammates: [graham] } });
  assert.match(refused.teammates[0].message, /People in channels/);

  // A relay refusal rolled everything back: the choices may change.
  const refused2 = fake(() => ({ code: 2, stderr: "restricted: a selected agent is not one of the owner's agents" }));
  const outcome = await createTeamWorkspace({ cli: refused2.cli, owner, input: { name: "Launch", request, createdAt: 1, agents: [frigg], teammates: [graham] } });
  assert.equal(outcome.accepted, false);
  assert.match(outcome.refused, /no longer one of your agents/);
  assert.equal(refused2.calls.length, 1, "no teammate is added to a workspace that was not created");
  // Anything else may have committed: it throws, and only the same request may follow.
  const lost = fake(() => ({ code: 2, stderr: "error: connection reset" }));
  await assert.rejects(createTeamWorkspace({ cli: lost.cli, owner, input: { name: "Launch", request, createdAt: 1, agents: [], teammates: [] } }),
    /a retry returns the same workspace/);
});

test("a retry never changes a teammate already in the channel, whatever their role", async () => {
  const { cli, calls } = fake((args) => args.includes("create-for-owner")
    ? { stdout: JSON.stringify({ accepted: true, directory: "launch", agents: { joined: [], not_joined: [] } }) }
    : args.includes("show") ? shown({ [owner]: "owner", [graham]: "admin" })
      : args.includes("add") ? { stdout: JSON.stringify({ ok: true }) }
      : { stdout: JSON.stringify({ results: [{ pubkey: stephen, ok: true }] }) });
  const result = await createTeamWorkspace({ cli, owner, input: { name: "Launch", request, createdAt: 1, agents: [], teammates: [graham, stephen] } });
  assert.deepEqual(result.teammates.map(({ ok }) => ok), [true, true]);
  const set = calls.find(({ args }) => args.includes("set"));
  assert.deepEqual(JSON.parse(set.input).changes.map(({ pubkey }) => pubkey), [stephen], "the promoted admin is never set back to member");
  assert.equal(definiteRefusal("error: restricted: the requested workspace slug already exists"), true);
  assert.equal(definiteRefusal("error: relay unavailable; retry"), false);
});

test("a teammate already in the channel still gets the role-preserving invite for their gateways", async () => {
  // The first attempt added the person, then stopped before their gateways.
  const stopped = fake((args) => args.includes("show") ? shown({ [owner]: "owner", [graham]: "member" })
    : { code: 4, stdout: JSON.stringify({ ok: false }), stderr: "the invite did not complete; see the report" });
  const failed = await addTeammates({ cli: stopped.cli, owner, channel: request, teammates: [graham] });
  assert.equal(failed[0].ok, false, "a roster hit alone is not success");
  const invite = stopped.calls.find(({ args }) => args.includes("add"));
  assert.deepEqual(invite.args, ["--format", "json", "paseo", "channel-members", "add", "--owner=" + owner,
    "--channel=" + request, "--pubkey=" + graham]);
  assert.ok(!stopped.calls.some(({ args }) => args.includes("set")), "no role is set for a person already there");

  const finishes = fake((args) => args.includes("show") ? shown({ [owner]: "owner", [graham]: "member" }) : { stdout: JSON.stringify({ ok: true }) });
  const done = await addTeammates({ cli: finishes.cli, owner, channel: request, teammates: [graham] });
  assert.deepEqual(done, [{ pubkey: graham, ok: true, message: null }]);
});

test("fixed wording never shows relay text", () => {
  for (const [stderr, expected] of [
    ["restricted: a selected agent is not one of the owner's agents", /reload your agents/],
    ["invalid: malformed delegated channel request", /cannot create a workspace with only the agents you choose yet, so nothing was created/],
  ]) {
    assert.match(createFailure(stderr), expected);
    assert.doesNotMatch(createFailure(stderr), /restricted|invalid:/);
  }
  for (const reason of ["permission_missing", "no_delegation", "not_community_member", "unknown", undefined]) {
    assert.ok(teammateFailure(reason).length > 20);
  }
});

test("an approval request carries exactly the chosen agents, and an empty choice explicitly", () => {
  assert.deepEqual(requestArgs(owner, [frigg]), ["paseo", "workspace-request", "send", "--owner=" + owner, "--agents=" + frigg]);
  assert.deepEqual(requestArgs(owner, [frigg, tyr]).at(-1), `--agents=${frigg},${tyr}`);
  assert.equal(requestArgs(owner, []).at(-1), "--agents", "never the older request that names no agents");
  assert.deepEqual(requestArgs(owner, undefined), ["paseo", "workspace-request", "send", "--owner=" + owner],
    "a client from before agent choice keeps the older request");
});

test("discovery deduplicates owned and invited channels and rejects failed reads", async () => {
  const { discover } = await import("./channels/server/discovery.mjs");
  const channel = "11111111-1111-4111-8111-111111111111";
  const owned = { channel, name: "Studio", directory: "studio" };
  const invite = { channel, name: "Studio", directory: "@" + channel, can_post: true };
  const read = data => discover(async () => ({ code: 0, stdout: JSON.stringify(data) }), "/test");
  assert.deepEqual(await read({ workspaces: [owned], shared: [invite, invite] }),
    [{ ...owned, guest: false, directory: "/test/workspaces/studio" }]);
  const second = { ...owned, directory: "studio-two" };
  const both = await read({ workspaces: [owned, second, owned], shared: [invite] });
  assert.deepEqual(both.map(row => row.directory), ["/test/workspaces/studio", "/test/workspaces/studio-two"]);
  await assert.rejects(read({ workspaces: [] }));
  await assert.rejects(read({ workspaces: [], shared: [{ ...invite, directory: ".." }] }));
  await assert.rejects(discover(async () => ({ code: 1 }), "/test"));
});

test("opening checks the configured owner's current role and refuses a missing or malformed role", async () => {
  const { viewerRole } = await import("./channels/server/discovery.mjs");
  const channel = "11111111-1111-4111-8111-111111111111";
  const read = (role, code = 0) => viewerRole(async args => {
    assert.deepEqual(args, ["--format", "json", "paseo", "workspace", "viewer-role",
      "--owner=" + owner, "--channel=" + channel]);
    return { code, stdout: JSON.stringify({ role }) };
  }, owner, channel);
  assert.deepEqual(await read("guest"), { role: "guest" });
  for (const role of [null, undefined, "obsolete"]) assert.deepEqual(await read(role), { role: null });
  await assert.rejects(read("member", 1));
});

test("discovery, thread bindings and activity share an in-flight list only", async () => {
  const { createActivity, createWorkspaceList } = await import("./channels/server/activity.mjs");
  const { createThreads } = await import("./channels/server/threads.mjs");
  const { discover } = await import("./channels/server/discovery.mjs");
  let calls = 0;
  const workspaceList = createWorkspaceList(owner, async (command, args) => {
    assert.equal(command, "buzz");
    assert.deepEqual(args, ["paseo", "workspace", "list", "--owner", owner, "--with-shared"]);
    calls++;
    if (calls === 2) throw new Error("relay unavailable");
    return { code: 0, stdout: JSON.stringify({ workspaces: [], shared: [] }) };
  });
  const threads = createThreads({ owner, workspaceList });
  const feed = createActivity({ owner, workspaceList, exec: async () => ({ code: 0, stdout: "[]" }) });
  try {
    const [rows, bound] = await Promise.all([discover(workspaceList, "/test"), threads.bound(), feed.refresh()]);
    assert.deepEqual(rows, []);
    assert.deepEqual(bound, []);
    assert.equal(feed.current().status, "live");
    assert.equal(calls, 1);
    await Promise.all([assert.rejects(threads.bound(), /relay unavailable/),
      assert.rejects(discover(workspaceList, "/test"), /relay unavailable/)]);
    assert.equal(calls, 2);
    assert.deepEqual(await threads.bound(), []);
    assert.equal(calls, 3);
  } finally {
    threads.close();
    await feed.close();
  }
});
