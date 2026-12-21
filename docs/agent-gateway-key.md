# Gateway keys for remote agents

A gateway drives your remote agents with its own key. Your main Nostr key stays
with you. Clients that sign with your main key need no grant. Direct-message
sandboxes and unbound harness sessions never enable gateway access.

## Authority

An owner signs a kind `30181` addressable event naming one gateway. The
coordinate is `(30181, owner, gateway hex)`. Enabled heads require a NIP-40
`expiration` within 90 days. A newer disabled head revokes the grant permanently
until a newer enabled head replaces it.

```mermaid
sequenceDiagram
    participant Owner
    participant Relay
    participant Gateway
    participant Agent
    Owner->>Relay: Signed expiring grant naming gateway
    Gateway->>Relay: Signed thread prompt mentioning agent
    Agent->>Relay: Read current owner grant and gateway profile
    Agent->>Agent: Verify grant, membership and thread scope
    Agent->>Relay: Telemetry encrypted separately to owner and gateway
    Owner->>Relay: Newer disabled head
    Agent->>Relay: Refresh grant within 30 seconds
    Agent->>Agent: Refuse further gateway prompts and control
```

| Path | Authorization |
| --- | --- |
| Mention launch | Current signed owner grant, current remote-agent registration, visible trigger and channel |
| Thread prompt | Bound channel thread in strict owner mode; live grant checked at ingress and again before queued model dispatch |
| Turn cancellation | Live grant; signed, fresh NIP-44 observer control; command exactly `cancel_turn` |
| Observer telemetry | Agent ownership verified by relay; separate NIP-44 copy for each live gateway |
| Shared tasks and handoffs | Managed Paseo daemon key: judged as its bound owner while delegated. Other keys: judged as themselves. See [Shared tasks](#shared-tasks-and-handoffs) |
| Turn transcripts ([NIP-AT](nips/NIP-AT.md)) | Owner or live delegation verified by relay; separate NIP-44 copy for each live gateway |
| Hosted channel creation and member management | Only with an opt-in `permission` tag on the live grant, checked at commit with the owner's current channel role. See [Hosted channel management](hosted-channel-management.md) |
| Owner DMs, profile, ownership and other channel administration | No delegated authority |
| Model changes and owner announcements | Owner key required |
| Checkpoint recovery of an ended thread | Mention launch only: the gateway's own mention in that thread restores the last checkpoint of a session that ended before it; its scheduled workflow prompts do not ([server mention launch](server-mention-launch.md)) |
| Fresh recovery and direct recovery deploys | Not delegated; existing agent-signed deployment remains required |

A gateway remains a separate ordinary relay member. A grant provides neither
relay membership nor channel membership. It does not impersonate the owner.
Normal actions permitted to that separate account remain available, including
posting its own records into an explicitly joined recording channel.

Only the newest signed head per coordinate counts. Consumers accept at most two
live gateways, ordered by grant timestamp and then gateway key. They read at most
32 heads per owner. Grants outside that window fail closed.

Agent keys never serve as gateways. The SDK refuses a gateway profile carrying
an `auth` tag. The relay also refuses keys recorded as owned agents. NIP-OA
owner attestations cannot substitute for gateway grants.

## Enroll and grant

For a hosted daemon, an operator reserves the distinct gateway key in Kubernetes.
The reservation command and enrollment return the gateway's public key.

1. Have an operator reserve the hosted gateway with
   `buzz-sandbox-reaper reserve-paseo-gateway`
   ([`reserve_paseo_gateway.rs`](../crates/buzz-sandbox-reaper/src/reserve_paseo_gateway.rs))
   and admit its public key to the community.
2. Enroll with the owner key. In every shell below, set `BUZZ_RELAY_URL` to your community relay first.
   Without it, `buzz` uses `http://localhost:3000`, so a channel change, grant,
   or revoke would change a local relay instead. Confirm the target with
   `buzz gateway list` before granting.
3. Add the gateway public key to each channel the daemon should use.
4. Run the grant command with your owner key.

```sh
# Relay operator, using the configured admin environment:
buzz-admin add-member --pubkey "$GATEWAY_PUBKEY" --role member

# Channel administrator (BUZZ_RELAY_URL set as in step 2):
buzz channels add-member --channel "$CHANNEL_ID" --pubkey "$GATEWAY_PUBKEY"

# Owner (BUZZ_PRIVATE_KEY is your owner key; BUZZ_RELAY_URL set as in step 2):
buzz gateway list
buzz gateway grant "$GATEWAY_PUBKEY" --expires 90d
```

After admission, owners of a managed Paseo daemon can run `buzz paseo setup`.
It enrolls credentials, adds the gateway to workspace channels, and grants it
authority for 90 days. See [Personal host setup and recovery](../voltage/onboarding.md#personal-host-setup-and-recovery).

The CLI refuses NIP-OA agent credentials for grant management. It reads the
current head before writing and advances its timestamp when two actions occur
within the same second. Conflicting writes fail visibly and can be retried.
`list` returns the latest 32 visible heads, including revocations.
Relay expiration rules can omit expired grants.
At 28 heads it warns on stderr that the lookup window is nearly full.
Renew an active gateway grant to move that coordinate back into the window.

### Personal-host renewal

Ghost Kitchen Setup retains the signed 90-day grant locally after you authorize setup.
The personal Paseo daemon starts renewal checks when it loads the plugin.
Checks retry after an outage and renew within 14 days of expiration.
The host must be running and have access to its retained owner key.
An offline host cannot renew, and the gateway expires on schedule.

`buzz paseo renew-gateway` runs the same check on demand.
The local journal binds the owner, relay, manager, and gateway public key.
If the target changes or the journal is missing, renewal stops.
The relay requires the exact retained enabled grant to remain canonical.
An expired grant can resume while the relay still retains that revision.
A revocation, purge, or unrelated replacement blocks renewal.
After repeated outages leave the journal unable to confirm a revision, run
explicit setup on the personal host again to authorize and retain a new grant.

Explicit setup marks its signed anchor unconfirmed until publication succeeds or the relay confirms that exact event.
A failed first publication cannot report a healthy grant. Background checks do not substitute an unconditional grant.
The client journals its exact signed candidate before sending `GATEWAY_RENEW`.
A lost reply triggers a locked confirmation for that exact candidate through the same guarded operation.
Confirmation requires one undeleted head, including expired rows; HTTP queries cannot confirm it.
Each check has a shared 60-second deadline and retains its predecessor cursor before each attempt.
A confirmed candidate inside the renewal window triggers another renewal within that deadline.
Near expiry, failed checks retry on a one-minute tick instead of waiting an hour.
A backward clock correction makes the next tick due without changing grant validity.
Disconnecting before commit cancels a queued renewal; a commit already started still requires exact-candidate reconciliation.
If the relay does not support guarded renewal, the check fails.
At equal timestamps, a revocation takes priority over an enabled grant.
For events in the same category, the lowest event ID wins.

A managed Paseo daemon key uses its owner's sharing permissions while its
delegation is live, as the next section describes. Every other gateway key keeps
only its independent ordinary-account permissions, including any separate
channel-sharing rights. Revoking its delegation does not revoke those rights.

## Shared tasks and handoffs

Shared-task admission treats a managed Paseo daemon key as its owner only when
two records agree:

1. The manager reads the configured developer's `paseo-daemon-<id>` Secret,
   in reserved or active state, and verifies its owner binding.
2. The bound owner's live delegation. The manager reads the owner's newest 32
   heads (`authors` set to the owner). This is the same lookup that the harness
   uses for a direct gateway prompt, so revocation and expiry apply in the same
   way.

The manager never reads heads from other authors. A delegation is one-sided:
any member can publish a head that names any key, and the named key never
agrees to it. Such a head therefore cannot change how a member is judged, and
it cannot claim or block a managed gateway.

The mapping applies wherever the sharing policy judges a requester or the
original human request: a gateway's mention of another owner's agent, and every
handoff in a task that the gateway started. The manager checks it again at each
admission.

All sharing checks then apply to the owner: profile, workspace membership,
channel membership, channel sharing grants, ancestry, and the handoff budget.
The gateway receives exactly the owner's result:

- The owner's own agents accept the task.
- A teammate's agent accepts the task only where it is shared in that channel.
- A teammate's agent that is private in that channel refuses the task.

The gateway itself must also remain a posting member of the channel. The budget
journal records the owner as the human. Its receipts keep the gateway as the
actual signer. A gateway workflow acts for its owner only through a literal
scheduled prompt, as described below.

These refusals are permanent, with code `shared_task_denied`:

- A managed daemon key whose bound owner revoked its delegation, or whose
  delegation expired or left the 32-head window. The manager refuses the key; it
  never uses sharing permissions of its own.
- A daemon key that is held in the Secrets of two developers.
- An owner without a profile, or an owner who is not a channel member.

A relay, Kubernetes, or timeout failure returns `shared_task_retry`. The
manager logs the failing stage and the refusal reason for each refused
admission. The log never contains secrets or message content.

This reverses the earlier rule that refused every managed Paseo gateway in
shared-task admission.

Known limitation: a gateway key that no manager Secret holds is judged as
itself, as before this change. A generic gateway, for example one created with
`buzz gateway grant` for another tool, therefore does not get its owner's
sharing permissions in shared-task admission. Usually it has no profile, so it
is refused. A possible later change is a consent record signed by the gateway
key that names its owner. That record does not exist yet.

For managed Paseo key rotation, revoke the old delegation and retire the old
community membership before deleting or rotating the daemon Secret.
The matching manager identifies current daemon keys, and the owner of each,
from their Secrets. It admits a daemon key only as a gateway that its bound
owner currently delegates, with that owner as the task's human. It refuses
independent human-sharing admission for a daemon key in every other case.
Delete that identity only after retiring its community membership.
An operator then deletes the daemon Secret. The owner enrolls again to generate
new credentials. Admit the new public key, join its channels, and grant access.

## Gateway-owned scheduled workflows

A live gateway can create workflows that send literal prompts to its owner's
remote agents. Only a workflow with a `schedule` trigger can confer gateway
prompt authority. The prompt template must contain no `{{` substitution syntax.
Message, reaction, diff, and webhook triggers do not confer this authority.
The owner's manual `buzz workflows trigger` runs the workflow at once with the same authority as a scheduled run.
The minimum schedule interval applies only to scheduled runs.
The assistant instructions require developer approval for each manual trigger.

The executor captures the stored schedule trigger in its durable run context.
Client inputs and webhook fields cannot set that origin. Before posting, it
checks the stored step ID and exact original template again.
The relay signs `["buzz:workflow-schedule", "literal-v1"]` only for that case.
Harness and launcher require this assertion, the existing signed workflow-owner
proof, an explicit agent mention, live delegation, and bound-channel membership.
A member cannot forge relay authority by copying those tags.

Scheduled intervals must be at least 60 seconds. Cron schedules run on the existing
60-second scheduler tick. Overlapping fires create separate bound threads.
They consume the owner's existing session quota; they do not replace prior work.
Staging currently caps primary sessions at 10 per developer, plus five workers,
under an aggregate 15-Pod quota. Capacity refusal uses the existing manager error.
Workflow message dispatch success does not prove that a Sandbox started.
No new quota or capacity is requested by this feature.

```sh
buzz workflows create --channel "$CHANNEL" --yaml - <<EOF_WORKFLOW
name: Daily agent check
trigger:
  on: schedule
  interval: 24h
steps:
  - id: check
    action: send_message
    text: '@AgentName read the repository and report the current status'
EOF_WORKFLOW
```

The hosted assistant instructions require developer approval before creating, updating, or triggering workflows.
Paseo preapproves the shared Buzz MCP tool for both hosted providers. Workflow approval steps still require the designated approver.
List and delete schedules through the existing workflow commands.
Stored relay schedules survive daemon replacement; local Paseo schedules do not.
Queued prompts are checked again before dispatch. Revocation, expiry, or channel
removal stop further delegated prompts under the same bounds as direct gateway use.
The matching manager's managed-key restriction prevents human-sharing fallback
after revocation or expiry.
Workflows cannot grant owner administration, model changes, or owner DM access.

## Gateway posts follow the owner's role

The relay judges a channel post by its signer's role. When the signer is a
live gateway (its newest profile's `buzz-gateway` tag names an owner, and that
owner's own kind 30181 head delegates it live), the post also needs the
owner's posting right in the channel. So a guest's gateway cannot post for
them, either as a member or as a non-member of an open channel that admits
members. A key whose profile names an owner who does not delegate it live
speaks for nobody, and its posts are refused.

| Signer | Post allowed when |
| --- | --- |
| Not a gateway | its own role may post |
| Live gateway of owner O | its own role may post **and** O may post |
| Gateway that is not live | never |

Refusals read `restricted: read-only in this channel: the gateway's owner
cannot post here` and `restricted: this gateway is not delegated live by the
owner its profile names`. Verdicts are cached for 30 seconds per relay, fenced
by new delegation heads, and dropped when the signer's profile changes. The
fence applies only on the replica that stored the new head, so on other
replicas a revoked gateway can post for up to 30 seconds, and a gateway whose
delegation just expired can post for up to 30 seconds on any replica. The
owner's role is read on each post, so a guest change does not wait for the
cache.

Enforcement is always on. The relay advertises `buzz-gateway-owner-role` in
NIP-11 `supported_extensions` only when `BUZZ_GATEWAY_OWNER_ROLE_ADVERTISED=true`.
Set it in a second deploy, after every replica runs a build that enforces the
rule. Clients offer guest assignment only when the extension is advertised.

## Revocation and failure behavior

Revocation uses a newer disabled replacement, without expiration. The relay
ignores NIP-09 deletion of gateway heads. Deleting a head could otherwise let an
old signed grant be replayed into an empty coordinate. Use `gateway revoke`,
with `BUZZ_RELAY_URL` set to the same relay as the grant:

```sh
buzz gateway revoke "$GATEWAY_PUBKEY"
```

Gateway authority also requires current posting membership in the bound channel.
The harness strongly reads the latest kind39002 roster signed by the current
NIP-11 relay key. The owner, agent, and gateway must all remain posting members.
A global grant never admits a gateway into a private channel. Membership removal
stops gateway prompts, cancellation, and telemetry after the 30-second cache
window. The launcher rechecks membership immediately before each launch.

For an explicit strong kind39002 lookup with the current relay author and one channel
coordinate, the relay checks canonical writer membership behind its existing
membership lock. A stale discovery projection is repaired before returning it.
Only a current channel member can trigger or receive that repair. Unchanged
rosters keep their event ID; this read path never broadcasts metadata.

Authority reads use `"consistency":"strong"` on HTTP queries and WebSocket REQ
filters. The relay pins these reads to the writer, so a lagging replica cannot
renew stale authority or hide the current revocation head.

The harness ages successful lookups from their start, for at most 30 seconds.
Each lookup has a five-second deadline. It serializes
refreshes so an older lookup cannot overwrite a newer result. A lookup failure
refuses gateway use and is retried after five seconds. Positive verdicts never
outlive the grant expiration. Owner-authored messages bypass gateway lookup.
At queued dispatch, definitive refusals remove only the refused instructions,
including cancelled instructions. Other authorized messages in that batch proceed.
Indeterminate authority keeps remaining work under the existing bounded retry policy.

The relay caches observer verdicts for at most 30 seconds and fences local
writes by generation. The 30 seconds count from when a verdict is stored, after
its lookup completes. A replica whose lookup read the grant just before the
revocation committed can therefore route observer frames for up to 30 seconds
plus that lookup's duration after the revocation.
The mention launcher rechecks authority before each launch. New grants enter
its listener filters within the existing 60-second listener recycle interval.
Revocation does not cancel a model turn already running. The owner can cancel
that turn using the existing owner control path.

Telemetry fan-out is capped at two gateways. Additional recipients consume
subsequent idle ticks, preserving the existing average relay publication rate.
Ephemeral observer frames are not replayable history.

## Rollout and verification

Deploy the relay changes before granting gateway access. Then deploy the manager
and agent image containing the updated launcher and harness. Older harnesses
continue accepting owners but ignore gateways. No database migration is needed.

Guarded renewal defaults to disabled. Upgrade every relay writer first so
ordinary revocations use the same-second priority rule on every connection.
Then set `BUZZ_GATEWAY_RENEWAL_ENABLED=true` on the relay writers.
Configure the flag through the chart's existing `relay.extraEnv` list in the reviewed CD values:

```yaml
relay:
  extraEnv:
    - name: BUZZ_GATEWAY_RENEWAL_ENABLED
      value: "false"
```

Keep other required entries in that list.
First deploy compatible writers with the flag disabled.
Verify every old writer has terminated and every replacement uses the reviewed digest.
Then review a separate values change to `"true"` and synchronize the approved revision.
No release digest or CD revision is selected by this example.

For the combined workflow-approval rollout (#278), set the chart's top-level `strategy.type` to `Recreate`.
Verify old replicas terminate before compatible approval handlers start; a brief availability interruption is expected.
Do not allow old approval handlers and the new dispatcher to overlap.
Before rollback, stop approval decisions and drain or cancel waiting runs with compatible code.
Stop compatible replicas before restarting old binaries.
Follow [workflow approval compatibility](workflow-approvals.md) and the reviewed environment runbook.

Keep the revocation priority rule on all writers during rollback.
Prefer a rollback release that retains compatible gateway writers.
A legacy rollback requires fencing all gateway writes, including ordinary grants and revocations, before stopping compatible writers.
Keep that fence until every compatible event timestamp is outside the legacy accepted timestamp window.
The legacy window is 15 minutes in each direction; allow more than 30 minutes after the last compatible write, plus clock uncertainty.
Verify this condition against relay clocks before restarting legacy writers. Disabling guarded renewal alone is insufficient.

A gateway mention starts a Sandbox only where mention launch already works.
Mention launch is off by default in the manager (staging enables it), and each
agent needs a launch registration created by starting it once. Complete the
[mention-launch rollout](server-mention-launch.md#rollout) before the
verification below.

Exercise one owner agent in a test channel. Admit the gateway into that relay
and channel, grant it, and send a mention using the gateway key. Confirm one
sandbox starts and answers. Confirm the gateway receives encrypted observer
telemetry and can cancel a turn. Revoke it and wait 30 seconds. Confirm its next
prompt and cancellation are refused, while the owner's prompt still works.
Confirm a second owner's agent that is private in that channel, and the owner's
DMs, remain inaccessible through the grant.


### Renewal acceptance without changing cloud clocks

Use disposable local PostgreSQL and relay services with synthetic owner and gateway keys.
Retain a signed 90-day anchor whose timestamp already places it inside the renewal window or beyond expiration.
Seed that exact anchor only in the disposable fixture; do not backdate production events or change cloud clocks.
Run the real guarded client against the fixture and record the replacement event ID and verified owner signature.
Confirm its gateway and lifetime match the anchor, and its canonical revision replaces the expected ID.
Exercise both concurrent renewal/revocation orders, unavailable reads, lost replies, missing journals, and older-relay refusal.
The committed authority and CLI tests provide these fixture patterns; passing source tests does not prove a live deployment.

A fresh staging canary from normal setup remains `not_due` until its renewal window.
Use it to verify enrollment, pairing, workspace routing, and the first agent reply.
Report local signed-renewal evidence separately from staging canary results and platform installation limits.

An exact locked confirmation can prove an expired retained grant without changing it.
Confirmation alone does not restore delegated access. A fresh guarded renewal must commit first.
If explicit setup did not publish its retained grant, background checks keep setup unconfirmed;
retry explicit setup rather than relying on an older retained grant.
