# Ask a named agent for Ghost Kitchen staging

The [staging controller](staging.py) and Buzz bridge run offline for
LDEV-160. Enable them only after the external Order Up service implements
the bindings below and the [release gates](../../docs/order-up.md#controller-and-infrastructure-requirements)
are available. No process subscribes to messages or deploys from this checkout.

## Simulated conversation

In an owner-only Buzz channel, mention your eligible agent by selecting its
key. Use its exact name in the text. Reply **directly to the first message**
with the same mention each time. Example with a fictional SHA and run:

- Owner — Brokkr, deploy Ghost Kitchen to staging.
- Brokkr — Specify the full lowercase commit and images for voltagecloud/ghost-kitchen.
- Owner — Brokkr, deploy Ghost Kitchen to staging aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa buzz-agent buzz-sandbox-reaper
- Brokkr — voltagecloud/ghost-kitchen aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa buzz-agent buzz-sandbox-reaper staging.
  Approve run 17621cb4-6808-4df2-a174-32ab4c0f33bb in authenticated Order Up
  before Unix time 1800000000, then repeat the exact request here.
- Owner approves that exact run in the authenticated approval service and
  sends a fresh direct reply repeating the full command. An existing matching
  active approval covering this Buzz origin skips this step. Omit an image to request only the other one.
- Brokkr — workflow running | publication pending | deployment pending |
  verification pending | Wait for completion and refresh digests |
  https://github.com/voltagecloud/ghost-kitchen/actions/runs/42
- Owner — Brokkr, staging status
- Brokkr — complete | publication verified | deployment healthy | verification verified

Status excerpts omit the repeated scope and UUID. Progress can also arrive
from controller callbacks, including PR links and recovery guidance. On
uncertain submission check status before retrying. Never substitute a new
commit. Use a new thread for a different scope.

## Required trusted bindings

Host buzz_staging.py inside Order Up behind its authenticated service boundary.
Install requirements-buzz.txt in that service only. Never expose the bridge,
approval records, relay signer or release principal to a model, job or tool.
The external server must supply these synchronous methods, raising on any
failure. There is no HTTP listener or identity override in this module.

* Route accepted direct mentions to handle(bridge, event_id) before normal
  agent processing. accepted(id) retrieves the original unmodified Nostr
  event from the trusted relay. Only direct human kind 9 signatures with one
  h, one p and optionally one direct e reply are supported. Gateway, copied
  authority, nested replies, quotes and extra tags are unsupported.
* access(origin) returns Access from current human authentication, registered
  agent ownership, enabled staging eligibility and private channel membership.
  Require the original local delivery to this agent. Refuse shared history
  and audiences. reply_private(origin, message) must atomically recheck access
  and send as that agent to origin.channel replying to origin.root only.
* claim(origin) atomically inserts a unique event ID in the durable ingress
  audit with signed source, human, agent, channel and root. Return True only
  on first insertion. Reject stale notifications and never retry writes on
  uncertain delivery. Monitor rejected deliveries without logging message data.
* resolve(origin, scope) uses the same serializable owner and canonical scope
  index as Paseo. Bind this origin to the dedicated UUID, recording both
  entry points on reuse. Reject conflicting thread bindings. With None,
  read only the existing owner/agent/channel/root binding. Return Release
  from the trusted approval service with Unix expiry and current decision.
  Only the authenticated owner service can make a pending run approved.
  Expired or revoked grants require fresh approval. Never import a chat decision.
* request(origin, method, path, body) invokes the authenticated local
  staging route with server-bound Buzz origin proof. Recheck claim, access,
  binding and active exact approval on every call and effect. POST uses the
  same controller and effects ledger as Paseo. GET reads only recorded status.
  Return only sanitized controller summaries bound to that run and owner.
* On status changes call `progress(bridge, run)`. The route reads all Buzz
  origins admitted by the controller from its durable submissions table.
  Each callback rechecks the binding, access and approval before fetching
  status for that thread. Pending requests receive no callbacks. Coalesce
  repeated status notifications at the source. No callback resubmits a release.

Without these adapters keep ingress disabled. The fixtures model them locally.
From `deploy/order-up`, install `requirements-buzz.txt` in a virtual
environment and run `python -m unittest -v`. The suite requires the
sibling `staging.py` and exercises its SQLite controller with simulated services.

## Durable ingress state: `buzz_store.py`

`Store` implements the bridge's `claim`, `resolve`, `bound_release` and `request_event` on the
controller database, so the host does not have to invent them. Run it on the same database as
the staging controller's `approvals` table, one autocommit connection per thread.

- `claim` inserts the signed event ID once. Replays and concurrent deliveries return False.
- `resolve(origin, scope)` takes one serialized transaction. It reuses an active approval for the
  same owner and exact scope from either client, else a live pending run, else creates one pending
  run. Owners never share runs. One thread binds to one scope; a different scope needs a new thread.
  Revoked or expired approvals are never reused: the same thread gets a new run that needs fresh
  approval. With `None` it only reads this owner, agent, channel and root binding.
- The store never writes `approvals`. Only the authenticated approval service does.
- `request_event` returns the first exact event bound to the thread and run.
  Recording it in the binding transaction keeps a delayed claim from replacing it.

Test: `python3 -B -m unittest test_buzz_bridge test_buzz_store test_buzz_staging` (needs `coincurve`).

## Bridge composition: `buzz_bridge.py`

`Bridge(store, relay, directory, sender, controller)` uses the relay,
directory and private sender provided by the host. The staging controller
adapter supplies `call` and `submission_events`. See the module docstring
for the signatures.

- `accepted` returns only the relay's stored event for that ID. `access` also requires a live local
  delivery to this agent (no shared history, forwards or other audiences) and a current directory
  record that matches owner, agent, channel, human authentication, eligibility and a private channel.
- `reply_private` rechecks access, then sends as the agent to the origin channel and root only.
- `request` refuses unless the event was claimed for this exact origin, access holds, the bound
  release is approved and unexpired, the path is the bound run's, and a POST body equals the bound
  scope. It builds the origin proof itself (entry, owner, agent, channel, root, event, run) and hands
  it to `controller.call`; a non-dict reply or any port error fails closed.

Wired and tested here with fixtures: claim, binding, approval reuse, access/delivery checks, private
reply, proof construction, replay, revoked/expired approvals, partial scope, thread isolation.

## Shared staging route

Pass `StagingRoute(db, controller, issue)` as the Bridge controller. It calls
`staging.release_route` for submissions and status. Use a dedicated
transactional SQLite connection to the same database as Store. Initialize
the controller schema with `staging.initialize`. Do not share Store's
autocommit connection. The approval feed must return None for a pending
decision and raise on service failure. The bridge reads verified decisions
before the first POST. Only the route persists the approved submission.

Register the pending run and exact scope from the trusted store with the
owner approval service. Include the origin tuple
`("buzz", agent_pubkey, channel_uuid + "/" + root_id, first_exact_event_id)`.
The first exact event is scoped to this owner, agent, thread and run. A
clarification or status message cannot stand in for it. A Paseo-only grant
needs explicit authorization for this Buzz origin on the same UUID.

The host's `issue(origin, proof, method, path, body)` must independently
verify the stored signed request and current delivery (proof.event),
binding both to the run and exact call with a scoped credential understood
by controller.authenticate. Never accept a proof from a client. The route
checks the live approval again. Fail closed if any binding is unavailable.

Live use still requires the relay subscription,
directory and atomic private sender, authenticated issuer and approval
registry (including shared UUID allocation), controller services and
progress callbacks. The integration tests use the actual route with fixture
ports in both submission orders. They do not exercise a deployed service.
