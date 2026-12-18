// The hosted daemon's workspace create: fixed wording and the CLI calls. A
// plain module keeps it testable with node; relay text never reaches the client.

const HEX = /^[0-9a-f]{64}$/;

/** A workspace name the CLI accepts: 1 to 64 characters with a letter or digit, no controls. */
export function validWorkspaceName(name) {
  return [...name].length <= 64 && /[a-z0-9]/i.test(name) && !/[\u0000-\u001f\u007f-\u009f]/u.test(name);
}

/** The message for a refused or failed create, from the CLI's stderr. */
export function createFailure(stderr) {
  if (stderr.includes("does not include the channel-create permission"))
    return "Your owner's grant no longer lets this daemon create workspaces. Request approval instead, or choose Create channels and workspaces in Ghost Kitchen Setup on your personal host.";
  if (stderr.includes("no active delegation"))
    return "Your owner's grant to this daemon is not active. Run setup on your personal host to renew it.";
  if (stderr.includes("workspace slug already exists"))
    return "You already have a workspace with this name. Choose another name.";
  if (stderr.includes("requested channel already exists"))
    return "This request was already used for a different workspace. Close the form and start again.";
  if (stderr.includes("not one of the owner's agents"))
    return "One of the chosen agents is no longer one of your agents. Close the form, open it again to reload your agents, and choose again.";
  // An older relay refuses the agent list rather than enrolling every agent.
  if (stderr.includes("malformed delegated channel request"))
    return "Your Buzz relay cannot create a workspace with only the agents you choose yet, so nothing was created. Ask for approval on your personal host instead.";
  return "Buzz could not confirm the workspace. Retry: a retry returns the same workspace if it was created.";
}

/**
 * Whether the relay refused the create outright. Its refusals roll the whole
 * transaction back, so nothing was created and the choices may change. Any
 * other failure may have committed: only the same request may follow.
 */
export function definiteRefusal(stderr) {
  return /\b(restricted|invalid): /.test(stderr) || stderr.includes("malformed delegated channel request");
}

/**
 * The CLI arguments for an approval request carrying exactly `agents`;
 * `--agents` alone proposes none. `undefined` (a client from before agent
 * choice) sends the older request.
 */
export function requestArgs(owner, agents) {
  const base = ["paseo", "workspace-request", "send", "--owner=" + owner];
  if (agents === undefined) return base;
  return [...base, agents.length ? "--agents=" + agents.join(",") : "--agents"];
}

/** What the delegation read allows: direct create, and adding teammates. */
export function accessFrom(stdout) {
  try {
    const permissions = JSON.parse(stdout)?.permissions;
    const has = (name) => Array.isArray(permissions) && permissions.includes(name);
    return { create: has("channel-create"), members: has("channel-members") };
  } catch {
    return { create: false, members: false };
  }
}

const parse = (text) => { try { return JSON.parse(text); } catch { return undefined; } };
const byName = (a, b) => a.name.localeCompare(b.name) || a.pubkey.localeCompare(b.pubkey);
const label = (entry) => (typeof entry.name === "string" && entry.name.trim() ? entry.name.trim().slice(0, 256) : `${entry.pubkey.slice(0, 8)}…`);

/**
 * The owner's agents and, when `members` is true, the community's people.
 * `cli(args, timeoutMs)` runs `buzz` and resolves `{ code, stdout, stderr }`.
 */
export async function readTeam({ cli, owner, members }) {
  const [agentsRead, peopleRead] = await Promise.all([
    cli(["--format", "json", "paseo", "workspace", "owner-agents", "--owner=" + owner], 30_000),
    members ? cli(["--format", "json", "paseo", "channel-members", "show", "--owner=" + owner], 60_000) : null,
  ]);
  const team = { agents: [], agentsError: null, people: null, peopleError: null };
  const agents = agentsRead.code === 0 ? parse(agentsRead.stdout)?.agents : undefined;
  if (Array.isArray(agents)) {
    team.agents = [...new Map(agents.filter(agent => HEX.test(agent?.pubkey)).map(agent => [agent.pubkey, agent])).values()]
      .map((agent) => ({ pubkey: agent.pubkey, name: label(agent) })).sort(byName);
  } else {
    team.agentsError = "Your agents could not be loaded. Close the form and open it again to retry.";
  }
  if (team.agents.length > 128) {
    team.agents = [];
    team.agentsError = "More than 128 agents. Use the personal host to manage this team.";
  }
  if (peopleRead) {
    const snapshot = peopleRead.code === 0 ? parse(peopleRead.stdout) : undefined;
    if (Array.isArray(snapshot?.identities) && snapshot.community_known === true) {
      team.people = snapshot.identities
        .filter((entry) => entry?.class === "person" && entry.community === true && HEX.test(entry.pubkey) && entry.pubkey !== owner)
        .slice(0, 5000).map((entry) => ({ pubkey: entry.pubkey, name: label(entry) })).sort(byName);
    } else {
      team.people = [];
      team.peopleError = "The community's people could not be loaded, so teammates cannot be chosen now. Close the form and open it again to retry.";
    }
  }
  return team;
}

/** Fixed wording for a teammate add that did not complete, from its reason code. */
export function teammateFailure(reason) {
  switch (reason) {
    case "permission_missing":
      return "Your owner's grant does not include Manage channel members. Add them on your personal host in Ghost Kitchen Setup → People in channels.";
    case "no_delegation":
      return "Your owner's grant to this daemon is not active. Renew it on your personal host, then retry.";
    case "person_refuses_additions":
      return "Their own channel-add setting refuses additions by other people. Ask them to change it, then retry.";
    case "not_community_member":
      return "They are not a member of this Buzz community. Ask the relay operator to admit them, then retry.";
    default:
      return "Buzz could not confirm this teammate. Retry: a teammate already added stays added.";
  }
}

/**
 * Create the workspace with only the chosen agents, then add each teammate
 * through the owner's grant. Throws a fixed message when the create itself
 * is not confirmed; teammate failures come back one by one.
 */
export async function createTeamWorkspace({ cli, owner, input }) {
  const { name, request, createdAt, agents, teammates } = input;
  // The relay enrolls exactly this list; an empty one enrolls no agent.
  const selection = agents.length ? ["--agents=" + agents.join(",")] : ["--agents"];
  const created = await cli(
    ["--format", "json", "paseo", "workspace", "create-for-owner", "--owner=" + owner, "--request=" + request,
      "--created-at=" + createdAt, ...selection],
    60_000, name,
  );
  if (created.code !== 0) {
    if (definiteRefusal(created.stderr)) return { accepted: false, refused: createFailure(created.stderr) };
    throw new Error(createFailure(created.stderr));
  }
  const result = parse(created.stdout);
  const directory = result?.directory;
  if (typeof directory !== "string" || !directory) throw new Error("Buzz returned an unexpected result. Retry to confirm the workspace.");
  const joined = Array.isArray(result?.agents?.joined) ? result.agents.joined.filter((key) => agents.includes(key)) : null;

  const added = teammates.length ? await addTeammates({ cli, owner, channel: request, teammates }) : [];
  return { accepted: true, directory, joined, teammates: added };
}

/**
 * Add each teammate who is not in the channel yet. A teammate already in it,
 * with any role, keeps that role, so a retry never undoes a later promotion;
 * but their gateways may still be missing from an add that stopped midway, so
 * the role-preserving invite finishes them. People in channels confirms each
 * add by re-reading.
 */
export async function addTeammates({ cli, owner, channel, teammates }) {
  const shown = await cli(["--format", "json", "paseo", "channel-members", "show", "--owner=" + owner], 60_000);
  const snapshot = shown.code === 0 ? parse(shown.stdout) : undefined;
  const members = snapshot?.channels?.find?.((entry) => entry?.channel_id === channel)?.members;
  if (!Array.isArray(members)) {
    const reason = shown.stderr.includes("does not include Manage channel members") ? "permission_missing" : null;
    return teammates.map((pubkey) => ({ pubkey, ok: false, message: teammateFailure(reason) }));
  }
  const present = new Set(members.map((member) => member?.pubkey));
  const absent = teammates.filter((pubkey) => !present.has(pubkey));
  let results = [];
  let missing = null;
  if (absent.length) {
    const changes = absent.map((pubkey) => ({ channel_id: channel, pubkey, role: "member" }));
    const set = await cli(["--format", "json", "paseo", "channel-members", "set", "--owner=" + owner], 60_000,
      JSON.stringify({ changes }));
    results = parse(set.stdout)?.results ?? [];
    if (set.stderr.includes("does not include Manage channel members")) missing = "permission_missing";
  }
  // A person already in the channel: the invite keeps their role and adds
  // only the gateways still missing.
  const finished = new Map();
  for (const pubkey of teammates.filter((key) => present.has(key))) {
    const invite = await cli(["--format", "json", "paseo", "channel-members", "add", "--owner=" + owner,
      "--channel=" + channel, "--pubkey=" + pubkey], 60_000);
    const report = parse(invite.stdout);
    const reason = invite.stderr.includes("does not include Manage channel members") ? "permission_missing" : null;
    finished.set(pubkey, invite.code === 0 && report?.ok === true
      ? { pubkey, ok: true, message: null }
      : { pubkey, ok: false, message: teammateFailure(reason) });
  }
  return teammates.map((pubkey) => {
    if (finished.has(pubkey)) return finished.get(pubkey);
    const outcome = Array.isArray(results) ? results.find((entry) => entry?.pubkey === pubkey) : undefined;
    if (outcome?.ok === true) return { pubkey, ok: true, message: null };
    return { pubkey, ok: false, message: teammateFailure(outcome?.reason ?? missing) };
  });
}
