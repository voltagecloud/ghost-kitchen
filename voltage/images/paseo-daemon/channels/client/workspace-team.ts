// What a new workspace's review and result say, kept apart from the form so
// the wording is testable without rendering.

export type Named = { pubkey: string; name: string };

/** Exactly who joins a new workspace, and which of the owner's agents do not. */
export function reviewSummary({ agents, chosenAgents, chosenTeammates, nameOf }: {
  agents: readonly Named[];
  chosenAgents: readonly string[];
  chosenTeammates: readonly string[];
  nameOf: (pubkey: string) => string;
}) {
  return {
    joining: [
      "You, as the channel owner",
      "This hosted daemon, as a member",
      ...chosenAgents.map((pubkey) => `${nameOf(pubkey)}, your agent`),
      ...chosenTeammates.map((pubkey) => `${nameOf(pubkey)}, teammate`),
    ],
    left: agents.filter(({ pubkey }) => !chosenAgents.includes(pubkey)).map(({ name }) => name),
  };
}

type Created = {
  joined: readonly string[] | null;
  teammates: readonly { pubkey: string; ok: boolean; message: string | null }[];
};

/**
 * Who joined, and each step that did not complete. `retry` is true when
 * resending the same request can still finish something.
 */
export function createSummary({ created, agents, nameOf }: {
  created: Created;
  agents: readonly string[];
  nameOf: (pubkey: string) => string;
}) {
  const problems: { key: string; label: string; message: string }[] = [];
  const joined = ["You, as the channel owner", "This hosted daemon, as a member"];
  let retry = false;
  if (created.joined === null && agents.length) {
    retry = true;
    problems.push({
      key: "agents",
      label: "Agents not confirmed",
      message: `Buzz could not read the channel's members, so it is not known whether ${agents.map(nameOf).join(", ")} joined. Retry to check.`,
    });
  }
  for (const pubkey of agents) {
    if (created.joined === null) continue;
    if (created.joined.includes(pubkey)) joined.push(`${nameOf(pubkey)}, your agent`);
    else problems.push({
      key: `agent:${pubkey}`,
      label: `${nameOf(pubkey)} did not join`,
      message: "Buzz skipped this agent: it is archived or deactivated, or its settings refuse additions. Add it later in Agents in channels on your personal host.",
    });
  }
  for (const teammate of created.teammates) {
    if (teammate.ok) joined.push(`${nameOf(teammate.pubkey)}, teammate`);
    else {
      retry = true;
      problems.push({ key: `person:${teammate.pubkey}`, label: `${nameOf(teammate.pubkey)} was not added`, message: teammate.message ?? "Not confirmed. Retry." });
    }
  }
  return { joined, problems, retry, complete: problems.length === 0 };
}
