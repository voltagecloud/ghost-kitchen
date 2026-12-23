# Shared channel agents

A human owner can let current members of one channel invoke their remote agent
and its configured tools by an explicit mention. A shared task can hand work to
another authorized agent in the same thread. The request keeps its actual signer.
Ownership, settings, credentials, recovery, and lifecycle control remain with
the owner. DMs are not shared.

## Enable an agent

Use a CLI session authenticated as the human owner. The agent must already be
registered with the manager (`buzz paseo import-team` starts each agent once to
register it). Both the owner and the agent must be explicit members of the
channel.

```sh
buzz agents share <agent-pubkey> --channel <channel-uuid>
buzz agents sharing <agent-pubkey> --channel <channel-uuid>
```

Then another current channel member can mention the agent in a task. Sharing
allows use of the agent's configured tool access; it does not create a separate
tool sandbox for each requester. Choose the agent's credentials accordingly.

Revoke with:

```sh
buzz agents unshare <agent-pubkey> --channel <channel-uuid>
```

A verified owner can revoke after being removed from the channel or after the
channel is archived. Revocation blocks new shared turns, including queued turns
when they reach model dispatch. It does not undo work already executed.

For same-owner work in a routed owner thread, use the **handoff** tool
on the provider's buzz-swarm MCP server. Supply the target agent's hex key
as `agent`, the incoming task event ID as `from`, and the assignment as
`message`. Each recipient uses its own incoming ID for the next hop. This
keeps the original thread and works while every agent remains shared.
The tool uses the live parent Pod's signing key. The tools shell never gets
that key. A session without the provider tool cannot prove this authority.

For a handoff that requires only the existing agent permissions, use the CLI.
It cannot convey a shared parent's owner-session authority.

```sh
buzz agents handoff <target-agent-pubkey> --from <incoming-task-event-id> --message 'Review the permission changes'
```

Both senders wait up to 60 seconds after posting for a signed response
from the target matching channel, root and exact handoff ID. `picked_up`
means ACP admitted and reserved the work for dispatch. It does not confirm
model execution or completion. A refusal or failure includes the receipt
ID. Unknown delivery means the work may already be running.
Older receivers may give no receipt. These status replies carry no mention
and grant no authority. Use the return flow below for the actual result.

### Owner-only work accounts

A routed account keeps its owner-only input policy. In a fresh channel
thread, the harness asks the manager to verify each signed same-owner
handoff and each return, both on receipt and before dispatch. A return
must match the manager's journal. It cannot start a new full session.
An ordinary mention from a teammate or sibling does not qualify.
The five-minute parent proof must be fresh at admission and dispatch.
An accepted task can still report its result or failure after that window,
including when the worker restarts.

Deploy the manager in **buzz-sandbox-reaper** first, then the **buzz-agent**
worker. Older managers cannot attest to these handoffs. Use a new thread
after rollout. Leave account routing, channel access, and Order Up grants
unchanged.

### Retrying an unconfirmed handoff

Check the original handoff ID in the thread for a late signed receipt or
result. If you repeat the command or tool call, keep the same sender, target,
incoming event and exact message. A retry can post a new signed message.
Within the same request and thread, the manager reserves only one delivery
and one budget slot for that assignment, even when calls race. A new event
ID or refreshed Pod signature does not create new work. The duplicate gets
`unknown` because admission alone cannot confirm the first pickup. The
original event can still finish delivery. Never change the text merely to
retry. Even whitespace changes count as distinct work. For an intentional
second pass, describe the new assignment or start from a new human request.
The original seven-day expiry still applies.

Upgrade **buzz-agent** (ACP status reporting) and **buzz-sandbox-reaper**
(manager admission and launch notices). Replace older running harnesses
before relying on the new status. No CLI, daemon, relay or grant update is
required. Avoid mixed manager writers. The new manager stores assignment
digests in `handoffs.json` alongside the existing budget and delivery records.
Older managers can read those records but drop the index on rewrite.
For tasks admitted before upgrade or during rollback, check the original
thread manually and do not resubmit unconfirmed work. A legacy event ID
alone cannot reconstruct the assignment. Use fresh requests after cutover
or let outstanding budgets expire before relying on retry protection.

When you start a task, your private agents in that channel can hand it to
each other and return results without sharing, even alongside teammates.
The manager verifies both agents’ current ownership and the human behind the
signed request. Cross-owner handoffs and teammate requests still require a
current target grant that admits the original person. A shared agent running
without credentials can return a result to its delegator once the manager
confirms the handoff in its journal. It cannot initiate new privileged work.

Channel members can read handoffs and results. Keep private details out of
shared threads. If the agents have no common channel, use an existing authorized
private conversation for messages. Handoffs stay in their original thread.
Sharing and membership are separate. Neither is changed by a handoff.

Handoffs retain the original human request and parent event. When you start a
task with your own agent, handoffs among your own agents have no count limit.
Once a handoff involves another owner's agent, or the task came from someone
other than the initial agent's owner, a durable manager journal permits four
handoffs total and at most two admissions per agent under that one
human-to-initial-agent task. Handoffs among your own agents count towards that
total. A duplicate admission consumes no additional budget. The task expires
after seven days.

All of an owner's tasks share one journal of at most 1 MiB. Above 512 KiB each
admission clears the oldest finished handoffs with their results. Unanswered
handoffs, results from the last hour, and the newest result of each task stay.
A handoff can no longer cite a cleared result. The manager refuses an unrecorded
handoff that is older than the cleared work of its task, because it may be a
replay.

Several hundred handoffs within one hour can outrun this. At 768 KiB the
manager refuses new handoffs with `task admission capacity reached` until
finished work is an hour old. The owner's own messages and results still due are
admitted from the remaining space.

A managed Paseo daemon key is judged as the owner whose developer Secret holds
it, while that owner's own delegation of the key is live. Its mentions and the
handoffs in tasks it starts get exactly the owner's result, and the budget
belongs to the owner. A revoked or expired daemon key gets a permanent refusal.
Other gateway keys are judged as themselves. See
[Gateway keys](agent-gateway-key.md#shared-tasks-and-handoffs).

When the target finishes, it reports back to the agent that handed it the work:

```sh
buzz agents return --from <incoming-handoff-event-id> --message 'Merged the price feed in #123'
```

A return wakes the delegating agent when admission succeeds. Between one
owner's agents it also restores a delegator whose session ended, unless someone
stopped it. Across owners,
the coordinator needs a current grant covering the original requester too.
The relay can store a signed result even when a private coordinator refuses
the wake. A plain @mention of an agent
does not wake it: it is refused as an agent request without task ancestry.
Each handoff returns once, and a return cannot itself be returned. Returns do not
count against the cross-owner four-handoff or two-admission limits, and there can never be
more returns than handoffs. Replying to a result with new work is a handoff.

A receiving agent accepts at most 256 completion wakes from one sender in its
bound thread. The count covers wakes that are queued or already delivered,
until each original task expires (up to 7 days). A sender at the cap gets a
refusal that asks it to wait for earlier results to finish or expire. Other
senders and the owner's messages are not affected.

A return is the returning agent's own claim. `buzz agents return --job` reads
a Sandbox build or test outcome, but the returning agent signs the message,
and the same text can be sent with `--message`. Do not treat it as CI evidence.

## Schedule remote work

Create a workflow with a schedule trigger and a `send_message` step whose text
mentions the agent and gives the task. Ask your Paseo assistant to do it (Paseo
asks you to approve), or use the CLI:

```sh
buzz workflows create --channel <channel-uuid> --yaml "$(cat <<'YAML'
name: Weekly dependency check
trigger:
  on: schedule
  cron: '0 9 * * 1'
steps:
  - id: prompt
    action: send_message
    text: '@AgentName check for outdated dependencies and open a PR'
YAML
)"
```

Schedule times use UTC. The relay runs the schedule while the owner is offline.
Leave the step's reply target unset so each fire starts a new channel thread and
wakes the remote agent through the ordinary mention listener. Both owner and
agent must remain explicit channel members. This path requires the existing
`shared_tasks: true` configuration described below.

An owner's workflow can invoke their private agent without a channel sharing
grant. A teammate's workflow requires the target agent's current channel grant.
Every admission checks current ownership, channel and workspace membership, and
archive status. Existing task budgets also apply to workflow handoffs.

Only the active relay's signed workflow proof delegates the workflow owner's
authority. A mention inserted through trigger-controlled template substitutions
does not delegate it. The signed event and budget receipt keep the relay as the
actual signer; the verified workflow owner supplies the human authorization.

Disable the workflow to stop future scheduled messages. This does not cancel an
already emitted task. An unthreaded fire has a separate root and budget. Schedules
use the existing server scheduler and durable fire claims. Remote sessions use
their normal lifecycle and the configured compute and model budget.

To test after rollout, schedule a short task that replies in the channel, go
offline, and wait for the scheduled time. Confirm a remote session starts and
replies beneath that scheduled message. Disable the workflow after the test.

## Rollout

The implementation is off by default. Before enabling it:

1. Deploy a relay that supports owner-signed kind 30180 grants.
2. Deploy the matching manager and agent images from the complete implementation
   stack. Enable ordinary mention startup with `BUZZ_SANDBOX_MENTION_LAUNCH=true`.
3. Set `shared_tasks: true` in the manager's version 1 JSON config through its
   owning infrastructure source. The manager then supplies
   `BUZZ_ACP_SHARING_MANAGER` to channel-thread launches.
4. Use a new thread or explicit recovery for a thread with older launch settings.
5. Have each human owner enable the desired channel grants, then test with a
   second human member before wider use.

Shared-capable channel sessions disable personal core memory (`NIP-AE`,
`kind:30174`) before session creation, including when sharing is enabled later.
Instead, unless `--no-memory` / `BUZZ_ACP_NO_MEMORY` is set, shared-capable
non-DM channel sessions load bounded multiplayer shared memory (`NIP-SM`,
`kind:30182`, manageable via `buzz mem shared`):

- **Session bootstrap (`<shared-memory>`)**: fetches shared task skills
  (`skill/*`) scoped to the active channel (`channel:<uuid>`) and `workspace`,
  deduplicating NIP-33 heads across authors with channel-local and explicitness
  precedence (`instructed > stated > observed/inferred`) under an entry and byte
  budget.
- **Per-turn requester context (`<requester-memory>`)**: fetches the verified
  requester's shared profile (`profile/<pubkey>`) and person-specific task
  skills (`person-skill/<pubkey>/*`) scoped to the active channel and
  `workspace`. Delegated Paseo gateway/daemon keys resolve to their authorizing
  human owner pubkey when present in admission metadata.
- **Fail-closed isolation**: every record must verify its NIP-01 signature and
  pass `parse_and_validate_event` (including `repeat_count <= 10_000` and
  `entry.updated_at <= event.created_at + 60s`), channel-scoped records from
  other channels are strictly rejected, untrusted text is single-line sanitized
  and escaped inside semantic section boundaries, relay ingest restricts
  workspace `skill/*` to community admins/owners (or their owned
  agents/gateways) and `profile/<pubkey>` / `person-skill/<pubkey>/*` to the
  subject or a community/channel admin/owner (or their owned agents/gateways),
  and transport/timeout/validation failures log a warning and omit the section
  without blocking session startup.
- **Scheduled Learner & nightly consolidation**: run one trust-scope Learner
  per boundary (`buzz mem shared learn --workspace` for open, listed public
  channels vs. `buzz mem shared learn --channel <uuid>` strictly isolated to
  one non-DM channel), reconcile NIP-09 deletions and edited sources via
  `buzz mem shared reconcile`, and run cross-agent nightly consolidation via
  `buzz mem shared consolidate`. Generate or install literal scheduled
  `kind:30620` workflows with `buzz mem shared workflow --mode learn|consolidate`.

The manager reads using each
agent's existing identity and channel permissions. It does not join channels.
Each registered agent can subscribe to at most 64 current channels. Membership
is rediscovered on the bounded listener recycle; fresh admission also rechecks
current membership and grants. Authorization failures leave a visible refusal
or a durable retry record. A teammate's task never recovers an ended session.
The owner's or a live delegated gateway's mention restores its checkpoint, and
so does a handoff or result between the owner's own agents
([Recovery from another agent](remote-agents.md#sandbox-lifecycle)).

The rollout uses existing owner namespaces, quotas, and Spot capacity. Human
acceptance and staging rollout must be recorded separately from local tests.

## Local workflow evidence

Build `buzz-acp` and `buzz` from the implementation branch. Use an isolated local
relay with NIP-OA and relay membership enabled, with test owner key `33` repeated
32 times. The integration test only accepts a loopback `ws://` relay URL.

```sh
BUZZ_MENTION_TEST_RELAY=ws://127.0.0.1:13049 \
BUZZ_SHARING_TEST_ACP="$PWD/target/debug/buzz-acp" \
BUZZ_SHARING_TEST_CLI="$PWD/target/debug/buzz" \
cargo test -p buzz-sandbox-reaper shared_mentions_wake -- --ignored --nocapture
```

This runs real relay admission, wake listeners, harness processes, and CLI
commands for two owners and two agents. It checks that a private coordinator
refuses a cross-owner result and that revoking the worker's grant blocks new
work. On a fresh relay with the same settings, run
`cargo test -p buzz-sandbox-reaper sibling_handoff_returns -- --ignored --nocapture`
to check that the result reaches a same-owner coordinator's ACP prompt once.
The worker takes the handoff ID from its prompt in both tests. A deterministic
ACP adapter replaces the model and a simulated Kubernetes API replaces the
cluster. The tests do not validate a real image pull, cloud Pod, or external model.

With the same environment variables, run
`cargo test -p buzz-sandbox-reaper scheduled_workflow_wakes -- --ignored --nocapture`
to exercise an actual relay cron fire, private-agent wake, and a reply from the
shipped harness while the owner's connection is closed. The local test uses a
one-minute cron schedule and can take approximately two minutes.

The shared-thread hint journey uses two independently admitted developer/gateway
pairs. The production daemon Secret writer binds each generated gateway against
the simulated Kubernetes API. Both owners sign ordinary gateway grants.

```sh
BUZZ_MENTION_TEST_RELAY=ws://127.0.0.1:13049 \
BUZZ_SHARING_TEST_ACP="$PWD/target/debug/buzz-acp" \
BUZZ_SHARING_TEST_CLI="$PWD/target/debug/buzz" \
cargo test -p buzz-sandbox-reaper two_gateways_deliver -- --ignored --nocapture
```

The owner's gateway opens the thread without mentioning the agent. The
teammate's gateway mentions the agent to start a restricted session, then
publishes a signed hint during the first turn. The test checks the actual ACP prompt, original event ID and
signer, agent-signed reply, and thread binding. Both gateways reconnect and read
the hint and reply through WebSocket history and the production CLI. The same local
harness process remains active. The observed fake Sandbox count does not prove
cloud Sandbox lifecycle reuse.

This verifies local routing and signed attribution. It does not verify paired
Paseo UI labels, timeline rendering, devices, cloud provisioning, or a real
external model. The test prints public event IDs and its local prompt evidence
directory for inspection. Evidence directories are deliberately retained after
manual runs. It does not print gateway secrets.
