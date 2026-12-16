# Starter agents

Use the seven roles as a team or keep just the ones you need. For a developer with the handle `ada`, the roster looks like this.

| Mention | When to use it | Effort |
| --- | --- | --- |
| `@ada-manager` | Split a request into tasks, assign owners, and track handoffs. | Medium |
| `@ada-builder` | Implement and test a change on a branch. | Medium |
| `@ada-parallel-builder` | Give a second builder a separate task and branch. | Medium |
| `@ada-quality` | Check correctness, tests, and maintainability. | High |
| `@ada-security` | Check access controls, sensitive data handling, and input validation. | High |
| `@ada-reviewer` | Inspect a PR and post the independent review comment. | Medium |
| `@ada-second-opinion` | Investigate a disputed finding or assess a risky change independently. | High |

Start with the [onboarding guide](../onboarding.md#5-add-your-agents). Ghost Kitchen Setup bundles the team and lets you select Codex or Claude. To customize the [snapshot](../paseo-setup/shared/starter.team.json), edit a local copy **before the first import**.
Remove unwanted members or change their descriptions and prompts. The snapshot uses Codex with GPT-6.2 Sol for all seven roles.
If you select Claude in Ghost Kitchen Setup, all seven roles use Claude Opus 5.5.
When editing the snapshot by hand, set both `definition.runtime` and `definition.model` to match your harness.
The CLI's `--model` option overrides the model for every imported member.

The CLI prefixes the team and member names. It keeps prompt text verbatim.
Before delegating between agents, the owner shares the intended recipients in the channel, including the coordinator if it receives results.
An agent uses the roster's hex key with `buzz agents handoff` and supplies the incoming task event ID.
See [Enable an agent](../../docs/shared-channel-agents.md#enable-an-agent) for membership and sharing commands.
A retry uses the original handle, owner key, relay, and local import journal. A different handle creates a separate team.
Import skips agents it already deployed, so editing a snapshot does not update a running team.
