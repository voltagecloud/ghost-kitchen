# Start remote agents from channel mentions

Server mention launches start registered remote agents from ordinary channel messages.
This is how Voltage starts agents: a person, a Paseo daemon, or another agent posts a
signed message that mentions the agent, and the Sandbox manager starts or reuses that
thread's Sandbox. The sender never sends a launch request or receives agent credentials.
It is enabled in staging (`manager.mentionLaunch: true`).

```mermaid
sequenceDiagram
    participant Client as Client (CLI, Paseo daemon)
    participant Relay
    participant Manager as Sandbox manager
    participant Inbox as Kubernetes inbox Secret
    participant Sandbox
    Client->>Relay: Signed channel message addressing an agent
    Relay->>Manager: Deliver through agent-authenticated subscription
    Manager->>Inbox: Save trigger and attempt under a lease
    Manager->>Sandbox: Start or reuse this thread's session
    Manager->>Inbox: Record completion
    Sandbox->>Relay: Agent reply in the original thread
    Relay->>Client: Ordinary chat reply
```

## Contract

Only configured owners can start their registered agents.
The manager verifies signatures, addressed public keys, channel tags, and thread tags.
It connects only to its configured relay, using each registered agent's key and owner attestation.
Relay membership controls which channel events the listener receives.
Before deployment, the manager confirms that the trigger remains readable and checks current channel metadata.
It also requires the owner's current kind 30177 listing to select `voltage.remote-workspace/sandbox`.
Deleting that listing or switching its runtime disables automatic starts, including pending work from an earlier connection.
Saved registrations alone do not override the current listing.
The owner private key stays on the client.

The manager reuses the existing launch registration, provider confinement, and thread session identity.
Replies reuse that session. A new root message selects a separate session.
When the thread's session ended, a mention from the owner or a live owner-delegated gateway restores the session from its last checkpoint, then the recovered session answers the mention.
This uses the provider's checkpoint recovery path, and only for a session that ended before the mention, so a retried mention never undoes a later end ([remote agents](remote-agents.md#sandbox-lifecycle), **Recovery from a mention**).
Shared-task mentions and scheduled workflow prompts in an ended thread get a reply instead; they never recover a session.
This feature supports channel messages of kinds 9 and 40002, with an addressed `p` tag.
Display-only `mention` tags, edits, DMs, and Solo session management are outside this launch contract.

The feature is disabled by default in the manager.
Encrypted control requests (`deploy`, `stop`, `recover`) remain supported.
Concurrent control-request and mention launches converge through the provider's existing thread identity.

See the [recovery and worker delegation guide](recovery-and-worker-delegation.md#recovering-an-ended-thread) for the full rule, examples and retry steps.

## Durability and limits

Each registration has a separate `buzz-mention-inbox-*` Secret.
It contains a replay cursor, recent completion receipts, and at most one pending signed trigger.
It also retains up to 32 undelivered startup replies separately from launch work.
Secret resource versions fence competing writers. A six-minute lease bounds takeover after a crashed manager.
Registration updates do not replace the inbox.
Registration removal stops its listener on the next successful discovery pass, within approximately 30 seconds.
Each launch also reloads the registration before invoking the provider.
Discovery failures suspend listeners until registry access recovers.

The listener installs live delivery before fetching history.
History uses inclusive timestamp boundaries and pages of 1,000 events.
Only a complete history traversal advances the replay cursor.
Reconnects overlap that cursor by two minutes.
Messages signed before first activation or registration do not launch historical work.
During a disconnect, messages backdated before the replay cursor cannot be recovered through this timestamp-based subscription.
Connected live delivery can receive older timestamps after activation.
This limitation applies to unusually delayed offline sends; it does not remove their chat messages.

The manager limits discovery to 64 registrations and concurrent launches to four per process.
Each launch attempt has a three-minute deadline and at most three persisted attempts.
Each inbox holds at most 4,096 recent receipts and 832 KiB of serialized state.
The manager admits signed triggers up to 320 KiB, including tags and JSON escaping.
The ACP bridge checks this limit before submitting a prompt. Message content is limited to 256 KiB.
Upgrade the manager before enabling larger prompts in Paseo. Drain pending large triggers before rolling back to a manager with a smaller inbox.
History stops after 16 pages or when one timestamp fills an entire page.
Capacity failures retain the cursor and pending work; they never skip a page to claim recovery.
Operators must resolve capacity failures before relying on further automatic starts.

Startup failures produce ordinary replies signed by the agent.
The inbox saves the signed reply before publication and retains it until relay acceptance.
Lost acknowledgements retry the same event ID.
Each reply gets three delivery attempts; exhausted replies remain in the journal for operator investigation.
An undeliverable reply does not block launches in other channels.
A fresh owner mention creates a new attempt after a terminal failure.
A shared-task mention never recovers an ended session. An owner or delegated-gateway mention is an explicit recovery request.

## Rollout

1. Grant the manager `get`, `list`, `create`, and `update` on Secrets in its configured developer namespaces.
2. Publish and promote the updated manager image through the deployment repository.
3. Enable `manager.mentionLaunch` in the CD chart after promoting the new manager image.
   The chart sets `BUZZ_SANDBOX_MENTION_LAUNCH=true`; standalone managers can use `serve --mention-launch`.
4. Register each agent by starting it once: `buzz paseo import-team` does this for every
   agent it creates.
5. Add the agent to the test channel before mentioning it.
6. Complete the acceptance test below.

The existing `buzz-mobile-launch-*` registrations retain launch credentials.
Inbox Secrets contain message content; restrict their access like other namespace Secrets.
Neither Secret belongs in logs, source control, or support transcripts.
This code change does not apply Terraform, change deployment settings, or publish an image.

To roll back, disable `BUZZ_SANDBOX_MENTION_LAUNCH` and roll the manager deployment.
Keep registrations and inboxes so later re-enablement retains pending work and receipts.
Deleting an inbox discards its pending work and resets its history boundary.

## Acceptance test

1. Register an agent (`buzz paseo import-team`), then disconnect the owner's clients.
2. Wait for registry discovery, approximately 30 seconds.
3. From the CLI or Paseo, create a channel thread: `@Agent reply with launch confirmed`.
4. Confirm one Sandbox starts and the agent replies in that thread.
5. Mention it again inside the thread. Confirm the existing Sandbox is reused.
6. Mention it in another new thread. Confirm a separate Sandbox starts.
7. Restart the manager during startup. Confirm the original message remains singular and the launch eventually converges.
8. Let a session end (or stop it with the manager's `stop` operation) and wait for its tombstone. Mention it in that thread. Confirm the session restarts from its checkpoint and answers the mention.
   Repeat with a session that has no checkpoint and confirm the reply says it cannot be restored.
9. Mention the agent from another owner's identity. Confirm no Sandbox starts for that message.

Record the client, community, thread IDs, and observed results.
Automated WebSocket tests exercise the manager with ordinary messages and an in-memory Kubernetes API.
The opt-in real-relay test also checks authentication, private-channel membership, message ingestion, and subscription delivery through Buzz itself.
Run it against an isolated local relay with `BUZZ_ALLOW_NIP_OA_AUTH=true`:

```sh
BUZZ_MENTION_TEST_RELAY=ws://127.0.0.1:13039 cargo test --locked -p buzz-sandbox-reaper \
  unchanged_client_starts_agents_through_real_relay_permissions -- --ignored --nocapture
```

The test creates a private channel and synthetic identities, then checks new threads and same-thread replies.
It refuses non-loopback relay URLs. Kubernetes remains an in-memory API in this test.
These tests do not establish real-cluster or model-runtime behavior.

## Troubleshooting

| Observation | Action |
|---|---|
| No launch registration | Start the agent once (rerun `buzz paseo import-team` for its team). |
| `registration_invalid` | Check the namespace, configured relay, saved identity, and owner attestation; register it again. |
| `inbox_storage_failed` | Restore namespace Secret permissions or Kubernetes connectivity. Keep the inbox. |
| `inbox_lease_unavailable` | Check for another manager replica. After a crash, allow up to six minutes for takeover. |
| `mention_capacity_exceeded` | Inspect backlog size and registration count without printing Secret contents. Escalate before changing or deleting the journal. |
| `mention_relay_failed` | Check relay connectivity and the agent's channel membership. |
| Ended-session reply | The session could not be restored: no checkpoint, a concurrent recovery, a session that ended after the mention, or within 60 seconds before it (the end must be strictly earlier than `created_at - 60s`, so exactly 60 is refused), a shared-task mention, or a scheduled workflow prompt. Mention the agent in a new channel thread, or have the owner mention it in the thread again. |
