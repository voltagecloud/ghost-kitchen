NIP-JE
======

Scoped Job Events
-----------------

`draft` `optional` `relay`

This NIP defines `kind:24211`, a private, versioned channel for job telemetry
from a producer inside a Sandbox (for example heavy-gate admission timing or a
named runner's result) to the controller that owns the job, and for the
controller's acknowledgement back. It is not chat: the event can never carry
an `h` tag, is never stored, and is readable only by its two endpoints.

## Roles

- **Owner**: the controller key that owns a kitchen. It signs scope grants,
  receives telemetry and acknowledges it.
- **Producer**: the agent key that publishes telemetry for one attempt.
- **Scope**: `kitchen`, `run`, `session`, `attempt`, and an allowlist of
  `projects`. Identifiers are opaque, controller-minted strings of
  `[A-Za-z0-9_.-]`, 1 to 64 bytes. Buzz has no kitchen registry; the owner's
  signature on a grant is the kitchen identity.

## Scope grant

```
["scope", <owner-hex>, <fields>, <sig-hex>]
fields = v=1&kitchen=K&run=R&session=S&attempt=A&projects=P1,P2&exp=<unix>
```

`sig` is a BIP-340 signature by the owner over
`SHA256("buzz:job-scope:v1:" || <producer-hex> || ":" || fields)`. Field order
is fixed and the exact string is signed. `exp` is a wall-clock expiry: the
grant is dead at and after it. At most 16 unique projects.

## Event

Ephemeral (24211 is in 20000-29999). `content` is NIP-44 v2 ciphertext.
Allowed tags, each at most once: `p`, `scope`, `kitchen`, `run`, `session`,
`attempt`, `project`, `expiration`, and `e` (acknowledgements only). Any other
tag, `h` and `d` included, is refused.

| Event | Signer | `p` | `e` |
| --- | --- | --- | --- |
| Message | producer named by the grant | the grant's owner | none |
| Acknowledgement | the grant's owner | the grant's producer | the acknowledged event |

The claim tags (`kitchen`, `run`, `session`, `attempt`, `project`) restate the
scope the message is about. They are opaque ids, visible to the relay and to
nobody else, because the relay must check them without decrypting.

## Relay behavior

A relay MUST refuse a kind 24211 event, with the OK message, unless: the
content looks like NIP-44 ciphertext; every tag is allowed; the grant verifies
for the producer (the signer, or the `p` tag on an owner event); the signer
and `p` are the pair the grant binds; `created_at` is within 60 s of the relay
clock; the relay clock and `created_at` are both before `exp`; the claim tags
equal the grant; `project` is in the grant's allowlist; and `e` is present
exactly on owner events. It MUST NOT store the event, and MUST list the kind
in `P_GATED_KINDS` and `RESULT_GATED_KINDS`, so only the `p`-tagged key can
read it, even by id.

## Payload (decrypted)

```
{"v":1,"type":"message","seq":N,"scope":{kitchen,run,session,attempt,project},"body":{"kind":...}}
{"v":1,"type":"ack","seq":N,"scope":{...}}
```

`v` is required and read first; an unknown version is refused. Unknown
fields, types and body kinds are refused. The payload `scope` MUST equal the
event's claim tags. v1 bodies: `heavy_gate_admission {wait_ms, outcome}`,
`runner_result {runner, outcome, duration_ms}`, `work_split {observed_ms,
managed_ms, idle_ms}`, and the optional `turn_usage` extension below.

### Optional turn usage

Only a bound harness with explicit launcher opt-in sends
[`turn_usage`](../../test-fixtures/job-events/turn-usage.json).
The existing scope binds the attempt and session. The body carries the harness
turn UUID, the `initial` flag for a separate standing-context prompt, and the
launcher-selected role. Receivers must check the role against the launch record.
Retries retain their sequence number. Consumers that aggregate spend must also
deduplicate by authorized session, attempt, role, turn UUID and `initial` flag.

Each token field accepts integers from 0 through 2,147,483,647 inclusive.
Input includes cache reads and writes. Round the provider's per-turn USD charge
to the nearest millionth of a dollar. The resulting `cost_microusd` must be
between 0 and 1,000,000,000,000 inclusive. Keep missing measurements null.
At least one measurement must be present.

Reject the entire turn before enqueue if any supplied measurement is out of
range. Do not clamp it or replace it with null. Journal usage separately so
other telemetry can still share a delivery batch. No session cumulative
values, text or model identifiers belong in this body.

Older readers refuse this kind. Upgrade the selected receiver and controller
before enabling a producer. Drain pending observations before reverting a reader.

## Delivery

The relay gives no delivery guarantee. The producer keeps each message in a
durable outbox (`buzz_sdk::job_events::outbox`) until the owner's
acknowledgement for its `seq` arrives, and replays it with backoff as a new
event with the same `seq`. The owner deduplicates by `(scope, seq)` and
acknowledges every copy it opens.

A producer MUST accept an acknowledgement only from the owner key that issued
the grant it is sending under, and MUST compare that key itself. A grant
authenticates its producer, not its owner: the owner signs the grant, so an
owner validates a grant it signed, but any key may sign a grant naming a public
key it does not control as the producer. Without this check a stranger can mint
`owner = stranger, producer = victim`, seal an acknowledgement under it, and
have the victim discard a message its real owner never received. The relay
cannot make the distinction, because such an event is well formed.

A producer MUST NOT abandon a message whose project its current grant no longer
covers: the grant can be reissued, and treating one such entry as fatal to the
whole outbox would strand every later message with no way back. It reports the
entry and keeps replaying the rest.
