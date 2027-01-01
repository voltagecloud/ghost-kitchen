# Remote Agents and Their Management: A Formal Specification

`draft`

Owner-delegated gateway keys let an orchestrator drive the owner’s agents without
holding the owner key. See [Gateway keys](agent-gateway-key.md) for the scoped
grant, membership prerequisites, revocation, and rollout.

## Abstract

This document specifies the protocol by which a Buzz client delegates the
execution of a managed agent to a **remote substrate** — any compute
environment other than the local machine — through a **backend provider
binary**, and specifies the lifecycle contract every provider and every
remotely-run agent must satisfy. It covers three layers:

1. **The provider protocol** — a zero-registration plugin contract between the
   client and any executable named `buzz-backend-<id>`: discovery, the `info`
   and `deploy` operations, payload schema, and the security obligations on
   both sides of that boundary.
2. **The remote lifecycle model** — how a remote agent is started, observed,
   stopped, and reaped, given the deliberate design constraint that **the
   client holds no management channel to the remote process**. Relay
   presence is the sole status signal; shutdown is a relay message; liveness
   bounds are enforced by the agent harness itself, not by the client.
3. **The Kubernetes binding** — the first conforming provider,
   `buzz-backend-kubernetes`, which realizes the contract as a bare Pod
   running the `sprig` image.

We state five invariants — **identity fail-closed**, **no secrets in
configuration**, **presence-is-status**, **at-most-one-live-instance**, and
**intentional-termination-is-final** — and argue each from the protocol
rules.

The reference client was Buzz Desktop, which this fork removed.
`crates/buzz-remote-sessions` keeps the client side of the provider
protocol. Voltage starts remote agents through the Sandbox session manager
(§Relay transport), which runs the Kubernetes provider in-cluster.

A scoping note that governs the whole document: the client is **one
launcher among many**. What makes a process a live Buzz agent is a keypair,
a NIP-OA auth tag, and a relay URL, handed as environment to the `buzz-acp`
harness; anything that can set that environment and exec the harness — a
bash script, a systemd unit, a CI job, or this document's provider protocol
— is a conforming launcher. §Launchers states which obligations bind whom.

As with the git
specification (`git-on-object-storage.md`), naming the trust boundary is part
of the claim: a provider binary is arbitrary code that is handed an agent's
private key, and this document states exactly which properties hold *despite*
that, which hold only if the provider is honest, and which are explicitly the
user's acceptance.

## Scope and Non-Goals

This specification defines **management-plane behavior**: how agents get to a
substrate, how their state is observed, and how their lifetime is bounded. It
deliberately does **not** specify:

- **Agent conversational behavior.** What the agent does with events is
  governed by the ACP harness (`buzz-acp`) and the NIPs it implements
  (NIP-OA, NIP-AE, NIP-AA, …), unchanged by where the harness runs.
- **Malicious-provider containment.** A provider binary receives the agent's
  `nsec` by design — that is its job. The protocol *bounds the client's
  exposure* (discovery-only resolution, output caps, secret redaction,
  anti-secret config validation, an explicit UI trust warning) but cannot make
  a hostile provider safe. Choosing to run a provider is a trust decision the
  UI surfaces to the user; this document does not claim otherwise.
- **Substrate security.** Kubernetes RBAC, namespace isolation, and secret
  encryption at rest are cluster-operator concerns. The Kubernetes binding
  states its residual exposure (§K8s Secrets) rather than claiming isolation
  it does not provide.
- **Liveness of the substrate.** That a pod schedules, that an image pulls,
  that a cluster is reachable — empirical, not formal. The protocol specifies
  only how such failures are *reported* (structured error, redacted,
  fail-closed).

## System Model

Five principals:

- **Client** `D` — the launching app (originally the Buzz Desktop app). Holds
  the agent's identity (nsec in the OS keyring), its configuration record,
  and the only UI. Trusted.
- **Provider** `P` — an executable `buzz-backend-<id>` on `D`'s machine.
  Invoked one process per operation: JSON request on stdin, JSON response on
  stdout, exit code carrying one bit (zero = output trustworthy, nonzero =
  failure regardless of stdout — §Invocation). **Untrusted by `D`** for everything except
  the job it is explicitly given (deploying the agent, which requires the
  key). All of `P`'s output is treated as hostile (§Provider Output).
- **Substrate** `S` — the remote compute environment `P` deploys into (a
  Kubernetes cluster for the binding in this document). Opaque to `D`;
  `D` never talks to `S`.
- **Agent** `A` — a `buzz-acp` harness process (plus the ACP agent under it)
  running on `S`, holding the nsec it was given, connected to the relay.
- **Relay** `R` — the Buzz relay. The *only* channel that connects `D` to a
  running `A`. Everything `D` knows about a live remote agent, it learns
  from `R`.

The defining constraint, stated as a design axiom:

- **(M1) No management channel.** After a successful `deploy`, `D` holds no
  **persistent management session** to `A` on `S`, and the client↔provider
  protocol contains **no substrate API**: no status query, no exec, no log
  fetch, no kill. All post-deploy observation and control flows through `R`:
  status is relay presence (kind:20001), stop is a relay message
  (`!shutdown`), and reconfiguration is a future re-deploy. The reduction M1
  buys is **protocol surface, not credential absence**: ambient substrate
  credentials may well exist on `D`'s machine (the Kubernetes binding uses
  the user's kubeconfig by design), and `D` can always re-invoke `P`. What
  M1 guarantees is that nothing in *this protocol* — its persisted records,
  its wire operations, its stored `backend_agent_id` — constitutes or
  requires a channel to the substrate. The price is the staleness bounds in
  §Presence.

An agent's identity is a Nostr keypair. The **agent record** on `D` carries:
`name`, `relay_url`, the nsec (keyring-hydrated), the NIP-OA `auth` tag
attesting owner authorization, `agent_command`/`agent_args` (the ACP agent the
harness spawns — `goose`, `claude-agent-acp`, `codex-acp`, `buzz-agent`, or
any user-supplied command: this is the **configurable harness** requirement),
effective `system_prompt`/`model`/`provider`, timeout and parallelism knobs,
the `respond_to` gate, merged `env_vars`, and a `backend` discriminator:
`Local` or `Provider { id, config }`.

### Launchers {#launchers}

The five principals above describe the **provider-managed** launch path.
That path is not the definition of a remote agent, and this section states
the actual layering, because the obligations in this document do not all
bind at the same layer. Three contracts, nested:

1. **The agent/harness contract — binds every launcher.** A live Buzz agent
   is a `buzz-acp` process holding a keypair, a NIP-OA auth tag (or resolved
   owner pubkey), and a relay URL, delivered as environment. The relay
   authenticates the keypair and the auth tag — never the launcher. At this
   layer live: fail-closed identity (I1's property, enforced wherever the
   env is assembled), presence publication (I3), owner-verified `!shutdown`,
   and **intentional clean exit is terminal to automatic supervisor
   restart** (I5). A bash script that exports `BUZZ_PRIVATE_KEY`,
   `BUZZ_RELAY_URL`, `BUZZ_AUTH_TAG` and execs the harness is a conforming
   launcher at this layer — today, with no code change.
2. **The provider/deployer contract — binds provider-managed launches
   only.** The two operations (`info`/`deploy`), the reconciliation loop,
   and at-most-one-live-instance *per deploy scope* (I4). Hand-launched
   agents sit outside it by construction: a launcher that bypasses the
   provider protocol takes on the uniqueness discipline itself, exactly as
   the cross-scope boundary in I4 already states. The protocol cannot and
   does not promise a global singleton across unrelated launchers of the
   same nsec.
3. **The binding policy — per substrate.** Fingerprints, fenced deletes and
   409 discrimination, restart-policy selection, the default idle bound,
   and the grace budget are Kubernetes-binding policy (§The Kubernetes
   Binding). A different substrate (the systemd/SSH deployer of PR #3449 is
   the live example) conforms to layers 1–2 and writes its own layer 3; it
   is not "non-conforming" for lacking pods.

The client is therefore one launcher among many, and the provider protocol
is the *client's* door to substrates, not the only door. §Conformance
carries one checklist per layer.

## Invariants

The protocol maintains five invariants. Each is stated with the mechanism
that enforces it and the boundary beyond which it does not hold.

A design obligation governs the whole list: **the complexity budget is
spent in this document, not in the code**. Every guarantee here was chosen
because its enforcing mechanism is one small, boring thing — a refusal at
payload construction (I1), a key-shape validator (I2), an ephemeral event
the agent already publishes (I3), a deterministic name plus one annotation
compare (I4), a timer that fires an existing shutdown channel (I5). The
same rule holds below: the deploy state machine is one loop over seven
ordered rows; the Secret scheme is "unique name, write first, reference
exactly"; GC is one label-select with two filters (annotation, same-clock
age). Where
a richer property would have demanded machinery — Leases, controllers,
ownerReferences, a management channel — the spec either found a
name-and-timestamp argument that makes the machinery unnecessary or
dropped the property and said so (§Non-Goals, M1). A conforming
implementation that is not small is evidence of a spec bug; report it as
one.

- **(I1) Identity fail-closed.** No agent is ever launched with an empty or
  missing private key: whatever assembles the harness environment — client,
  provider, bash script — MUST refuse rather than launch identityless
  (§Launchers, layer 1). In the provider path this is enforced at payload
  construction: if keyring hydration left the nsec empty,
  `build_deploy_payload` refuses (mirroring local spawn's
  `spawn_key_refusal`), so no deploy request is ever emitted with an empty
  key. Boundary: a provider that *discards* the key and launches an
  identityless pod is a broken provider; the payload rule governs what `D`
  sends, not what `P` does with it — which is why the property also binds
  at `P`'s env assembly and at every non-provider launcher.

- **(I2) No secrets in configuration.** `provider_config` — the persisted,
  schema-rendered, UI-visible settings object — MUST NOT carry secrets.
  Enforced by validation: top-level values are scalars, except for the
  named structured objects that a provider schema declares
  (`pod_options`, `identity_policy`); ≤20 fields, ≤64KB; and any key whose
  word-split contains `secret|password|token|key|credential` is rejected.
  Structured objects hold only public, non-secret settings, and their nested
  keys are subject to the same lint, except that a nested field named exactly
  `key` (for example, a Kubernetes toleration key) is allowed. The match is against key *names*, so it is a lint with false
  positives: a field like `ssh_key_path` holds a path, not a credential,
  and is refused anyway — a provider author hitting this MUST rename the
  field (e.g. `identity_file`), not weaken the validator; the rule's job is
  making "put the secret in config" fail closed, and cheap false positives
  are the accepted price. Secrets flow exclusively inside the `deploy` payload
  (`private_key_nsec`, `auth_tag`, `env_vars`), which is never persisted by
  `D` and never rendered. Corollary for providers: cluster credentials MUST
  come from ambient substrate config (e.g. kubeconfig resolution), never from
  `provider_config`.

- **(I3) Presence is the status.** `D` derives a remote agent's live state
  exclusively from relay presence events self-signed by the agent key:
  `online`/`away`/`offline` (kind:20001, ephemeral, WS-published). The
  deployment axis (`deployed`/`not_deployed`, from the stored
  `backend_agent_id`) is bookkeeping, not liveness. Staleness bound: presence
  can be wrong for the window between an abnormal agent death (SIGKILL, node
  loss) and the relay's presence expiry — **180 seconds**
  (`PRESENCE_TTL_SECS`, `buzz-pubsub/src/presence.rs:16`; the vision's
  "a bounded wrong dot, never an indefinite one"), the accepted
  cost of M1. The specific number is a relay-wide constant, not a
  remote-agent choice: #3783 raised it from 90s to keep a three-heartbeat
  expiry window after the desktop heartbeat moved to 60s. What I3 promises
  is that the window is *bounded*, not its width.
  The Kubernetes binding minimizes the *avoidable* part of that window by
  sizing the termination grace period to the harness's full graceful-shutdown
  path (§K8s Grace). Two consequences the bound imposes: (a) the harness's
  presence-suppression knob, `BUZZ_ACP_NO_PRESENCE`, MUST join
  `RESERVED_ENV_KEYS` — locally the knob is cosmetic (the process and UI
  remain visible), but remotely M1 makes presence the *only* signal, so an
  unreserved user env var would convert "wrong for ≤180s" into "wrong
  indefinitely" and silently disarm the one bound in print; (b) presence is
  scoped to a **community**: the relay derives community from its host, so
  the deploy-time `relay_url` binds the body to one community for its whole
  life, and a workspace observing through a different community sees the
  agent offline while a deploy against it correctly no-ops — a known UX
  boundary (the cross-scope boundary I4 admits, seen from the status side),
  stated here so the two honest-but-conflicting readouts are diagnosable.

- **(I4) At most one live instance per agent key per deployment scope.**
  Within one provider's deployment scope (for Kubernetes: one namespace),
  there is never more than one Running instance of a given agent pubkey.
  Enforced by the deploy reconciliation loop (§Deploy State Machine):
  deploy is keyed on the derived pubkey, a live instance maps to strict
  no-op, and — because two deploys can race — create/delete conflicts MUST
  converge (re-read and return the winner) rather than fail; deterministic
  instance naming makes the substrate itself reject a second live instance.
  Boundary: the protocol cannot prevent the same nsec being
  deployed to two different scopes (two namespaces, two clusters, or remote
  + local simultaneously) — the relay tolerates multiple connections per key,
  and preventing this would require the global registry M1 forbids. Deploying
  one key twice is user error with confusing-but-safe results (both instances
  answer), not a safety violation.

- **(I5) Intentional termination is final.** A remote agent **stops when
  told, stays down when it stops, and is never silently resurrected**: an
  instance whose harness is live terminates on owner `!shutdown` or when a
  configured inactivity bound expires, and no supervisor restarts an
  instance that exited *intentionally*. "Final" means **terminal to
  automatic supervisor restart** — the owner may always issue a fresh
  Start; that is resurrection working as designed, not a violation.

  **Lifetime is owner policy, not law.** The inactivity bound is the
  harness's opt-in self-stop (§Auto-Stop, default disabled). An owner may
  always choose **no inactivity bound** — declaring an indefinitely-lived
  agent. How that choice is expressed is per-binding: the Kubernetes
  binding opts in with a 2h schema default because a pod is metered
  compute with nobody watching it, and spells "no bound" as its
  `inactivity_seconds: 0` field (§Pod shape); a hand launcher simply never
  sets the reaper env. Either way it is
  a legitimate, explicit choice, not a conformance failure: the invariant
  was never "every instance terminates" (a continuously active agent is
  intentionally unbounded — that is the product); it is "termination, once
  intended, sticks".

  **Restart policy follows lifetime policy.** The distinction that makes
  indefinite agents safe is *intent vs accident*: dying on purpose
  (`!shutdown`, inactivity reap) is final; dying by accident (node
  eviction, OOM) may restart the body — same key, same agent, the
  resurrection story working *for* the owner. Stated launcher-neutrally:
  **if a supervisor exists, its restart policy MAY revive an abnormal
  death and MUST NOT revive an intentional clean exit.** A launcher with
  no supervisor at all — a hand-launched process on a VPS — satisfies
  this vacuously: nothing restarts anything. How bounded vs indefinite
  lifetime maps onto a concrete supervisor policy is binding policy
  ([L3]), realized and documented by each binding — this binding's
  mapping lives in §Pod shape; a systemd binding's in its unit
  directives. Any revive-on-abnormal-death policy carries a universal
  precondition: the supervisor can distinguish intent from accident only
  if the harness formally promises *clean exit = exit code 0* on every
  intentional path and nonzero otherwise, pinned by test. At `28ae6cd21`
  that property is emergent, not defended (Known Defect 6);
  restart-on-failure before the pinned contract is how a refactor
  silently converts every clean stop into a restart loop with no failing
  test. Ordering is normative: exit-code contract first,
  restart-on-failure second — the identical seam in every supervisor that
  offers the distinction. An always-restart policy remains non-conforming
  at any layer: it resurrects after a *clean* exit, defeating
  `!shutdown`.

  Enforcement: the self-stop lives *inside the harness* (the only place
  that can see activity, per M1) (§Auto-Stop), and each binding makes it
  effective on its substrate by requiring that harness exit terminates
  the substrate's unit of execution (this binding's realization — the
  harness as the container's signal-receiving process — is §Pod shape,
  [L3]) and that any supervisor's restart policy respects intent as
  above.
  Boundaries: (a) the guarantee is conditional on a live harness event
  loop — a wedged process that cannot run its reaper timer cannot reap
  itself, and M1 means nothing else will (the mitigation is the substrate
  operator's, e.g. a namespace-level TTL policy, out of scope per
  §Non-Goals); (b) restart policy prevents resurrection, it does not prove
  process exit; (c) I5 bounds *agent* lifetime, not substrate residue —
  residue (in this binding, a Completed pod object) persists for
  forensics until the next deploy's GC (§K8s GC).

## Provider Protocol

### Discovery

`D` scans, in order: the directory containing `D`'s executable, every
entry of `PATH`, and `~/.local/bin`, for executables named
`buzz-backend-<id>`. The suffix after the prefix is the provider id and MUST
match `[a-z0-9][a-z0-9_-]*`. On Windows, an `.exe`/`.bat`/`.cmd` extension
MUST be stripped before the id is derived (see §Known Defects — as of
`28ae6cd21` it is not, so Windows providers probe but cannot deploy). First
hit per filename wins. Discovery executes nothing.

**Shadowing and invalid candidates are diagnosable, not silent.** First-hit
wins is the right selection rule (it is kubectl's), but kubectl also warns
when a later-PATH plugin is shadowed, and Docker's CLI reports invalid
plugin candidates with reasons. Discovery MUST retain, and the UI and
deploy-time errors MUST be able to surface: the selected binary's full
path, any shadowed candidates for the same id (later-PATH duplicates), and
candidates rejected for malformed names. A deploy error that names which
binary ran answers the first question a user with two copies of
`buzz-backend-kubernetes` will ask. (At `28ae6cd21` discovery records only
the winning path — a desktop change alongside Known Defect 3's.)

**Resolution rule.** Every subsequent operation resolves the provider id
against the *current* discovery set. A stored binary path on an agent record
is a cache, revalidated against both the current candidates and the recorded
id before every use. A record edit can therefore never redirect an operation
to a binary discovery would not have found.

**Pre-secret negotiation gate (normative).** Declaring `protocol_version`
is worthless if nothing checks it before the nsec crosses the trust
boundary — and at `28ae6cd21` nothing does: `provider_deploy` invokes
`deploy` directly, so a stale UI-time probe (or a binary replaced on PATH
since that probe) can receive `private_key_nsec` unchecked (Known Defect
5). The deploy path MUST: resolve the provider id **once**; copy the
resolved candidate into a `D`-owned, private, non-writable **staging
file**, computing its digest during the copy; invoke `info` **on the
staged artifact**; validate an explicit, supported `protocol_version`
(§Info — absence is an error); invoke `deploy` on the **same staged
artifact**; delete it afterward. Staged bytes are what "same executable
identity" means here: the nsec goes to the exact bytes that answered
`info`. Path-plus-metadata comparison (dev/inode, size, mtime) is NOT an
acceptable substitute for this guarantee — unchanged metadata can miss an
in-place content rewrite, and a pathname can be swapped between the check
and the moment `Command` opens it, which is precisely the
check-then-exec race the gate exists to close. A UI-time probe result
MUST NOT satisfy this gate. If a platform makes staged execution
impossible for some provider (e.g. an executable that only runs from its
install location due to relative dependencies or signing constraints),
the implementation MUST NOT silently fall back to metadata and still
claim this gate: it degrades explicitly to *accidental-replacement
detection* (path + file-identity compare), surfaces that weaker level in
the deploy diagnostics, and the spec text for that platform carries the
narrower claim. Remembered digest-based approval (Terraform-lock style)
is a stronger follow-up, not a v1 requirement.

### Invocation

One process per operation. `D` spawns `P` with cwd = the agent workdir,
writes exactly one JSON object to stdin, closes stdin. `P` writes exactly one
JSON object to stdout and exits. Requirements on `D` (all implemented):

- Bounded reads: stdout capped (1MB), stderr capped (64KB), no `read_to_end`
  on pipes a daemonizing child could hold open; deadline polling with
  `try_wait`.
- **Non-zero exit is failure even if stdout parsed.** Partial output from a
  crashed operation is never trusted.
- `{"ok": false, "error": …}` is the in-band failure form. A refusal the
  client can act on also carries `"code": "<snake_case>"` (§Sandbox error
  codes). `D` branches on `code`, never on the `error` text; a response
  without `code` is a generic failure.
- **Environment**: `P` inherits `D`'s environment. On macOS a GUI launch
  means launchd's minimal PATH; providers whose substrate credentials invoke
  helper binaries (kubeconfig `exec` plugins) MUST self-augment their PATH
  (§K8s Auth) rather than assume a login shell.

### Provider Output Is Untrusted

Everything `P` emits — stderr, error strings, the response object — is
scrubbed before storage or display: every value from the request's
`env_vars` (longest-first, length ≥4) and every `nsec1…`/`sprt_tok_…` token
is redacted. Rationale: `P` legitimately holds secrets during deploy; `P`
echoing them (in a stack trace, a kubectl error, a debug line) must not
propagate them into `D`'s persisted `last_error` or logs.

### `info`

```
request:  {"op": "info", "request_id": "<uuid>"}
response: {"ok": true, "name": str, "version": str,
           "protocol_version": int, "description": str,
           "config_schema": <JSON Schema>}
timeout:  10s
```

The additive `ops: [str]` field lists provider capabilities within protocol
version 1. Providers that omit it support only `info` and `deploy`.
The Kubernetes provider advertises `info`, `deploy`, `stop`, and `recover`.
`recover` means that `deploy` accepts `provider_config.sandbox.recovery`;
it is a capability marker, not a separate request operation. A client
shows session controls only when `ops` contains `recover`.

`version` is the provider's *software* version — useful in error reports,
useless for compatibility. `protocol_version` (this document: `1`) is the
wire-contract version, following the pattern Docker's CLI plugins
(`SchemaVersion`) and HashiCorp go-plugin (negotiated protocol version) both
converged on: `D` rejects a provider whose `protocol_version` it
does not speak, with an error naming both versions and the binary path,
instead of failing later inside a half-understood `deploy`. A missing
`protocol_version` is an **error, not a presumed `1`**: there is no
deployed provider population to grandfather, and a gate that infers
compatibility for exactly the class of binary that never declared any
defeats its own pre-secret guarantee (§Discovery). Fail closed — it is
also simpler: no migration clock, no "major cycle" to define.

`config_schema` drives the UI form: `properties[*].default` prefill,
string/number/boolean coercion, `required` gating. A provider MAY compute
defaults freshly per call (the Kubernetes binding generates a random
namespace default this way — §K8s Namespace). The schema's fields are
subject to I2 validation when the user's values come back in `deploy`.
For a deferred thread scope, `x-buzz-ui-type: "boolean"` tells the client to
store an enable/disable setting. Launch replaces that setting with the bound
scope object. The JSON Schema still describes the provider's accepted wire
values: `false` or an object with `channel_id` and `thread_root`.

### `deploy`

```
request:  {"op": "deploy", "request_id": "<uuid>",
           "agent": <payload>, "provider_config": {…}}
response: {"ok": true, "agent_id": str}
timeout:  600s
```

The agent payload (field list per
`commands/agents_deploy.rs: deploy_payload_json` at `28ae6cd21`; the
`launch` block is a normative addition not yet emitted — Known Defect 3):

| field | meaning |
|---|---|
| `name` | display name |
| `relay_url` | concrete WS URL (workspace fallback materialized — the remote side has no workspace notion) |
| `private_key_nsec` | **the identity** (I1: never empty) |
| `auth_tag` | NIP-OA owner attestation |
| `agent_command`, `agent_args` | the ACP agent under the harness (configurable-harness support). At `28ae6cd21` these are raw record bytes — see Known Defect 3: the normative source is the resolved descriptor in `launch` |
| `system_prompt`, `model`, `provider` | effective values, live-persona-first resolution |
| `turn_timeout_seconds`, `idle_timeout_seconds`, `max_turn_duration_seconds` | harness timeout knobs |
| `parallelism` | concurrent-turn bound |
| `respond_to`, `respond_to_allowlist` | inbound author gate |
| `env_vars` | merged user env: global < persona < agent |
| `launch` | **normative addition** (§Launch data): the client-resolved launch contract — `command` (name, not path), normalized `args`, layered `env`, overridable `policy_env`, and `owner_pubkey` |

**Reserved-key rule (normative for providers).** `D` strips
`BUZZ_PRIVATE_KEY`, `NOSTR_PRIVATE_KEY`, `BUZZ_AUTH_TAG`, `BUZZ_RELAY_URL`,
and the other reserved keys from `env_vars` before merge. A provider MUST
construct the agent environment's identity variables from the **top-level**
payload fields (`private_key_nsec` → `BUZZ_PRIVATE_KEY`/`NOSTR_PRIVATE_KEY`,
`auth_tag` → `BUZZ_AUTH_TAG`, `relay_url` → `BUZZ_RELAY_URL`); reading
`env_vars` for them yields an identityless agent. A related hardening `D`
performs is part of the contract's rationale: env keys are validated as
POSIX-shaped names before merge, because a key like `BUZZ_AUTH_TAG=x`
smuggled through `Command::env` would bypass the reserved-key strip
entirely. A provider materializing `env_vars` into a substrate object
(e.g. a Kubernetes Secret) MUST likewise never let a user-supplied key
collide with or reconstruct a reserved key.

`agent_id` is `P`'s stable handle for the deployment (the Kubernetes binding
returns the pod name). `D` stores it as `backend_agent_id`; its presence is
the `deployed` axis of I3.

### `stop`

```
request:  {"op": "stop", "request_id": "<uuid>",
           "agent": <payload>, "provider_config": {…}}
response: {"ok": true, "agent_id": str, "state": "ending" | "ended" | "absent"}
timeout:  600s
```

`stop` ends one Agent Sandbox session (§Sandbox lifecycle). The request is
the `deploy` request with a different `op`. `provider_config.sandbox` and an
approved `identity_policy` are required, and the provider checks them before
it contacts the cluster. `stop` refuses a `recovery` field. `ending` means
the provider suspended the session and the reaper will record it as ended;
`ended` and `absent` mean that there was nothing to stop. `stop` is for a
wedged session: the normal stop is still `!shutdown` (§Stop and Delete),
because only the harness can drain turns and save a checkpoint first.

**There is no `undeploy` op in v1.** `stop` ends a Sandbox session but
keeps its record; it does not delete an agent. Deletion of a remote agent
from `D` orphans the substrate objects; the UI therefore requires an explicit
`force_remote_delete` confirmation, and the binding's GC + I5 bound the
orphan's cost (the agent self-stops; the pod residue is reaped on the next
deploy of the same key, or manually).

### Launch data (`launch`) {#launch-data}

Reproducing the local spawn's launch semantics requires state only the
desktop can resolve: the runtime-metadata table (`model_env_var`,
`provider_env_var`, `provider_locked`, `default_env` —
`discovery.rs:75-207`), the six-layer env resolution, harness-definition
command/args fallback, team instructions, session title, the respond-to
gate's legacy owner fallback, and the mesh rewrite. A provider MUST NOT
reimplement that derivation — it would be a second copy of desktop runtime
discovery, drifting from the first. Instead the payload carries a typed
`launch` block that `D` resolves with **the same code paths as local
spawn**, and the provider applies it mechanically.

```
"launch": {
  "command":      str,          // command NAME (e.g. "goose"), never a host path
  "args":         [str],        // normalized args, definition fallback applied
  "env":          {str: str},   // layered env: baked → runtime metadata →
                                // definition → global → persona → agent
                                // (resolve_effective_harness_descriptor)
  "policy_env":   {str: str},   // overridable behavior defaults (tier 1, below):
                                // runtime default_env (e.g. GOOSE_MODE=auto),
                                // BUZZ_ACP_RELAY_OBSERVER, BUZZ_ACP_LAZY_POOL=true,
                                // BUZZ_ACP_SESSION_TITLE (resolved),
                                // BUZZ_ACP_TEAM_INSTRUCTIONS, BUZZ_ACP_MODEL,
                                // MCP_HOOK_SERVERS=* (mcp_hooks runtimes only)
  "owner_pubkey": str | null    // resolved workspace owner (hex) — legacy
                                // BUZZ_ACP_AGENT_OWNER fallback, non-secret
}
```

`launch.command`/`launch.args` come from
`resolve_effective_harness_descriptor` (`readiness.rs:125`) — the same
resolver local spawn uses — which fixes two silent divergences the raw
record fields carry: a persona-derived `agent_command` is a blank record
byte, and definition-provided `agent_args` are lost when the instance's own
args are empty. `launch.env` is that descriptor's layered env, which is
where per-runtime model/provider injection lives (`GOOSE_MODEL`/
`GOOSE_PROVIDER` for goose; nothing for `provider_locked` runtimes like
Claude; `BUZZ_AGENT_MODEL`/`BUZZ_AGENT_PROVIDER` for buzz-agent). A fixed
`provider → BUZZ_AGENT_PROVIDER` mapping is wrong for three of the four
built-in runtimes and is why this block exists.

**What `policy_env` carries — and deliberately does not.** Its irreducible
wire fields are exactly three scalars plus the metadata-derived defaults —
plus the four record-derived behavior knobs that would otherwise be
mis-tiered (below):

- `BUZZ_ACP_TEAM_INSTRUCTIONS` — the only truly non-reconstructible policy
  value: `effective_team_instructions` (`spawn_hash.rs:41-52`) needs the
  desktop's `TeamRecord` store, which no pod can reach.
- `BUZZ_ACP_SESSION_TITLE` — sent **resolved** (`resolve_session_title`,
  `runtime/metadata.rs:45`), not as its `display_name`/`name` inputs. The
  resolution strips control characters, and that property transfers: an
  interior NUL fails a local spawn at the env boundary, and would make the
  Kubernetes apiserver reject the whole pod spec — a rename must degrade,
  not turn into a deploy failure.
- `owner_pubkey` (block-level, not env) — the respond-to gate is otherwise
  fully reconstructible from payload fields (`build_respond_to_env`,
  `runtime.rs:380-421`); this is its one irreducible input.
- Runtime `default_env` (e.g. `GOOSE_MODE=auto`) — computed **from the
  runtime metadata table only, unconditionally**. The local spawn applies
  each default only `if std::env::var(key).is_err()` (`runtime.rs:733-737`)
  — a test of the *desktop's own* ambient environment. That makes "the
  resolved local env" not a pure function of the record; serializing it
  verbatim would bake a host accident into the pod. Launch data MUST be
  computed from record + config alone.
- `BUZZ_ACP_LAZY_POOL=true` — a **deliberate pick, not a transcription**:
  the two local paths disagree (manual Start is eager, `runtime.rs:1001`;
  launch restore is lazy, `restore.rs:333`, precisely to avoid "N idle
  brains on every launch"). Remote pods take the lazy arm: an idle LLM pool
  in a cluster is billable waste with no user watching it warm up.
- `MCP_HOOK_SERVERS=*` when the resolved runtime has `mcp_hooks`
  (`runtime.rs:594-598`; buzz-agent only at `28ae6cd21`) — gates the
  `_Stop`/`_PostCompact` hook tools.
- `BUZZ_ACP_SYSTEM_PROMPT`, `BUZZ_ACP_IDLE_TIMEOUT`,
  `BUZZ_ACP_MAX_TURN_DURATION`, `BUZZ_ACP_AGENTS` — resolved by the desktop
  from the record's `system_prompt` / `idle_timeout_seconds` /
  `max_turn_duration_seconds` / `parallelism` (each omitted when null,
  matching the local spawn's conditional emission). `BUZZ_ACP_AGENTS` is
  the **effective** parallelism: `min(record.parallelism, harness_cap)`
  where the cap is harness-specific (e.g. OpenClaw is capped at 5). These
  are **tier-1 control-plane** keys: `BUZZ_ACP_AGENTS` is in
  `RESERVED_ENV_KEYS` (`env_vars.rs`) so the desktop-resolved effective
  value cannot be overridden by a definition env var; the others are
  tier-1 by local fact (written before the user env layer). A provider
  that independently mapped the top-level payload copies after `launch.env`
  would invert the precedence for those remaining keys — the structured
  field silently defeating an override that works locally — which is why
  the provider MUST NOT remap them (§Entrypoint mapping table).

`BUZZ_ACP_DEDUP` and `BUZZ_ACP_MULTIPLE_EVENT_HANDLING` are **deliberately
unset**: the local spawn writes `queue`/`steer` (`runtime.rs:730-731`), and
those are exactly the harness's clap defaults (`config.rs:344,356`) — a pod
that omits both is behaviorally identical, and adding rows for them would
imply a divergence that does not exist. `BUZZ_MANAGED_AGENT` is likewise
deliberately absent remotely: it brands local harness processes so the
desktop's orphan sweep and instance reaper can prove ownership by scanning
process env (`orphan_sweep.rs`, `instance_reaper.rs`) — there is no local
process to sweep.

**Environment precedence (normative) — three tiers, later wins:**

1. **Overridable behavior defaults** — `launch.policy_env`. Most keys here
   are deliberately non-reserved (`env_vars.rs` documents the narrow set
   that IS reserved): power users may bypass the dedicated UI fields for
   system prompt, model, idle timeout, etc. Locally the user env is written
   after them (`runtime.rs:860` and its comment). A policy-wins order here
   would make remote agents ignore overrides local agents honor.
   **Exception — `BUZZ_ACP_AGENTS`:** this key IS reserved
   (`env_vars.rs:RESERVED_ENV_KEYS`) so the desktop-controlled effective
   parallelism (applying any per-harness cap) cannot be bypassed by a
   user-supplied definition env var. The reserved-key strip removes any
   user copy before serialization, so the tier-1 value survives.
2. **User/layered env** — `launch.env`. User `env_vars` need no separate
   slot: the descriptor's layering already merged them (global < persona <
   agent), so a provider applies `launch.env` and MUST NOT re-merge the
   legacy `env_vars` field on top.
3. **Authoritative** — unoverridable at every layer, written last and
   backed by the reserved-key strip: the identity variables from top-level
   payload fields (§Reserved-key rule), the respond-to gate values,
   `BUZZ_ACP_AGENT_OWNER`, the inactivity bound, `BUZZ_ACP_MCP_COMMAND`,
   and `BUZZ_MANAGED_AGENT_START_NONCE`. For the nonce, the provider MUST
   set it to the attempt's **generation token** (§K8s Secrets): the harness
   stamps it into every observer lifecycle frame (`buzz-acp/lib.rs:1501`),
   so the Secret generation and the lifecycle correlator become one
   identity instead of an empty string.

**Host-resolved values MUST NOT be forwarded and MUST be re-derived
in-image.** The local spawn sets several variables to absolute paths on the
desktop's filesystem; forwarding them into a container is a guaranteed
failure. The provider/image re-derives:

- the harness and agent binaries: `launch.command` is a *name*, resolved
  against the image's own `PATH` (`BUZZ_ACP_AGENT_COMMAND`), and
  `BUZZ_ACP_MCP_COMMAND=buzz-dev-mcp` likewise;
- `CLAUDE_CODE_EXECUTABLE` — a `resolve_command()` host path
  (`configure_runtime_cli`, `runtime.rs:424-446`), same class as the
  command paths: image-local resolution or unset;
- `PATH` itself (the desktop's augmented PATH is meaningless in the image);
- git credential/signing helper locations — the relay-URL *scoping* of the
  credential config is normative (never a global helper), the helper *path*
  is image-local (§Image);
- `BUZZ_ACP_SETUP_PAYLOAD` is desktop-computed readiness state and MUST NOT
  appear in a remote pod.

**Owner resolution (normative):** the provider MUST have either a non-null
`auth_tag` (→ `BUZZ_AUTH_TAG`) or a non-null `launch.owner_pubkey`
(→ `BUZZ_ACP_AGENT_OWNER`) before any mutation; if both are null it MUST
refuse the deploy. Without an owner the harness cannot match `!shutdown`
(`buzz-acp/src/lib.rs: resolve_agent_owner`, main-loop owner check) and the
agent answers its own stop command conversationally — §Stop would be
describing a mechanism that does not work. `BUZZ_ACP_AGENT_OWNER` is a
reserved key, so this value can only arrive as authoritative launch data,
never through user env.

**Buzz shared compute (relay-mesh) is non-deployable, and this is forced,
not chosen.** The mesh rewrite resolves to an OpenAI-compatible transport at
`http://127.0.0.1:9337/v1` (`relay_mesh.rs: RELAY_MESH_API_BASE_URL`) — a
loopback proxy on the desktop. Serializing that policy into a pod points the
agent at its own localhost, where nothing listens. `D` already rejects
mesh-configured creates on non-local backends
(`agents.rs: normalize_relay_mesh`); the deploy path MUST equally fail
closed — before any mutation — when the effective provider resolves to
`relay-mesh`, rather than passing `relay-mesh` through as if it were a
runtime provider. Remote mesh transport is a possible v2 (an in-image mesh
client), not a v1 silent breakage.

**The governing invariant:** a remote agent's environment differs from the
same record's local spawn **only where the substrate forces it** (paths,
PATH, readiness). Anyone adding a local behavior knob adds it to the shared
resolver, and both spawn paths inherit it; there are not two derivations to
keep in sync.

### Deploy State Machine

`start` on any non-Local agent unconditionally issues `deploy` — the client
does not track substrate state (M1). Deploy is therefore **not** "create": it
is *converge to at-most-one-live-instance* (I4), implemented as a
**reconciliation loop** keyed on the agent's identity within the provider's
scope.

**Step 0 — derive and verify identity.** The payload carries the nsec, not
the pubkey. Before any substrate read or mutation, the provider MUST parse
`private_key_nsec` and derive the public key from it; a malformed or
undecodable key is an immediate in-band error. Every selector, name, and
comparison below uses the *derived* pubkey — never a caller-supplied one.

**Step 1 — select and authenticate candidates.** Candidate objects are
selected by the (truncated) identity label, then each candidate's
**full-pubkey annotation MUST be compared against the derived pubkey**
before it is treated as belonging to this agent. Truncated selectors are
collision-*resistant*, not collision-*free*: the annotation check is what
makes them safe. An object whose annotation does not match MUST NOT be
no-op'd against, deleted, GC'd, or have its Secret touched; the provider
MUST either ignore it or fail with an explicit collision error. Only
annotation-verified objects proceed.

**Auto-repair is fenced to Buzz-authored, positively identified residue
(normative).** The destructive rows below (delete residue, replace a
never-started body, GC a Secret) are legitimate *only because* every object
they touch carries positive **protocol ownership evidence** — and identity
evidence alone is not ownership evidence. The identity label, the
full-pubkey annotation, and the create-intent fingerprint prove "matches
our schema for this public identity"; all three are public, so any cluster
writer can reproduce them on an object this provider never created. Every
object this provider creates therefore also carries an explicit
management marker — `app.kubernetes.io/managed-by: buzz-backend-kubernetes`
plus a binding schema-version label (§Pod shape) — and **no destructive
repair or GC action fires unless the marker is present**, on top of the
annotation check and the UID+`resourceVersion` fence every delete already
requires. This is protocol evidence, not cryptographic proof: a cluster
writer can forge metadata by definition, and an actor with write access to
the namespace can already delete the pod outright — the marker's job is
making *accidental* schema collisions and third-party objects fail closed,
not defeating a hostile admin. The vision's rule that a never-started body
is substrate-operator residue survives with one qualifier: *Buzz-authored*
create-state (a Secret our provider wrote, a pod carrying our verified
annotations and marker) is the reconciler's to clear, because it is state
the user cannot reasonably clear themselves; *substrate* wreckage —
anything unowned, unmarked, unannotated, or ambiguously identified — still
fails closed to the operator. A provider that cannot positively identify an
object as its own output does not repair around it; it reports it.

**Step 2 — reconcile.** Ordered rules, evaluated against the verified
observation; on any conflict, *re-enter from step 1* rather than fail:

| observed | action | rationale |
|---|---|---|
| instance marked for deletion (`deletionTimestamp` set, any phase) | wait for actual disappearance, then re-enter | the user pressed Start and the old instance is unrecoverable; returning the dying instance's id records a success that evaporates. **Note: in Kubernetes there is no `Terminating` phase — a pod being gracefully deleted stays in phase `Running` for its whole grace period.** The deletion mark MUST be checked *before* phase, or this row is mistaken for the no-op row |
| no instance | create, then verify startup (below) | first deploy / after GC |
| terminated (Succeeded/Failed) | delete residue, wait for disappearance, re-enter (→ create) | the **normal restart path**: how a user revives a reaped or shut-down agent |
| live and **started** (harness container running) | **strict no-op; return existing `agent_id`** | Start must never silently kill a live agent mid-turn; "already running" is the honest answer, consistent with I3 |
| exists but **never started**, provably non-recoverable — referenced Secret confirmed absent (by a consistent read, below), or invalid image reference | delete (preconditioned, below), wait for disappearance, re-enter (→ create) | a pod whose harness never ran is not a live agent: nothing can be killed mid-turn (I3), it never held the identity (I4), auto-stop cannot bound it (I5's reaper lives in the harness), and no-op'ing it would return a permanently inert instance as success on every future Start. "Provably" means the provider verified the referenced object's absence or the spec-level defect itself — never a reason string alone |
| exists, **never started**, recoverable, **fingerprint matches** current desired create intent (below) — self-healable startup states: `Unschedulable` (scale-from-zero autoscaling), image pull / `ImagePullBackOff`, transient `CreateContainerConfigError` | observe until started or the operation deadline expires, then return the latest redacted condition — **never delete, on this call or any later one** | these states routinely self-heal — an autoscaler provisions the node, the pull retries, the kubelet re-resolves the Secret (it retries a never-created container regardless of `restartPolicy`). And recoverable-timeout MUST stay observational *across calls*: any finite pod-age threshold can collide with the cluster's own pod-age thresholds (Cluster Autoscaler's `--new-pod-scale-up-delay` / per-pod `pod-scale-up-delay` annotation — the FAQ's example is `"600s"`), and delete-recreate resets exactly the age the autoscaler keys on, converting a slow cold start into a livelock in which every individual decision is correct. A later deploy re-reads: started → strict no-op; still recoverable and same intent → observe under the new call's deadline without resetting pod age; provably non-recoverable → the non-recoverable row. Repeated **identical** Starts can therefore never delete anything, whatever the pod's age — a genuinely slow cluster persists until it heals or an operator acts, and M1 already makes substrate residue the operator's boundary |
| exists, **never started**, recoverable, **fingerprint differs or absent** — the recorded create-intent fingerprint does not match what *this* deploy would create | delete (preconditioned, below), wait for disappearance, re-enter (→ create) | this is not the same generation the user is waiting on — it is a pod built from configuration the user has since *changed*, and without this row the change can never materialize: the pod name is deterministic, GC only reaps terminated pods, Stop needs a live harness, I5's reaper lives in the harness, and there is no `undeploy` — so a never-started pod wedged by its own config (a `memory_request` no node satisfies, a quota-blocked namespace) would swallow every future edit while reporting only "startup not confirmed", indistinguishable from a slow cluster. A change to the configured image digest changes the fingerprint. A **started** pod is never touched by this row: live → strict no-op regardless of divergence (edits reach it via the documented next-generation consequence) |

**Startup is part of create — phase is not readiness.** `Pending` (and even
`Running` at the pod level) does not mean the harness started: a pod can sit
in `ImagePullBackOff`, `CreateContainerConfigError` (e.g. a missing
`envFrom` Secret), or unschedulable `Pending` forever, and I5's inactivity
reaper cannot bound a harness that never began. Therefore `deploy` MUST NOT
report success at pod acceptance: it succeeds only when the harness
container has actually started (container `state.running`), bounded by the
operation deadline. On failure or deadline expiry it MUST return an in-band
error carrying the actionable condition (the container waiting `reason` /
pod condition), not a generic timeout. "Live" in the no-op row above means
**started**, for the same reason — this is the lesson ephemeral-runner
controllers learned upstream (inspect container state, not pod phase).
Classification MUST combine container state, pod conditions,
referenced-object existence, and the recorded create-intent fingerprint —
**reason strings alone are not a
stable fatality taxonomy**, and pod age is never one (age triggers nothing
destructive; see the recoverable rows and the controlled-view rule below).
In particular, `Unschedulable` is not fatal: a
scale-from-zero pod reports it while the autoscaler provisions capacity,
and the kubelet retries a container that never got a container status
regardless of `restartPolicy: Never` (`ShouldContainerBeRestarted` returns
true for a nil status *before* the restart-policy check —
`kubelet/container/helpers.go`), which is exactly why a briefly-missing
Secret self-heals. `restartPolicy: Never` suppresses restarting a container
that ran and died; it says nothing about one that never started.
A consequence to state plainly: once success includes container start, the
600s operation deadline **is** the cold-start budget — image pull on a
fresh node, scale-from-zero scheduling, all of it. But the deadline bounds
**how long one Start waits synchronously**, nothing more. Deadline expiry
on a still-progressing startup is reported as "startup not confirmed within
the deadline", and MUST NOT trigger cleanup or forced recycle — on this
call *or any later one* (the recoverable rows above — what replaces a
never-started pod is a *config change*, never a deadline): the next deploy's
reconciler observes whatever the startup became and takes the matching row,
preserving the pod's `creationTimestamp` for whatever cluster machinery
keys on it. Whether ten minutes fits the intended cluster class is a
product ruling,
not a correctness one.

**One create attempt per call (normative).** The replacement rows above —
terminated, never-started provably broken, never-started divergent — exist
to clear residue from a *previous* life. Once a deploy call has created its
own pod, a classification that would replace that pod means the attempt this
call just made has already failed: the harness started, rejected its
configuration, and exited (the deterministic startup failure), or the pod
was proven broken. Re-running the identical create against the same cluster
inside the same call cannot produce a different outcome; what it produces is
a hot delete/mint/create cycle every poll interval for the whole operation
deadline, one immutable Secret per cycle (measured live: 107 Secrets in a
single 600s call), every one younger than §K8s GC's orphan age gate — a
bounded-call resource DoS and nsec-bearing-Secret amplifier. A binding MUST
NOT delete-recreate a pod created by the same deploy call: it MUST return
the in-band error carrying the latest condition (for a terminated container,
the exit code and reason — never the terminated `message`, which is
process-composed output under the same redaction rule as pull messages).
The failed attempt's pod and Secret are deliberately left in place: the pod
is terminated, so the *next* Start's preflight GC collects the pod and its
referenced Secret together before that call's own single attempt — retry is
thereby gated on fresh owner intent, and litter is bounded at one pod plus
one Secret per press, not per poll. This bounds attempts, not observation:
the recoverable rows still observe a slow startup for the full deadline, and
residue from previous lives is still replaced exactly once on the way to
this call's attempt.

**Destructive decisions come from views you control — reads and writes
both (normative).** This is one rule with three instances, stated once so
nobody optimizes an instance away. §K8s GC's same-clock rule is the time
instance. The other two live here:

- *Reads*: every read whose result can authorize a deletion — the
  Secret-absence confirmation above, and the candidate list the GC pass
  filters — MUST use most-recent semantics (`resourceVersion` **unset**,
  a quorum read). `resourceVersion: "0"` is served from the watch cache,
  which the Kubernetes API contract explicitly allows to be much older
  than anything the client has already observed; a stale
  Secret-absence read would delete a pod whose Secret exists and whose
  container was about to start — the GC race again, arriving through read
  consistency instead of a clock.
- *Writes*: a fresh read is necessary but not sufficient — the kubelet can
  start the container between observation and delete. Every DELETE
  authorized by a classification MUST carry `preconditions.uid` **and**
  `preconditions.resourceVersion` from that exact observation
  (`metav1.Preconditions` supports both), making the edge a
  compare-and-delete. A failed precondition is neither an error nor
  permission to retry the delete: re-enter from step 1 and classify the
  object that exists now. The full-pubkey annotation check remains — the
  precondition pins *when*, the annotation pins *whose*.

**The 409 discriminator is `Status.reason`, never the status code
(normative).** Two rules in this section require *opposite* actions on
the same HTTP status: a failed delete precondition and a create-conflict
are **both 409** (`NewConflict` and `NewAlreadyExists` each carry
`Code: http.StatusConflict` — `apimachinery/pkg/api/errors/errors.go`).
The discriminator is the Kubernetes API `Status.reason` field:
`Conflict` → abandon the delete and re-enter from step 1;
`AlreadyExists` on create → the convergence rule below (clean up only the
losing attempt's Secret, re-read, adopt the winner). An implementation
that branches on the code alone will eventually take the adoption path on
a failed delete or vice versa. This does not contradict the
reason-strings warning above: API `Status.reason` is a machine-readable
contract token defined by `metav1.Status`; *container waiting* reasons
are kubelet-produced strings with no such contract — the spec distrusts
the latter, not the former.

**Create-intent fingerprint (normative).** The divergence discriminator
in the never-started rows is a recorded annotation,
`sandbox.voltage.cloud/create-intent`, written at pod create — the same shape as
the image-reference and pubkey annotations the pod already carries. Its
value is an **unkeyed SHA-256** over a canonical serialization of the
provider's **non-secret create-intent template**, computed *before* the
create call. The scope rule that makes a plain hash safe: the input
covers exactly the provider-controlled fields that can affect scheduling
or container creation — resolved image reference, resource
requests/limits, service account, PodSpec command/args, volumes/mounts,
security context, and the provider's other pod-shape knobs — and **never
Secret data or attempt identity**. Secret *values* cannot cause the
never-started wedge this discriminator exists to clear (scheduling reads
pod fields, not Secret values; a bad launch value produces a started
container that fails at the relay — a different row), so hashing them
buys nothing and a plain hash over low-entropy secrets published in a
world-readable annotation would be a dictionary oracle; excluding them
removes the oracle and with it any need for an HMAC key or nsec-derived
key material. Two normalization requirements, or every attempt diverges
by construction: the per-attempt Secret *name* in `envFrom` MUST be
replaced by a fixed placeholder (or the pre-binding template serialized
instead of the concrete PodSpec), and API metadata / server- and
admission-produced output (UID, `resourceVersion`, timestamps, defaulted
fields, the fingerprint annotation itself) is excluded structurally —
the serializer never sees it, an invariant checkable by inspection.
Comparison is always recorded-annotation vs freshly-computed intent,
**never** a diff against the live pod spec: admission defaulting and
mutation would make every pod look divergent, which is why the
fingerprint is computed pre-create. A missing referenced Secret stays
handled by the most-recent absence check (the non-recoverable row), not
by fingerprint divergence; and divergence authorizes deletion only
through the never-started recoverable row — a started pod is strict
no-op whatever its fingerprint says.

**No-op means zero mutation.** The live-instance row MUST NOT replace or
patch the Secret, patch metadata, or delete anything belonging to the
observed live generation. Configuration and environment edits apply only to
the *next* fresh generation (see the documented consequence below).

**Conflicts converge, never fail.** Two provider processes can concurrently
observe "no instance" or "terminated" — the deterministic instance name
prevents two live instances, but one caller loses the race. The provider
MUST treat create-conflict (already exists) by re-reading and, if the winner
is an annotation-verified live instance, returning it as the no-op row
would — cleaning up only its own losing attempt's residue, never the
winner's (the Kubernetes binding makes this concrete via per-attempt Secret
names, §K8s Secrets); it MUST treat delete-not-found as success; and it
MUST loop until a
stable outcome or the operation deadline (600s) expires. One deliberate
asymmetry: the **create loser does not apply the fingerprint-divergence
row to the pod that just beat it**, even when the winner's fingerprint
differs from its own intent — it adopts or reconciles the elected winner.
Two contenders with different payloads would otherwise ping-pong deletes
through the conflict path. A *subsequent* deploy that walks in and
observes that never-started divergent winner replaces it normally.
Without this rule,
"two deploys return an `agent_id`" (the idempotency claim below) is false
under concurrency.

**Documented consequence.** Because live → no-op, configuration edits to a
running remote agent do not take effect until it next exits (unlike local
agents, which re-resolve on every spawn). This is an accepted v1 tradeoff;
a deliberate "recycle" affordance (stop-then-start) is the v2 path to
immediate application. [DECISION E, ruled: per-binding policy — this
binding keeps no-op; the universal property is that no sequence of Starts
yields two live instances in one scope.] Note the asymmetry is deliberate and points the
right way: an edit *cannot* reach a started pod until it exits, but it
*can* reach a never-started one immediately (fingerprint divergence) —
the never-started pod is the one the user is editing *because* it did not
start.

Idempotency in the protocol sense: any number of concurrent or sequential
`deploy`s with the same payload converge to one live instance, and every
non-erroring call returns an `agent_id` naming it; no sequence of `deploy`s
can yield two live instances in one scope.

### Stop and Delete

- **Normal stop** is not a provider operation. `D` publishes `!shutdown` mentioning
  the agent on `R`; the harness verifies the sender is the owner and exits
  through its graceful path: agent-pool shutdown, drain of in-flight turns,
  publish presence `offline`, close relay connection. **The spec does not
  derive an upper bound for this path from its segment timeouts, because
  review proved that arithmetic wrong twice**: the visible constants (30s
  drain, 2s presence, 5s relay close) omit terms that are *variable*, not
  constant — at `28ae6cd21` the post-drain reap segment
  (late-arriving reap `lib.rs:2664`, idle-slot reap loop `:2670`, respawn
  drain `:2684-2688`) runs *outside* the 30s drain timeout (opened at
  `:2636`, closed at `:2657`) and serially awaits a 5s post-SIGKILL wait
  per occupied pool slot (`acp.rs:436`). **That segment alone can reach
  `30 + 5×parallelism + 7` — ~87s at the desktop's default parallelism
  of 10** (`DEFAULT_AGENT_PARALLELISM`, `types.rs:814`; lowered from 24 by
  #3038), ~197s at the harness cap of 32 (`config.rs:293`) — already
  exceeding a 60s grace. And it is a *lower* bound on the tail, not the
  worst case: the same path runs earlier segments before the prompt drain
  even opens — a separate 30s wake-task drain (`:2612`) followed by
  serial shutdown of any awakened pools (`:2620-2624`), whose per-slot
  `acp.shutdown()` loop (`:3747-3751`) has no timeout of its own. The
  total tail is not bounded by today's segment timeouts at all.
  The requirement is therefore stated as a budget, not a sum (Known
  Defect 7): **the harness MUST bound its total shutdown tail — every
  post-signal segment, including per-slot reaping — under one shared
  deadline no greater than the declared grace budget**, and the budget
  MUST include a **reserved finalization slice** held back for presence
  `offline` publish and relay close, **no smaller than those finalizers'
  declared bounds — currently 2s + 5s = 7s** — which child cleanup may
  never consume: child reaping degrades first (skip remaining per-slot
  waits, force-kill), because a shared deadline without the reservation
  can legally spend the entire budget reaping children and hit SIGKILL before the
  one action the grace period exists to protect. The binding declares the
  budget (§K8s Grace: 300s); anyone re-deriving "~37s" from the segment
  constants is reading numbers without their variables.
- **Agent Sandbox sessions** stop the same way: `!shutdown` lets the harness
  drain and save its workspace checkpoint. A session that does not respond
  can be ended with the provider `stop` op, which suspends the Sandbox. The
  controller then deletes the Pod with `SIGTERM`, so the harness still gets
  its checkpoint window. Neither path restarts the session (§Sandbox
  lifecycle).
- **Delete** with a live `backend_agent_id` requires `force_remote_delete:
  true` from the UI's orphan-warning confirmation — a buggy IPC caller
  cannot silently orphan substrate objects.

### Auto-Stop (Inactivity Self-Termination)

I5's enforcement point. A new harness knob:

```
--exit-after-inactivity <secs>   /   BUZZ_ACP_EXIT_AFTER_INACTIVITY
```

- **Default 0 = disabled.** The flag ships in the harness every *local*
  agent also runs; a reaper bug must not be able to kill a laptop agent.
  Remote providers opt in (the Kubernetes binding's `inactivity_seconds`
  config field, schema default 7200 = 2h, feeds this env var directly).
  **`inactivity_seconds: 0` is likewise a legal, blessed value meaning "no
  inactivity bound"** — the explicit opt-in to an indefinitely-lived agent
  (I5's lifetime-is-policy rule); it is not a misconfiguration and MUST NOT
  be rejected by provider-side validation.
- **"Inactivity" is defined as**: no events dispatched to the agent and no
  turns in flight. Raw relay traffic does not count — an agent lurking in a
  busy channel it never answers is exactly the waste this bounds.
- **Mechanism**: on expiry of the bound, the harness fires the same shutdown
  channel `!shutdown` uses — so inactivity exit gets in-flight drain,
  presence→offline, and graceful relay close identically to an owner stop.
  **The expiry check MUST NOT depend on pool readiness.** This is a design
  constraint learned by inspection, not a transcription: the harness's
  existing 30s maintenance tick is gated on `pool_ready` (`lib.rs:1743`),
  which under `lazy_pool` starts false (`:1320`) and flips true only on a
  wake (`:2570`) — and wakes require pending work (`pool_lifecycle.rs:42`).
  A reaper riding that tick composes with the mandated
  `BUZZ_ACP_LAZY_POOL=true` (§Launch data) into a deadlock in I5's single
  most important case: a never-mentioned lazy pod never runs the tick, so
  the idle agent the reaper exists to kill is exactly the one it can never
  evaluate. The reaper therefore runs on its own timer, independent of pool
  state (an idle-pool check needs no pool). Check granularity makes the
  effective bound `t ∈ [T, T+interval)`, immaterial at T=7200.
- **Model account limit**: a harness with a nonzero bound also stops when a
  turn fails because its model account cannot run another turn (out of
  credits, a spent usage window, or an account hold, including the Antigravity
  CLI's quota wording for Gemini; see `buzz-acp/src/account_limit.rs`). It drops the batch without retry, posts a
  notice in the thread, waits up to 15s for that notice, and then fires the
  same shutdown. Every later turn would fail the same way, and a session that
  waited for the bound would hold a namespace session slot for the whole
  retry budget. A harness with the bound disabled (a local agent) posts the
  notice and keeps running. The exit code is 0, so the session ends as
  `completed` and is not relaunched; a later mention in the thread restores
  it as usual.
- **Reserved keys**: `BUZZ_ACP_EXIT_AFTER_INACTIVITY` MUST join
  `RESERVED_ENV_KEYS` (`env_vars.rs`) when it lands — it is tier-3
  authoritative (§Launch data), and without reservation a user env var
  could disable the reaper and reopen unbounded lifetime through the front
  door. `BUZZ_ACP_NO_PRESENCE` (`config.rs:378`) MUST join in the same
  change, for the same shape of reason at I3 instead of I5: unreserved, it
  lets user env silently defeat the 180s presence bound (I3). One knob
  guards "knows when to leave", the other "you can see that it left";
  both are promises users must not be able to un-make by typo.
- Distinctness note: this is a **fourth** timeout concept, deliberately named
  away from the existing three (`--idle-timeout` = per-turn ACP wire silence,
  900s; `turn_timeout`; `max_turn_duration` = 7200s — numerically equal to
  the default inactivity bound and semantically unrelated). Sharing a flag or
  env name with any of them is how the bug ships.

The harness exiting MUST terminate the substrate's unit of execution, and —
equally load-bearing — the substrate's termination signal MUST reach the
harness process itself; any wrapper MUST forward it. A wrapper that runs
the harness as a child without forwarding signals silently voids both I5's
substrate half *and* the graceful-shutdown budget: the termination signal
lands on the wrapper, the harness never learns to shut down, and the
force-kill leaves presence stale-online — exactly the staleness window the
grace period exists to close. This binding's realization — the harness as
the container's signal-receiving process (PID 1 or the signal target) — is
§K8s Entrypoint's `exec` rule and §Pod shape ([L3], L1 item 3 for the
universal form).
With the supervisor policy that matches the lifetime policy (this
binding's [L3] mapping — bounded → `Never`, indefinite → `OnFailure`
after both prerequisites, §Pod shape; the universal rule is I5's),
harness exit completes the pod on every intentional path — turning
agent-level I5 into substrate-level I5.

## The Kubernetes Binding (`buzz-backend-kubernetes`)

The first conforming provider: the Rust crate
`crates/buzz-backend-kubernetes`, built as a standalone binary and linked as
a library by the Sandbox manager (`buzz-sandbox-reaper`). Everything above
is the contract; this section is its realization.

### Cluster auth {#k8s-auth}

Standard kubeconfig resolution (`$KUBECONFIG` → `~/.kube/config`) via
`kube-rs`. `provider_config` carries **`context`** and **`namespace`** only
(I2: credentials never transit config). Because kubeconfigs commonly use
`exec` credential plugins (`aws eks get-token`, `gke-gcloud-auth-plugin`)
that resolve via PATH, and the provider inherits a Finder-launched client's
minimal PATH, the provider MUST prepend
`/opt/homebrew/bin`, `/usr/local/bin`, and `~/.local/bin` to its own PATH
before building the client, and on exec-plugin failure MUST name the missing
plugin binary in the error rather than surfacing a kube-rs stack.

### Namespace {#k8s-namespace}

One stable namespace per user-visible choice; the provider emits a freshly
generated `buzz-agents-<rand6>` as the `namespace` field's schema *default*
on every `info` call, so the UI prefills a visible, editable random name with
zero UI changes ("random default" satisfied at the schema layer). If the
namespace does not exist the provider attempts to create it; on RBAC denial
it MUST fail with the literal `kubectl create namespace <name>` command to
run — it MUST NOT fall back to `default`.

### Image

The reference image, built from the root `Dockerfile.sprig`: Alpine base +
`bash` (required by the dev-MCP shell tool) + `git` + CA certificates + the
static musl `sprig` multicall binary with its personality links (`buzz-acp`,
`buzz-agent`, `buzz-dev-mcp`, `rg`, `tree`, `ghost-kitchen`, `buzz`,
`git-credential-nostr`, `git-sign-nostr`). The harness provides ephemeral Git identity, signing and
URL-scoped credentials to every adapter and its MCP servers, exactly as for
a local agent. No global or system Git configuration is written. Credentials are restricted to the relay's `/git`
namespace; unrelated remotes retain their own helpers. ~15–25MB;
not FROM-scratch (bash and git preclude it). Sprig-only: alternate-harness
dependencies (node for Claude Code / Codex) come via the `image` override
field, not a fatter default. Operators must explicitly supply a trusted `image` in `provider_config`.
The provider requires a SHA-256 digest and records the reference in a pod annotation.
**An image override MUST contain the runtime ABI** — the `buzz-acp`
entrypoint and everything §Entrypoint and launch ABI requires — not merely
alternate-harness dependencies. A conforming custom image is "buzz-sprig
plus your tools", never "your tools instead".

This fork publishes no `Dockerfile.sprig` image. Voltage's Sandboxes run
[`voltage/images/buzz-agent`](../voltage/images/buzz-agent/README.md): the
same `sprig` personality links plus the Claude Code and Codex adapters on a
Debian base, published to ECR as `example-buzz-agent` (linux/arm64,
tagged with the full commit SHA). The Sandbox manager sets its digest in
`BUZZ_SANDBOX_PROVIDER_CONFIG` (§Relay transport).

### Entrypoint and launch ABI {#k8s-entrypoint}

Two conforming implementations must produce interchangeable pods, so the
launch contract is normative.

**Entrypoint.** The container runs the harness as its signal-receiving
process. Sprig is a multicall binary with no supervisor personality —
nothing reaps children or forwards signals — so the entrypoint MUST end in
`exec`:

```bash
#!/bin/bash
set -e
# nest scaffolding, if DECISION A lands, goes here
exec buzz-acp   # exec, not a call — buzz-acp must be PID 1
```

`bash -c "setup && buzz-acp"` (no `exec`) is non-conforming: bash becomes
PID 1, and a PID-1 bash with no trap never delivers SIGTERM to the harness
(PID 1 receives kernel-level default-handler signal immunity), so the pod
rides out the entire grace period and is SIGKILLed with presence still
online — voiding I5's substrate half and the very staleness window
`terminationGracePeriodSeconds` is intended to close. The entrypoint
shape and the grace period are one requirement, not two.

**Payload → environment mapping.** The provider builds the pod environment
(via the per-agent Secret, §K8s Secrets) by applying the §Launch data
three-tier precedence — `launch.policy_env` (overridable defaults), then
`launch.env` (user/layered), then the authoritative tier from top-level
fields per the reserved-key rule. Only the
non-`launch` scalars and the substrate-forced re-derivations are mapped
individually:

| source | env var |
|---|---|
| `relay_url` | `BUZZ_RELAY_URL` |
| `private_key_nsec` | `BUZZ_PRIVATE_KEY` and `NOSTR_PRIVATE_KEY` (the git helpers read the latter) |
| `auth_tag` | `BUZZ_AUTH_TAG` (omitted when null; then `launch.owner_pubkey` → `BUZZ_ACP_AGENT_OWNER` is REQUIRED — §Launch data owner rule) |
| `launch.command` | `BUZZ_ACP_AGENT_COMMAND` — the *name*, resolved against the image's own PATH; never a forwarded host path |
| `launch.args` | `BUZZ_ACP_AGENT_ARGS`, comma-joined |
| `launch.env`, `launch.policy_env` | verbatim, at their precedence tiers |
| generation token (§K8s Secrets) | `BUZZ_MANAGED_AGENT_START_NONCE` — the lifecycle-frame correlator and the Secret generation are one identity (§Launch data tier 3) |
| `system_prompt`, `idle_timeout_seconds`, `max_turn_duration_seconds`, `parallelism` | **not mapped by the provider** — `D` resolves these into `launch.policy_env` (`BUZZ_ACP_SYSTEM_PROMPT`, `BUZZ_ACP_IDLE_TIMEOUT`, `BUZZ_ACP_MAX_TURN_DURATION`, `BUZZ_ACP_AGENTS`). `BUZZ_ACP_AGENTS` carries the **effective** parallelism (`min(record.parallelism, harness_cap)`), is reserved (`env_vars.rs:RESERVED_ENV_KEYS`), and cannot be overridden by user env. The remaining knobs are tier-1 by local fact (written before user env); a provider that mapped the top-level copies after `launch.env` would silently defeat local overrides. The top-level fields remain as display/bookkeeping inputs only |
| `turn_timeout_seconds` | not mapped — deprecated upstream and ignored; the local spawn also does not emit it |
| `respond_to` | `BUZZ_ACP_RESPOND_TO` |
| `respond_to_allowlist` | `BUZZ_ACP_RESPOND_TO_ALLOWLIST`, comma-joined |
| — | `BUZZ_ACP_MCP_COMMAND=buzz-dev-mcp` (image-local; the dev-MCP requirement) |
| `provider_config.inactivity_seconds` | `BUZZ_ACP_EXIT_AFTER_INACTIVITY` (schema default 7200; the I5 opt-in, §Auto-Stop — the config field and this env var are one knob, not two) |

The top-level `model`/`provider` payload fields are display/bookkeeping
inputs; the *environment* consequence of model and provider selection
(per-runtime vars, `provider_locked` suppression, `BUZZ_ACP_MODEL`) arrives
resolved inside `launch.env`/`launch.policy_env`. A provider MUST NOT map
`provider` to any env var itself — that mapping is per-runtime and lives in
`D`'s resolver (§Launch data).

**Encoding honesty note.** `BUZZ_ACP_AGENT_ARGS` is comma-delimited by the
harness's CLI parser, and the desktop's *local* spawn performs the same
comma-join — an argument containing a comma is unrepresentable in both
paths. This is a harness interface limitation the binding inherits and
matches, not one it introduces; a provider MUST NOT invent a private
escaping scheme the harness would not decode.

**Working directory.** `HOME` is set to a writable path backed by the
workspace `emptyDir` (e.g. `/home/agent`), and the harness runs with cwd =
`HOME` — mirroring the local spawn's agent-workdir convention. The baked
system gitconfig references the nostr helpers by absolute path so it works
regardless of `HOME`.

### Pod shape

- **Bare Pod; `restartPolicy` follows lifetime policy (I5).** No Job, no
  controller — controller-grade restart machinery (`Restart=always`-shaped)
  would resurrect what `!shutdown` and auto-stop terminate, violating I5.
  Within the bare pod, the policy is selected from `inactivity_seconds`:
  - **Bounded lifetime (`inactivity_seconds > 0`, the default): `Never`.**
    The reaper's clean exit must complete the pod; any restart would undo
    the reap. Accidental death is handled by *intent*, not machinery:
    eviction → presence `offline` (I3) → user hits Start → the
    reconciler's terminated arm re-creates. That sequence is
    rescheduling-after-accident gated on a fresh owner intent — apt for an
    agent whose owner already accepted "not running" as its default state.
  - **Indefinite lifetime (`inactivity_seconds: 0`): `OnFailure`** — once
    the harness exit-code contract is pinned (I5 ordering rule; until
    then the provider MUST refuse the combination rather than ship
    `OnFailure` against an undefended exit convention). `OnFailure`
    restarts the *in-place* abnormal deaths — process crash, container
    OOM-kill — and honors the intentional ones (clean exit completes the
    pod): I5's intent-vs-accident distinction, realized. **Second
    prerequisite — reconciler classification:** `OnFailure` introduces a
    pod state the deploy state machine's rows do not cover — a
    crash-looping harness sits in phase `Running` with
    `state.waiting{reason: CrashLoopBackOff}`, `restartCount > 0`: not
    deletion-marked, not terminated (the kubelet keeps restarting it),
    not "live and started" (`state.running` is false), and not
    never-started (it started, repeatedly) — and it fails the startup
    success criterion while the kubelet is actively reviving it. Before
    the binding ships `OnFailure`, the state machine MUST gain a
    crash-loop classification row and the started-criterion's treatment
    of `restartCount > 0` MUST be specified; the exit-code contract alone
    is *not* the green light. **Honest
    limit:** `restartPolicy` is
    kubelet-level and cannot survive *node-level* loss — a drain or
    API-initiated eviction deletes a bare pod outright, and no
    restart policy reschedules a deleted pod. Full "continuous need"
    across node loss requires controller-grade machinery this binding
    deliberately does not use in v1 (the same machinery I5 distrusts);
    the v1 promise for indefinite agents is restart-on-crash, with
    node loss surfacing as presence `offline` awaiting a fresh Start.
- **Naming/labeling — the exact contract** (63-char label-value limit; a hex
  pubkey is 64 chars, one over):
  - pod name: `buzz-agent-<first-12-hex-of-pubkey>` — also the returned
    `agent_id`
  - label `sandbox.voltage.cloud/agent-pubkey: <first-32-hex>` — the selector key
    for reconciliation and GC. 128 bits is collision-*resistant*, not
    collision-free, which is why the annotation check below is normative,
    not decorative
  - label `app.kubernetes.io/managed-by: buzz-backend-kubernetes` and label
    `sandbox.voltage.cloud/binding-version: <schema-version>` — the **management
    marker** (§Deploy State Machine auto-repair fence): present on every
    pod and Secret this provider creates, and **required before any
    destructive repair or GC action**. Identity labels/annotations prove
    identity; the marker asserts protocol ownership — without it, an object
    that merely matches our schema fails closed to the operator
  - annotation `sandbox.voltage.cloud/agent-pubkey-full: <full-64-hex>` —
    **load-bearing**: per §Deploy State Machine step 1, every label-selected
    object's annotation MUST equal the derived pubkey before the provider
    no-ops against it, deletes it, mutates its Secret, or returns its name
  - annotation `sandbox.voltage.cloud/create-intent: <sha256-of-intent-template>` — the
    recorded create intent (§Deploy State Machine, create-intent
    fingerprint), written at pod create; the divergence discriminator for
    never-started pods
  - Secret name: `buzz-agent-<first-12-hex>-<gen>`, where `<gen>` is a random
    per-create-attempt **generation token** — unique, never reused, carrying
    the same labels (identity + management marker) and annotation. The
    pod's `envFrom` references this exact
    Secret name. Deterministic pod name + unique Secret name is what makes
    payload and Secret atomic at the pod-spec boundary (§K8s Secrets)
- **Deletion semantics the reconciler must respect.** A Kubernetes `DELETE`
  returns success immediately while the object still exists; the name stays
  taken until the kubelet finishes the grace period. Two consequences:
  (a) a pod being gracefully deleted has `deletionTimestamp` set but remains
  in phase `Running` — the reconciler MUST check the deletion mark before
  phase (there is no `Terminating` phase to match on); (b) after deleting a
  live pod, a naive immediate create gets AlreadyExists for up to the full
  grace period — the reconciler MUST poll for actual disappearance (GET →
  404) before creating. The delete call MUST use the object's own grace
  period (kube-rs: `DeleteParams { grace_period_seconds: None, .. }`); the
  tempting shortcut of passing `0` to skip the poll is a **force-kill** that
  discards the declared shutdown grace pinned below — the poll is mandatory
  precisely because the fast path is wrong. For *terminal*
  (Succeeded/Failed) pods — and for **unscheduled** pods (no assigned node:
  unschedulable or quota-blocked `Pending`, a state users hit while setting
  up a namespace) — the apiserver
  zeroes the grace period and deletes immediately, so the normal restart
  path needs no meaningful wait — do not add a fixed sleep, and do not use
  zero-grace cleanup as a reason to skip the poll in the live-pod arm.
- **`terminationGracePeriodSeconds: 300` — a declared budget the harness
  MUST honor, not a sum the spec derived.** Kubernetes' default 30s grace
  would SIGKILL the harness mid-drain, leaving presence stale-online — the
  avoidable half of I3's staleness window — so the binding declares 300s, including room for the 120s shutdown
  checkpoint.
  But the shutdown tail is *variable*, not constant (§Stop: the post-drain
  reap segment alone reaches ~87s at default parallelism at `28ae6cd21`,
  and earlier untimed segments precede it — the total is not bounded by
  today's segment timeouts), so no fixed grace can be proven
  sufficient by adding segment timeouts. The two halves of the requirement:
  the binding *declares* the budget here, and the harness *enforces* it —
  one shared deadline across the entire post-signal path, with a reserved
  finalization slice (≥ the finalizers' declared bounds, currently 7s) for
  presence `offline` and relay close, child cleanup
  degrading first (§Stop, Known Defect 7). Until the harness enforcement
  lands, 300s is an operational margin that the tail can exceed.
- **Hardening defaults (normative).** The workload is a prompted coding
  agent running repository and tool code while holding an nsec; the pod MUST
  NOT hand it ambient cluster credentials or kernel privilege on top:
  `automountServiceAccountToken: false` (Kubernetes mounts a ServiceAccount
  token unless told otherwise — an API-stealable credential the agent never
  needs), `runAsNonRoot: true` with a fixed nonzero UID/GID,
  `allowPrivilegeEscalation: false`, capabilities drop-all,
  `seccompProfile.type: RuntimeDefault`; never privileged, `hostPID`,
  `hostNetwork`, or `hostPath`. `readOnlyRootFilesystem` is *not* required
  in v1 — the sprig toolchain writes outside the workspace mount — but is a
  named candidate once the image's write surface is mapped. The
  `service_account` config field selects an identity for scheduling/RBAC
  purposes only; it MUST NOT silently re-enable token mounting — API-token
  access, if ever wanted, is a separate explicit opt-in, not a side effect
  of naming an SA.
- **Resources**: requests 1 cpu / 2Gi, limits 2 cpu / 4Gi, all four
  configurable (`cargo build` in an agent workspace makes 500m/1Gi requests
  unrealistic).
- **Workspace**: `emptyDir`. Checkouts and scratch die with the pod; agent
  memory is relay-persisted (NIP-AE) and unaffected. PVC support is a
  deferred knob. [DECISION A — how remote pods get the nest workspace
  (AGENTS.md etc.) that local agents get from the desktop's `ensure_nest`;
  current recommendation is a desktop-stated protocol field, not
  image-side scaffolding — §Open Decisions.]

### Secrets {#k8s-secrets}

Per-agent `Secret` containing the identity variables (built from top-level
payload fields per the reserved-key rule) plus `env_vars`; consumed via
`envFrom`.

**Secret creation is per-attempt, immutable, and uniquely named**
(`buzz-agent-<first-12-hex>-<gen>`, §Pod shape). The rationale is a
concurrency race a deterministic shared Secret name cannot survive: two
concurrent deploys carrying *different* payloads would both write the shared
Secret, the loser's write could land last, and the winner's pod —
deterministic name, winner's spec — would resolve the **loser's**
identity/config through `envFrom`. The losing caller would have mutated the
winning generation despite strict no-op. Unique names close this: each
create attempt writes its own Secret first, then attempts the deterministic
pod create with a spec referencing exactly that Secret. Pod creation elects
the winner; payload and Secret are atomic at the pod-spec boundary, with no
Lease or CAS machinery.

Lifecycle rules that follow:

- **Winner**: pod + its referenced Secret live together; GC deletes them
  together.
- **Losing contender** (create-conflict): annotation-verify the winning pod,
  return its `agent_id` per the convergence rule, and delete **only its own
  now-unreferenced Secret** — never the winner's, never any Secret
  referenced by an *existing* pod. "Existing" deliberately includes
  not-yet-started pods: an `envFrom` reference from a pod still pulling its
  image is exactly as load-bearing as one from a running pod.
- **Live no-op arm**: no Secret is written at all (zero mutation).
- **GC**: also deletes annotation-verified **orphan Secrets** — those whose
  generation token no existing pod references — covering contenders that
  crashed between Secret create and their conflict cleanup. But only when
  **age-eligible**: see the normative age gate in §K8s GC — "unreferenced"
  is not "orphaned" while a concurrent attempt may still be between its
  Secret create and its pod create.

Fresh configuration therefore materializes exactly when a fresh generation
does. Residual exposure, stated: any principal with
pod-exec or secret-read in the namespace can read the nsec. This is the
substrate-security boundary from §Non-Goals — the namespace is the isolation
unit, and users deploying to shared namespaces accept its ambient RBAC. The
in-pod narrowing that sprig's dev-MCP shim performs (strips the key from its
own env, re-materializes as a 0600 keyfile for the git helpers) limits
accidental leakage into subprocess environments, not hostile cluster access.

### Garbage collection {#k8s-gc}

A **generation** is one pod-create attempt and the uniquely-named Secret it
references; the Secret's generation token is the generation's identity, and
the *current* generation is the one referenced by the existing pod's
`envFrom`.

GC is a **preflight reconciliation pass**, not a post-deploy afterthought:
on every deploy, after identity derivation and before the state transition,
the provider deletes terminated pods (and their referenced Secrets) that
match the pubkey label, **pass the full-pubkey annotation check, and carry
the management marker** (§Pod shape; the auto-repair fence applies to GC
identically), plus
annotation-verified, marker-bearing orphan Secrets whose generation token
no existing pod
references (§K8s Secrets). It never touches the current generation.
Mismatched annotations are never GC'd (§Deploy State Machine step 1), and
an unmarked object is never GC'd regardless of its labels.

**Orphan-Secret age gate (normative).** An unreferenced Secret is
GC-eligible only when its server-assigned `creationTimestamp` is older than
**twice the deploy operation deadline** (2 × 600s). Rationale — without the
gate, GC composes with per-attempt Secrets into a legal interleaving that
strands a deploy: attempt A creates Secret A; concurrent attempt B runs its
preflight GC *before A creates its pod*, sees Secret A unreferenced, and
deletes it as an "orphan"; A's pod is then accepted referencing a missing
Secret and sits in `CreateContainerConfigError` until a later deploy
repairs it by delete-recreate (§Deploy State Machine never-started rows) —
a stranded deploy either way. Unique Secret
names made payload↔Secret atomic *at the pod-spec boundary*, but
Secret-create→pod-create is not atomic against an independent GC pass —
the standard controller lesson that observations may be stale and
reconciliation must tolerate in-flight peers. The age bound makes
"unreferenced" mean "provably abandoned": any attempt that could still
reference the Secret has exceeded its own deadline. A losing contender's
immediate cleanup of **its own** Secret is exempt — ownership, not age, is
its safety argument. (A Lease per agent identity would also close this
race; the age gate achieves the same with no extra machinery.)

**Same-clock rule (normative).** The age comparison has two operands and
both MUST come from the apiserver's clock. `creationTimestamp` is
server-assigned; the comparison instant MUST be derived from the HTTP
`Date` response header on the very list/get call the GC pass performs
(RFC 9110 §6.6.1 — origin-server message-origination time), never from the
provider's local `now()`. The provider runs on a user's desktop, and a
local clock fast by more than the margin doesn't *race* — it
deterministically computes every in-flight Secret as expired and deletes
them all, silently, on every pass, reopening exactly the interleaving the
gate exists to close. With both operands from one clock, skew cancels.
(`kube`'s `Client::send` returns the raw `http::Response` with headers, so
this costs one header read, not a departure from the typed API.) If the
`Date` header is absent or unparseable, the provider MUST **skip
orphan-Secret GC for that pass** — never fall back to local time. A
deferred cleanup is free; a wrong deletion is not.

**Alternative considered — `ownerReferences`, omitted in v1.** Kubernetes'
native GC (a Secret owned by its attempt's Pod is deleted when the owner is
verified absent) cannot *replace* the age gate: an ownerReference needs the
owner's UID, which exists only after pod create, so primary reliance on it
would flip the ordering to Pod-first-then-Secret. The reason that flip
loses is **diagnostics, not repairability**: a never-started winner is
recoverable (the kubelet retries a config-failed container indefinitely,
and the amended no-op rule lets a later deploy delete-and-recreate it with
its own payload), but Pod-first routes *every healthy deploy* through
`CreateContainerConfigError` — the exact condition the startup classifier
treats as an actionable failure signal — so the classifier could no longer
believe that reason without waiting out the deadline, on every deploy.
That trades away normative diagnostics for a cleanup the age gate already
provides. A *supplementary* post-create attachment (patch the Secret with
the winning pod's UID; Secret metadata stays patchable when `immutable` and
`data` are untouched) is sound but adds no required property: the pre-pod
crash window still needs the age-gated sweep as backstop, so v1 omits it
under the complexity budget. Any future implementation that adds it MUST
set `blockOwnerDeletion: false` explicitly (true requires `update` on
`pods/finalizers` — an RBAC verb nothing else here needs — and a Secret
should never delay its pod's deletion), MUST keep owner and dependent in
the same namespace (a cross-namespace owner is treated as *absent*, turning
the safety net into an immediate-delete instruction), and MUST treat
attachment failure as non-fatal cleanup, never a deploy error.

Running GC first
gives concurrency and Secret ownership one unambiguous order: reconcile
always observes a world with at most one candidate generation *older than
the gate*. Completed
pods from the *current* generation are left in place — their logs are the
only forensics M1 permits. That forensic window is deliberately fragile:
next-deploy GC, node loss, or namespace deletion erases it, and M1 means
there is no log operation to reach for. **Cluster-native log shipping is
therefore a production prerequisite, not an optional nicety** — the
ephemeral-runner lesson: disposable generations still need durable
diagnostics, forwarded off the pod by the cluster operator's stack. The
binding's contribution is correlation, not transport: the pod carries the
full-pubkey annotation, the generation token (doubling as
`BUZZ_MANAGED_AGENT_START_NONCE`, so lifecycle frames and pod logs share a
correlator), the provider version, and the resolved image reference
(§Image) — enough to attribute any shipped log line to an exact identity,
generation, and binary, with no secret in any of it. GC on next-deploy
also self-heals the missing
`undeploy`: delete-then-recreate converges, and a deleted-forever agent's
residue is one Completed pod that never restarts (I5) plus one Secret,
removable with `kubectl delete`.

### `provider_config` v1 fields

`context`, `namespace`, `image`, `cpu_request`, `memory_request`,
`cpu_limit`, `memory_limit`, `inactivity_seconds`, `service_account`.
The optional `pod_options` object adds `node_selector`, `tolerations`,
`workspace_size_limit`, `ephemeral_storage_request`, `ephemeral_storage_limit`,
`active_deadline_seconds`, `enable_subagents`, `tool_isolation`,
`priority_class_name`, `profile_secret_name`, and `git_mirror_claim`.
Staging uses separate priority classes to enforce five primary sessions independently of worker slots; configure the class from the Terraform output.
Configured options participate in the create-intent fingerprint; omitted options preserve existing behavior.
The provider rejects unknown options, nonpositive deadlines, and storage values that are not non-negative Kubernetes quantities.
It also rejects a zero `workspace_size_limit` or `ephemeral_storage_limit`.
Each toleration accepts only `key`, `operator` (`Exists` or `Equal`), `value`, `effect` (`NoSchedule`, `PreferNoSchedule`, or `NoExecute`), and `tolerationSeconds`.
Kubernetes validates the remaining scheduling rules, including a storage request that is larger than its limit.
`priority_class_name`, `profile_secret_name`, and `git_mirror_claim` are trimmed and must be valid DNS subdomain names; blank values are rejected.
`profile_secret_name` mounts the named Kubernetes Secret read-only (`defaultMode: 0o400`) at `/run/buzz-profile` exclusively on `agent` (UID `10001`, never `tools`) and sets `BUZZ_DEVELOPER_PROFILE_FILE=/run/buzz-profile/profile.json`, avoiding a runtime AWS CLI subprocess fork.
`git_mirror_claim` mounts the named PersistentVolumeClaim read-only at `/var/lib/buzz-git-mirror` exclusively on `agent` (UID `10001`, never `tools`) and sets `BUZZ_GIT_MIRROR_DIR=/var/lib/buzz-git-mirror` for local bare-mirror prefetch in `job-git.py`.
`tool_isolation` runs tools in a separate `tools` container (UID `10002`, primary GID `10002`, pod `fsGroup: 10001`, `fsGroupChangePolicy: OnRootMismatch`) behind `/run/buzz-tools/tools.sock` (mounted read-only on `agent`), using the shared layout constants in `buzz_sdk::isolation` (`crates/buzz-sdk/src/isolation.rs`). See [the tool-isolation runtime guide](../voltage/paseo-credential-isolation-runtime.md).
The managed `pod_options.brain_reader_accounts` list opts exact `namespace/serviceaccount` pairs into the read-only Brain mirror for routed, non-journal sessions. It defaults to empty. The operator must provision the trusted `brain-cli` ConfigMap, existing client RBAC and Brain API connectivity first. Only the native reader sidecar mounts the short-lived workload token. The other containers see only a read-only `emptyDir` at `/opt/voltage-brain`, outside the checkpoint. Wait for `.brain-ready` before treating search results as complete. Drain affected sessions before changing the list because their launch fingerprints change.

`enable_subagents` requires `service_account`, so that the token is never minted for the namespace's `default` ServiceAccount.
The absolute deadline includes startup and active work, independently of the harness inactivity timer.

`setup_pending=true` injects `BUZZ_SETUP_POD_UID` from the downward API `metadata.uid`, overriding Secret environment values.
The image uses this binding to complete owner setup before starting the harness.
Provider success still reports Pod startup; account readiness requires a runtime response.

The optional `identity_policy` contains approved `agent_pubkey` and `owner_pubkey` values.
Before cluster access, the provider checks the derived agent key, launch owner, owner attestation, and attestation time conditions.
It rejects using the owner's key as the agent key. This admission check does not change Pod create intent.
`--check-identity` performs the same check on a deploy request from stdin without cluster access.
On success it returns `{"ok": true, "agent_id": "<public Pod name>", "preflight": "identity"}`; on failure it returns a sanitized refusal.
Older providers ignore command-line arguments and treat the request as a real deploy.
Launchers must confirm that the `info` schema includes `identity_policy` before they invoke `--check-identity`.
Launchers must also treat a success response without `"preflight": "identity"` as a failure, because that response comes from a real deploy.

Launchers must check the `info` schema for required options before credential handoff, since older providers ignore unknown fields.

### Agent Sandbox workspaces

A client that stores `sandbox=true` in its provider configuration allocates a workspace for each channel thread.
It publishes the mention first, then passes the mention's channel and canonical thread root to the provider.
Direct provider clients pass `sandbox={"channel_id":"<UUID>","thread_root":"<event ID>"}` and an approved `identity_policy`.

Install the `agents.x-k8s.io/v1beta1` Sandbox CRD and controller before launching.
Set a digest-pinned image and `pod_options.active_deadline_seconds`.
The image must reject a mismatch between `BUZZ_SANDBOX_POD_UID` and `BUZZ_SANDBOX_INITIAL_POD_UID` before reading account credentials.

The controller owns the Pod. Concurrent mentions reuse its workspace when the agent, owner, relay, channel, and thread match.
The provider binds the launch Secret to the first Pod UID.
A replaced or completed Pod requires explicit recovery; a later mention cannot silently create an empty replacement session.
With mention launch, the owner's or a live delegated gateway's mention in that thread is an explicit checkpoint recovery request. So is a verified handoff or result between the owner's own agents, unless someone stopped the session (§Sandbox lifecycle, **Recovery from a mention** and **Recovery from another agent**).
The workspace is an `emptyDir` on a `restartPolicy: Never` Pod. When the harness exits, the stop checkpoint is the only copy of its work.
A session that ended is kept as a tombstone, not deleted (§Sandbox lifecycle).
Deleting a Sandbox removes its Pod and any workspace that remains. Recover or checkpoint authorized work before deletion.

Sandbox ingress accepts only its owner's signed messages for the assigned channel thread.
The provider enables JSONL activity and disables autonomous heartbeat work.
The agent environment must set `BUZZ_CHECKPOINT_BUCKET` and `BUZZ_CHECKPOINT_PREFIX`; the deployment's launch environment supplies them. Shutdown then invokes `buzz-agent-checkpoint save` after sessions drain, and a failed save makes the harness exit non-zero. A failed final save is followed by `buzz-agent-checkpoint quarantine`, which stores the workspace without the secret scan (see **Quarantine** under §Sandbox lifecycle).
Deploy refuses Sandbox mode when either value is missing.
To launch without a stop checkpoint, for example in a disposable test cluster, set `BUZZ_SANDBOX_CHECKPOINT=disabled`. Such a workspace is lost when its process exits.
Sandbox Pods use the same `terminationGracePeriodSeconds` as bare Pods (300s), which covers the drain and the 120s checkpoint. The quarantine after a failed checkpoint gets at most 90s and must end within 290s of the stop's start. When the drains leave less than 10s, it is skipped (`checkpoint_quarantine_failed`, reason `deadline`) and the session holds as before.
The image supplies that helper and account setup. Infrastructure supplies storage, resource quotas, and log collection.

Use channel thread mentions to launch these workspaces. A generic Start action has no thread binding and is refused.
Remote setup success still requires an authenticated runtime response; a running setup gate alone does not prove account readiness.
For Codex account enrollment, set `BUZZ_SETUP_MODE=codex-device-v1`, select `codex-acp`, and use `agent-full-access`.
The provider supplies the agent/image binding, downward Pod UID, one-use nonce, and a 15-minute setup deadline.
Retries preserve the original binding and deadline. The image must accept the Sandbox's 32-character generation.

**Interrupted credential binding.** Deploy first records the Pod UID on the Sandbox, then creates the launch Secret.
If the Secret create fails after the UID is recorded, the deploy error names the Kubernetes reason and code,
and the next deploy for that thread resumes the binding for the same Pod (§Deploy repair).

### Sandbox lifecycle

The in-cluster `buzz-sandbox-reaper` ends Sandbox sessions that stopped,
failed, or lost their Pod. It never starts a session, never sets
`operatingMode: Running`, and never creates a Sandbox. Only an explicit recovery deploy starts a new session for a thread
whose session ended. A client sends it on a user action. The session
manager sends it for a mention in that thread that the owner or a live
owner-delegated gateway signed (**Recovery from a mention**, below), and for
a verified handoff or result between the owner's own agents (**Recovery from
another agent**, below). This
section is the contract the reaper implements; the provider already refuses
to reuse a session that is `ending`, `ended`, or in an unknown lifecycle.

The provider and the reaper share one classifier and one set of annotation
keys (`buzz-backend-kubernetes` library, `lifecycle.rs`):

| Annotation | Values |
| --- | --- |
| `sandbox.voltage.cloud/lifecycle` | `ending` (a stop is draining), `ended` (a tombstone) |
| `sandbox.voltage.cloud/ended-reason` | `stopped`, `completed`, `failed`, `replaced`, `lost`, `binding-failed`, `bind-abandoned` |
| `sandbox.voltage.cloud/ended-at` | RFC 3339 apiserver time at which the tombstone was written |
| `sandbox.voltage.cloud/checkpoint` | an S3 key that the reaper confirmed exists (see `checkpoint-source`), `missing`, or `unconfigured` |
| `sandbox.voltage.cloud/failure-diagnostics` | bounded (<= 1024 B) sanitized JSON v1 failure evidence captured before Pod cleanup for `failed`, `binding-failed`, or `lost` tombstones |
| `sandbox.voltage.cloud/recovered-from` | the generation of the tombstone that a recovered session replaced |

The reaper lists each namespace in pages of 128 Sandboxes. It reads metadata
and `spec.operatingMode`, counts retained tombstones and releases their memory before
fetching the next page. It keeps records that need Pod checks or actions
until the entire snapshot has arrived. If a continuation expires or the
snapshot version changes, the pass fails before any writes or timer pruning.
The next pass starts from the first page.

All timers use the first page's apiserver `Date` header. The 24-hour hold of a
Completed session starts when the reaper first sees it Completed, not at the
container's `finishedAt` (the node clock writes that value). A reaper restart
starts the hold again; this only delays the tombstone.

| State | Detection | Reaper action |
| --- | --- | --- |
| Binding | Running, no first-Pod binding, Sandbox younger than 1200s | none |
| BindAbandoned | as Binding, Sandbox 1200s or older | tombstone `bind-abandoned` |
| BindingIncomplete | bound to this Pod, container never started | none before the Pod is 1200s old (a deploy completes the binding, §Deploy repair); then tombstone `binding-failed` |
| Active | bound to this Pod, container running | none |
| Draining | Pod deleting, or `lifecycle=ending` with the Pod present | none |
| Ending | `lifecycle=ending`, Pod gone | tombstone with the recorded reason (`stopped`) |
| Completed | bound to this Pod, container terminated | checkpoint verified, quarantined, or unconfigured: tombstone `completed`. No verified receipt and no quarantine: Warning Event, hold 24h, then tombstone with the `listed` or `inherited` key, or `checkpoint=missing` |
| Replaced | Pod UID differs from the binding | tombstone `replaced` |
| Lost | bound, no Pod for 60s or more | tombstone `lost` |
| Ended | Suspended and `lifecycle=ended` | delete the Sandbox 30 days after `ended-at` (the checkpoint object expiry); before that, none |

A tombstone is one JSON merge patch that carries the observed
`metadata.resourceVersion`. It sets `spec.operatingMode: Suspended` and the
lifecycle, reason, ended-at, checkpoint, and checkpoint-source annotations. The controller then
deletes the Pod, and Kubernetes garbage collection deletes the Pod-owned
launch Secret. If the patch conflicts, the reaper reads the Sandbox again
and classifies it again; it does not retry the old decision. Deletion of an
expired tombstone has uid and resourceVersion preconditions.

The reaper touches only Sandboxes that have the management label, binding
version `2`, and an owner annotation equal to the owner that its
configuration lists for the namespace. It records a Warning Event for a
managed Sandbox that it leaves alone (foreign owner, foreign Pod,
inconsistent lifecycle).

**Failure diagnostics.** Before a failed Sandbox is suspended and its Pod is
deleted, `buzz-sandbox-reaper reconcile` persists bounded, sanitized JSON
evidence in `sandbox.voltage.cloud/failure-diagnostics` (schema version `1`,
capped at `1024` bytes) inside the same tombstone CAS merge patch. Only failed
endings (`failed`, `binding-failed`, `lost`) persist diagnostics; non-failure
endings (`completed`, `stopped`, `replaced`, `bind-abandoned`) clear the
annotation (`null`). The Pod watch also caches per-Pod-UID failure snapshots in
bounded memory so eviction or crash evidence survives if the Pod disappears
before the reconcile pass runs. Diagnostics never block cleanup: if encoding
exceeds the byte cap, optional fields are dropped or the annotation is omitted.

Persisted fields (`FailureDiagnostics`, v1):

- `version`: `1`.
- `generation`, `pod_uid`: bound to the Sandbox's `sandbox.voltage.cloud/generation`
  and `sandbox.voltage.cloud/initial-pod-uid`. Readers reject diagnostics whose
  `generation` (or `pod_uid`, when both are present) disagrees with the Sandbox,
  preventing cross-generation leakage.
- `observed_at`: canonical RFC 3339 UTC apiserver timestamp.
- `pod_phase`: closed enum (`Pending`, `Running`, `Succeeded`, `Failed`, `Unknown`).
- `pod_reason`: sanitized ASCII alphanumeric token (e.g. `Evicted`), never raw
  `Pod.status.message`.
- `containers`: up to 2 failing containers (e.g. `agent` and native sidecar
  `tools`), each with sanitized `name`, optional `restart_count > 0`, and
  tagged `state`: `terminated` (`reason`, `exit_code`, optional `signal` in
  `1..=128`, optional `finished_at`, optional `from_last_state`) or `waiting`
  (`reason`, optional `last_terminated`). Raw termination/waiting messages,
  logs, and secrets are never read or persisted. Exit code `137` with reason
  `Error` is preserved verbatim and never inferred as `OOMKilled`.
- `resources`: keeps `usage` (`memory_bytes`, `cpu_millicores`,
  `ephemeral_storage_bytes`, `sampled_at`) strictly separate from `limits`
  (configured `Pod.spec` quantities with units such as `4Gi`, `2000m`, `10Gi`).
  **Resource usage gap:** under existing `buzz-sandbox-reaper` RBAC (`v1/Pod`
  and `Sandbox` only, with no `metrics.k8s.io` or kubelet stats access),
  `v1/Pod` exposes only configured `spec` requests/limits and no live or peak
  utilization, so `resources.usage` remains omitted (`None`) rather than
  inventing values or copying `limits`.

`buzz-sandbox-reaper serve` (`pod_failure_watch`) reads and validates
`sandbox.voltage.cloud/failure-diagnostics` after Pod cleanup and surfaces a
bounded summary (<= 200 chars) in both the signed kind-9 thread failure notice
content and the `["buzz-sandbox-failed", <sandbox>, <detail>]` tag. Missing,
legacy, stale, cross-generation, or malformed annotations fall back to the
existing `"failed"` / `"binding-failed"` / `"pod lost"` strings.

**Checkpoint evidence.** After a successful checkpoint on stop, the harness
writes `{"version":1,"checkpoint":"<key>"}` to `/dev/termination-log` (the
Pod keeps `terminationMessagePolicy: File`). The reaper reads the bound
Pod's termination message. A Pod watch keeps the message after a stop or a
replacement deletes the Pod. The reaper accepts a key only if it is under
`<developer prefix><generation>/` (prefix from the reaper configuration,
generation from the Sandbox, 32 lowercase hex characters) and an S3
`ListObjectsV2` (`s3:ListBucket` only) finds exactly that key. A compromised
Pod therefore cannot point a tombstone at the checkpoint of a different
session. If S3 cannot be reached, the reaper waits for a later pass. It never
records `missing` because S3 failed. `buzz_sandbox_reaper_s3_errors_total{kind}`
counts these failures by kind: `timeout` or `other` for an outage,
`access_denied` or `not_found_bucket` for a misconfigured role or bucket.

Without a verified receipt, the reaper first lists the session's
`quarantine/` prefix (see **Quarantine**). Without a quarantine archive, it
records the newest object directly under the session's own
`<developer prefix><generation>/` prefix, by S3 `LastModified` (the greater
key breaks a tie), and records `missing` only when both listings are empty. A session can lack a verified receipt for these
reasons:

- The reaper keeps observed receipts in memory only. A reaper restart, or a
  watch gap while a stop or replacement deletes the Pod, can lose one.
- A node lost without warning never writes a termination message.
- A failed final save exits non-zero, and the reaper ignores the termination
  message of a failed exit.
- The receipt names a key that S3 does not list.

The prefix again comes from the configuration and the Sandbox, never from the
Pod. All sessions of one developer share one IAM role, so a compromised
session of the same developer could write into that prefix; it cannot reach
another developer's prefix.

The tombstone records where its key came from in
`sandbox.voltage.cloud/checkpoint-source`, and the `SessionEnded` Event message
repeats it. The annotation is absent when `checkpoint` is `missing` or
`unconfigured`.

| `checkpoint-source` | Key | What it holds |
| --- | --- | --- |
| `receipt` | the final save's receipt, confirmed by S3 | the final workspace |
| `quarantine` | the newest object directly under `<developer prefix><generation>/quarantine/` | the final workspace, not secret-scanned |
| `listed` | the newest object in the session's own prefix | possibly an older background save: work after it is not included |
| `inherited` | the key the recovered session was restored from | the workspace at the earlier tombstone |

A session's own key (`receipt`, then `quarantine`, then `listed`) has
precedence over the inherited one. The image restores the inherited checkpoint before the harness
starts, so a background save of a recovered session already contains that work.

**Quarantine.** When the final save fails (the secret scan refuses the
workspace, the helper times out, or anything else), the harness runs
`buzz-agent-checkpoint quarantine` with a 90s limit. It packs the workspace
like a save but without the secret scan or bundle validation, and uploads it
to `<developer prefix><generation>/quarantine/<uuid>.tar.gz`. It drops no
repository: one whose HEAD has no commit keeps its branches, latest stash, and files. The
quarantine does not validate a whole-history bundle at stop time, so restore
does: if it refuses one (a replace ref, a commit that fails `git fsck`), that
repository comes back as its files on its branch with no commits, the bundle
kept at `.git/quarantined-history.bundle`, and the rest of the archive restores.
It still
fails on a special file, an external symlink, or the size and file budgets;
the session then holds as before. Excluded paths
(private runtime files, `.env*`, and named credential files) stay out; a
credential the agent wrote into other files does not. The harness still exits
non-zero and writes no receipt. Quarantine keys contain one more `/` than
session keys, so the session listing never picks one; the reaper lists the
quarantine prefix separately, before the session prefix. A Completed session
with a quarantine archive is tombstoned at once: the 24-hour hold exists to
keep the Pod's workspace for recovery, but an `emptyDir` lives only as long as
its node, and spot interruptions and autoscaler scale-down (which ignores
terminated Pods) remove it within minutes. Only a session with neither a
receipt nor a quarantine still holds.

A quarantine key is trusted as far as a `listed` key: every session of the
developer shares one IAM role, so a compromised session of that developer
could plant an object under another of their sessions' `quarantine/` prefix.
Such an object would outrank `listed`, end that session without the hold, and
restore without the scan; it cannot reach another developer's prefix.

A session recovered from a quarantine still contains what the scan refused,
so its own saves keep failing until the agent or developer removes it. Each
later stop then quarantines again, but turn checkpoints add nothing, and a
node lost without SIGTERM loses the work since the recovery.

The quarantine prefix needs no infrastructure change (the infrastructure configuration
`worker configuration`): the Sandbox role may put and get any object
under `<developer>/`, the reaper may list the bucket, and the bucket's 30-day
expiration rule has no filter, so quarantine archives expire with the
session's other checkpoints.

**Checkpoints after turns and during long active turns.** With
`BUZZ_ACP_CHECKPOINT_ON_STOP`, the harness saves in the background in two
bounded modes, both without a termination receipt:

- **After turns (`BUZZ_ACP_CHECKPOINT_AFTER_TURN_SECS`, default 600; 0 disables):**
  starts at an idle point after a turn's result, when no turn or heartbeat is
  in flight and no accepted work waits for dispatch.
- **During long active turns (`BUZZ_ACP_CHECKPOINT_IN_TURN_SECS`, default 180; 0 disables):**
  runs `buzz-agent-checkpoint save --intermediate [--if-changed-from <sha256>]`
  periodically while a turn is in flight so an abrupt Sandbox loss (spot
  interruption, OOMKill, or node loss before any idle point) preserves recent
  edits. Intermediate saves skip empty, clean-checkout, unchanged (including
  build-artifact-only churn in `target/` or `node_modules/`), and mid-mutation
  workspaces without uploading, emit `checkpoint_skipped` with the bounded
  reason, never write `.config/buzz-agent/checkpoint.json` or
  `/dev/termination-log`, and never quarantine on failure. Secret scanning,
  unsafe-workspace checks, size/file bounds, and S3 SHA-256 verification remain
  enforced.

One background save runs at a time across both modes, so saves never overlap.
A background save does not stop the adapters and is recorded by the reaper only
as `listed`, never as `receipt`. Only a successful final save after the drain
attests the final workspace. The final save clears any earlier receipt before
it starts. On stop, any running background save gets 60s from the start of the
stop path, overlapping the drain; then it is cancelled (`checkpoint_failed`
with reason `cancelled`, killing its helper process group) and the final save
runs.

Every uploaded background save adds one object to the session prefix. Skipping
unchanged workspaces keeps object counts bounded during long builds, and the
checkpoint bucket's 30-day expiration lifecycle rule (in the infrastructure
configuration) bounds growth within the reaper's 10,000-object per-session
listing limit. Keep that rule when you change the bucket.

Each pass has a 60-second deadline. Liveness (`/healthz`) records when each
pass starts, so slow S3 or apiserver responses fail only readiness
(`/readyz`) and do not restart the reaper.

A recovered session that has no checkpoint of its own, neither a receipt nor
a listed object (for example, its restore failed), keeps the checkpoint it
was recovered from. The reaper
takes the key from the provider-written `restore-checkpoint` annotation,
requires a valid generation and an object directly under the configured
developer prefix, and confirms it with S3. The key can belong to an older
ancestor than `recovered-from` after repeated failed recovery. The 24-hour
hold still applies. The tombstone then records that key instead of `missing`,
so the developer can retry recovery.

A checkpoint recovery also copies the tombstone's `checkpoint-source` to the
new Sandbox's `restore-checkpoint-source` annotation, and the bound Secret
passes it to the harness as `BUZZ_CHECKPOINT_RESTORE_SOURCE` (empty when the
tombstone has none). The value is not part of the launch fingerprint. The
harness trusts its carried handoff-return claims as complete only for
`receipt` or `quarantine`; for any other source it refuses a return to an
unclaimed handoff from before the restore, with a visible unknown-outcome
notice.

**Recovery.** An ordinary deploy to an ended session is refused with
`session_ended` (§Sandbox error codes). A client then offers two actions
in the thread. Each sends `provider_config.sandbox.recovery` once, for that
click only; the client never stores it:

- `{"mode":"checkpoint"}` restores the tombstone's verified checkpoint. It is
  refused with `no_checkpoint` when the tombstone has no checkpoint key, and
  with `no_ended_session` when the thread has no Sandbox. With
  `checkpoint-source=listed`, that key can be a background save older than
  the session's last work (see **Checkpoints after turns**). With
  `checkpoint-source=quarantine`, it restores the unscanned final workspace;
  the image skips its restore-time secret scan for quarantine keys only.
- `{"mode":"fresh"}` starts with an empty workspace. It is also accepted when
  the thread has no Sandbox.

Recovery is refused on a session that has not ended: `session_active` for a
live session, `session_ending` while a stop drains. Before deletion, the
provider preserves the tombstone in an immutable `<sandbox>-recovery` Secret
without an owner reference. This journal contains the recovery pointer, not
the agent's private key. The provider deletes the tombstone with uid and
resourceVersion preconditions, waits until it and its Pod are gone, and
creates a new Sandbox with a new generation and `recovered-from`. In
checkpoint mode the Sandbox records the key and the launch Secret carries
`BUZZ_CHECKPOINT_RESTORE_KEY=<key>`; the image restores it once before the
harness starts. Every launch Secret contains that key (empty when unused),
so it is part of every launch fingerprint and later ordinary deploys reuse
the recovered Sandbox. Sandboxes created before this key existed are still
reused.

A recovery that stops part way is resumed only by another explicit
recovery. An ordinary deploy after the tombstone was deleted is refused with
`recovery_interrupted`. A retry reuses a replacement that was already
created only when its `recovered-from` matches the journal's generation and
it was created for the same mode, with the journal's checkpoint key in
checkpoint mode. A retry in the other mode is refused with
`recovery_mode_conflict`; end that session first. Identity, lifecycle, and
launch-configuration checks still apply. The provider removes the journal
after it binds the replacement; when that cleanup fails, the journal stays
and a later deploy of the replacement removes it.

**Recovery from a mention.** The session manager's mention launcher
(`buzz-sandbox-reaper serve --mention-launch`) deploys each mention as an
ordinary deploy first. When that deploy is refused with `session_ended` or
`recovery_interrupted`, and the mention is signed by the agent's owner or by
a gateway the owner has live-delegated (kind 30181, checked again for this
mention), the manager treats the mention as the explicit request. It sends
the same launch again with
`provider_config.sandbox.recovery={"mode":"checkpoint","ended_before":<mention created_at - 60>}`.
The recovery is the one described above: the same journal, preconditions,
and refusals. The recovered session's replay floor is the mention, so the
harness answers it as it would answer a mention that started a session.

- A shared-task mention, from a requester that a sharing grant admits, and a
  relay-signed scheduled workflow prompt never recover a session. They get
  the ordinary `session_ended` refusal.
- A mention never requests `fresh` recovery. A tombstone without a
  checkpoint is refused with `no_checkpoint`, and the agent replies that
  the session cannot be restored.
- A mention recovers only a session that ended before it. The provider
  refuses, with `session_ended`, a tombstone whose `ended-at` is not earlier
  than `ended_before`, or that has no `ended-at`. The manager admits a
  mention only when its `created_at` (the signer's clock) is at most 60s
  ahead of the manager's clock, and `ended_before` subtracts the same 60s.
  So `ended_before` is never later than the mention's first admission, and
  a session that ended after that is never recovered for this mention:
  - The mention was delivered into a live session, the manager restarted
    before it recorded the result, and the user then ended the session.
    The retry gets `session_ended`; it does not undo the stop.
  - One mention recovers its thread at most once. The session it recovers
    ends after the mention, so a later retry is refused.
  - A mention sent within 60s after its session ended gets the
    `session_ended` reply. The next mention recovers.

  This assumes the manager's clock and the reaper's clock (which writes
  `ended-at`) agree; both run in the cluster.
- A retry after a lost acknowledgement reuses the live replacement through
  the ordinary deploy. A retry after an interrupted recovery gets
  `recovery_interrupted` and finishes that recovery from its journal; the
  `ended_before` check applies to the journaled tombstone.
- A recovery can take longer than the launcher's 180s attempt deadline (a
  draining Pod, then the 120s binding and 120s startup waits; the attempt
  deadline is bounded by the inbox lease). The attempt ends as
  `launch_timeout`, which the launcher retries, and the retry converges
  through the previous item. If the three attempts run out first, the agent
  replies, and the next mention converges the same way.
- A concurrent client recovery of the same tombstone:
  - Usually the client's replacement exists before the mention arrives.
    The mention's ordinary deploy reuses it, whichever mode created it.
  - When the client creates its replacement while the mention's recovery
    runs, a checkpoint recovery converges on one replacement. A fresh one
    refuses the mention's recovery with `recovery_mode_conflict`. The
    launcher retries it like `session_active`, and the retry's ordinary
    deploy reuses the replacement that won.
  - When the client's recovery was interrupted (tombstone deleted, no
    replacement yet), the mention gets `recovery_interrupted` and finishes
    that recovery from the journal as a checkpoint recovery. The journal
    records the tombstone, not the requested mode, so an interrupted fresh
    recovery is completed with the checkpoint restored. The client's own
    retry is then refused (`session_active` or `recovery_mode_conflict`).
    To discard the workspace, end the session and recover it fresh again.

This relaxes the earlier rule that only a client action resumes an ended
session: a mention is now explicit when its signer holds the owner's
authority for the agent. The mention launcher's refusals are replies in the
thread (`failure_notice` in `crates/buzz-sandbox-reaper/src/mentions/worker.rs`).

The wait for the old Sandbox and Pod lasts at most one drain grace (300s).
With the 120s binding and 120s startup waits, a recovery ends inside the
600s operation deadline that the launcher enforces (§Deploy), with 60s
left for apiserver calls (a compile-time assertion in `sandbox.rs` keeps
this true).
A Pod that is still draining after the wait is refused with
`session_deleting`, and a retry resumes from the journal.

**Recovery from another agent.** An idle session exits, so an agent can end
while it waits for a result. A verified handoff or result between agents of
one owner restores the addressed agent's session in that thread. The manager
sends the same checkpoint recovery with
`provider_config.sandbox.recovery={"mode":"checkpoint","unless_stopped":true}`.

| Condition | Result |
| --- | --- |
| The session ended by itself (`ended-reason` is not `stopped`) | Restored from its checkpoint |
| Someone stopped the session, or the tombstone has no known reason | `session_ended`; only a person's mention restores it |
| The tombstone has no checkpoint | `no_checkpoint` |
| The session is still ending | The launcher asks again every 10s, until 240s after the event was sent |
| Another owner's agent sent the handoff or result | `session_ended` |

- There is no `ended_before` check, because a session often ends while the
  result is on its way. `unless_stopped` protects a person's stop instead.
- The session keeps the credential profile of its thread. A result for a
  thread that has no session never starts one with full credentials.
- A session whose final checkpoint failed is held, not tombstoned. It cannot
  be restored during that time.

**Deploy repair.** A deploy that bound the first Pod but did not write the
launch Secret is resumed by the next deploy while the container has not
started. The provider writes the Secret with the Sandbox's generation and
an owner reference to that Pod. When the Secret write fails, the provider
keeps the first-Pod binding, because the write may have succeeded despite
the error; the retry reads the Secret again and verifies it. A container
that ever started without its Secret is not resumed (`credentials_missing`).
The provider stops resuming once the Pod is 1020s old (the 1200s bind
timeout, less the 120s deploy deadline and 60s for clock skew), so the
reaper cannot tombstone the session while a deploy writes its credentials
or waits for startup (`binding_expired`).

**Launch fingerprint compatibility.** Every launch Secret carries
`BUZZ_CHECKPOINT_RESTORE_KEY`, so the key is part of every launch
fingerprint. A provider of this version also accepts, on reuse only, the
fingerprint that an older provider recorded without that key. The
acceptance is one-way: an older provider refuses a Sandbox that this
version created, with `config_differs`. During a rollout with mixed provider
versions, update every provider that deploys to the same threads. The legacy
fingerprint will be removed once Sandboxes created before the restore key
have ended (30-day tombstone retention).

#### Managed job journal

Job reporting is opt-in. A trusted manager can bind a scoped job attempt to an
isolated developer thread, using either direct HTTP telemetry ingest or a signed
NIP-JE controller grant. The request cannot supply the pin.
Ordinary launches, direct kubeconfig launches, and deny-only sessions get no
job journal mount.

The manager sets `BUZZ_JOB_EVENT_JOURNAL` in its own target environment to the
deterministic binding pin (`job-<48hex>`). The provider consumes the pin and
mounts a Pod-local in-memory `emptyDir` (`medium: Memory`, `sizeLimit: 4Mi`)
at `/run/buzz-job` exclusively on the `agent` container (UID `10001`), never on
`tools` (UID `10002`). It requires a pinned agent image, `tool_isolation: true`,
`enable_subagents: false`, `/run/buzz-job/private/events.sock`, a valid
`BUZZ_JOB_EVENT_SCOPE`, and either:

- **Direct HTTP ingest:** `BUZZ_JOB_EVENT_INGEST_URL` (valid `http://` or
  `https://` URL without credentials or fragment),
  `BUZZ_JOB_EVENT_INGEST_TOKEN_FILE=/run/buzz-job-ingest/token`, and manager-only
  `BUZZ_JOB_EVENT_INGEST_TOKEN_DATA` (stripped before `envFrom`). The provider
  creates an immutable, Sandbox-owner-referenced Secret
  `buzz-job-ingest-<generation>` (key `token`) and mounts it read-only with mode
  `0400` at `/run/buzz-job-ingest/token` exclusively on `agent` (UID `10001`),
  never on `tools` (UID `10002`). Managed launches reject inline
  `BUZZ_JOB_EVENT_INGEST_TOKEN`.
- **Nostr relay (NIP-JE), used only without an ingest URL:** a matching single-project
  `BUZZ_JOB_EVENT_GRANT` and controller key (`BUZZ_JOB_EVENT_OWNER`, added in
  [#26](https://github.com/voltagecloud/ghost-kitchen/pull/26)). The controller
  signs the grant while the chat owner remains the agent's conversation identity.
  If a deployment runs `buzz-job-receiver`, its `GrantStore` accepts Kubernetes
  `fsGroup` setgid (`02700`) directories.

The binding pin uses compact JSON arrays and lowercase SHA-256 hex:

1. Compute the journal file stem:
   - NIP-JE grant mode: hash `[controller, producer, scope]`.
   - Direct HTTP-only mode: hash `["http-ingest-v1", producer, scope, ingest_url]`.
2. Hash `[namespace, chat_owner, relay_url, channel_id, thread_root, stem]`.
   Prefix the first 48 hex digits with `job-` to get the binding pin.
3. The create intent records `job-journal-v2:<pin>` plus `:isolated-v1` when
   `BUZZ_JOB_EVENT_ISOLATED=1` and `:http-ingest-v1` when direct HTTP ingest is
   active.

On first start inside the Pod, `buzz-acp` creates `/run/buzz-job/private`
(`0700`, clearing any `fsGroup` setgid bit) and initializes its `Outbox`
(`0600` temp files even under `umask 002`) cleanly without any pre-seeded PVC,
throwaway `seed-job-*` Pod, `check-job-journal` initContainer, or
`BUZZ_JOB_JOURNAL_ZONES`. Only `agent` gets `/run/buzz-job`, outside the
workspace and checkpoint. `tools` has no journal, ingest token, or direct job
socket access.

#### Isolated build observations

For a dedicated build thread, the manager may also set
`BUZZ_JOB_EVENT_ISOLATED=1` alongside its journal pin. Both settings are
consumed by the provider. The mode is part of the launch identity and must
stay fixed on recovery. If the manager loses the original pin, isolation, or
HTTP-ingest setting, recovery refuses to replace the ended Sandbox. Restore the
original settings before retrying, even after an interrupted recovery.
In this mode the `tools` container moves to `initContainers` with
`restartPolicy: Always` (Kubernetes native sidecar) so it exits when `agent`
stops, and the bridge withholds the relay signing key, owner attestation, and
extra environment variables from `tools`.
The harness still handles chat, observations, and receipts.

The Pod adds a 1 MiB in-memory volume at `/run/buzz-observations` (RW) in
`agent` and `/run/buzz-tools-observations` (RO) in `tools`. Only `agent` can
write it. The tools wrapper connects to `submit.sock` after releasing the gate
slot. Both sides check Unix peer credentials (`UID 10002` for `tools`). Each
connection has a fresh challenge and accepts one frame of at most 512 bytes
within 250 ms (bounded to 16 concurrent accepts). The wrapper reports a named
runner, outcome, elapsed time, and optional gate admission. The agent derives
the split and persists all observations in one outbox update before replying.
`buzz-acp` delivers queued observations with exponential backoff (`1s` to `30s`)
and drains pending outbox entries on shutdown—either as direct JSON batches to
`BUZZ_JOB_EVENT_INGEST_URL` (Order Up `POST /api/v1/job-events`) or, when unset,
as signed NIP-JE events over the Nostr relay. An unconfirmed submission warns
without retrying or changing the build exit status.

A replacement Pod gets a fresh socket volume and replays only its private
journal. Reusing a frame fails even on a new connection to the same Pod.
Any process running as the tools user can invent a new observation. Treat
these timings and results as untrusted reports. Never use them to authorize
verification, landing, or release.

### Sandbox error codes

A Sandbox deploy refusal carries a stable `code` next to its `error` text.
The codes are additive within protocol version 1: a code is never renamed
or reused, and a new refusal gets a new code. They are defined in
`crates/buzz-backend-kubernetes/src/wire.rs` (`ErrorCode`).

| `code` | Meaning | Client action |
| --- | --- | --- |
| `session_ended` | The Sandbox is a tombstone (`lifecycle=ended`), or a mention's recovery (`ended_before`) found a tombstone that ended after the mention. | explicit recovery |
| `session_ending` | A stop is draining (`lifecycle=ending`); deploy and recovery are refused. | wait, then explicit recovery |
| `lifecycle_unknown` | The lifecycle annotation has a value this provider does not know. | update Buzz |
| `session_deleting` | The Sandbox has a `deletionTimestamp`. | retry once it is gone |
| `session_not_running` | `operatingMode` is not `Running` and there is no lifecycle record. | explicit recovery |
| `config_differs` | The launch fingerprint differs, or the `BUZZ_JOB_EVENT_` keys or values in the live session's launch Secret differ from this deploy. | end the session, then explicit recovery |
| `identity_mismatch` | The Sandbox belongs to a different agent, owner, or thread, or lacks the management marker or binding version `2`. | none (use a new thread) |
| `credentials_mismatch` | The launch Secret is bound to a different Pod or agent. | explicit recovery |
| `relay_differs` | The session was launched against a different relay. | new thread or explicit recovery |
| `binding_incomplete` | The session is bound to its first Pod, but its launch Secret was not written within this deploy's deadline. | retry |
| `binding_expired` | As `binding_incomplete`, but the Pod is too old to resume (§Deploy repair). | explicit recovery once the session has ended |
| `credentials_missing` | The bound container started without its launch Secret. | explicit recovery |
| `pod_lost` | The Pod the session is bound to is gone. | explicit recovery |
| `pod_replaced` | The controller replaced the bound Pod. | explicit recovery |
| `pod_ended` | The bound Pod finished, is deleting, or its process exited during startup. | explicit recovery |
| `foreign_pod` | The Pod with the Sandbox's name is not controlled by it. | operator cleanup |
| `session_replaced` | Another session replaced the Sandbox during this deploy. | explicit recovery |
| `agent_pod_exists` | The agent already has a Pod outside a Sandbox session. | stop it, then explicit recovery |
| `session_active` | Recovery was requested for a session that has not ended. | end the session, then explicit recovery |
| `no_ended_session` | Checkpoint recovery was requested, but the thread has no Sandbox. | start fresh |
| `no_checkpoint` | Checkpoint recovery was requested, but the tombstone has no verified checkpoint. | start fresh |
| `recovery_interrupted` | A recovery deleted the tombstone but did not finish. | explicit recovery |
| `recovery_mode_conflict` | A recovery in the other mode already created the replacement. | retry the same mode, or end the session first |

A client keeps a provider refusal's `code` with its message
(`SessionError` in `crates/buzz-remote-sessions`). Errors without a code
remain plain messages for compatibility with older providers. Session end
and recovery require the captured relay URL and signer identity, and verify
both after acquiring the agent lock.

The `session_ended` text names the ended reason only when it is one of the
spellings in §Sandbox lifecycle; any other annotation value is not repeated.
Transient and configuration failures (apiserver errors, timeouts) carry no
`code`. A `stop` refusal uses the same codes: `identity_mismatch` for a
Sandbox of a different agent, owner, or thread, and `lifecycle_unknown` for
a lifecycle value that `stop` must not overwrite.

**Running the reaper.** One replica, Deployment strategy `Recreate`:

```
buzz-sandbox-reaper reconcile --config /etc/buzz-sandbox-reaper/config.json
```

| Flag | Environment | Default |
| --- | --- | --- |
| `--config <path>` | `BUZZ_SANDBOX_REAPER_CONFIG` | `/etc/buzz-sandbox-reaper/config.json` |
| `--listen <addr>` | `BUZZ_SANDBOX_REAPER_LISTEN` | `0.0.0.0:9090` |
| `--interval-seconds <5..3600>` | `BUZZ_SANDBOX_REAPER_INTERVAL_SECONDS` | `30` |
| `--dry-run` | `BUZZ_SANDBOX_REAPER_DRY_RUN` | off: classify and log, write nothing |
| `--once` | — | off: run one pass per namespace (60s deadline each), print a summary, exit, no listener |

`--once` starts with empty timers, so within its single pass the 60s lost
grace and the 24h hold of a Completed session without a checkpoint cannot
elapse. It reports those sessions but does not tombstone them.

The listener is the only one and serves `/metrics` (Prometheus), `/healthz`,
and `/readyz`. Both probes use a window of `max(3 × interval, 120s)`.
`/healthz` fails when a namespace loop has not started a pass within the
window; `/readyz` fails when a namespace has had no successful pass within
it. Passes start at least every `max(interval, 60s)`, so a slow pass never
fails liveness. On SIGTERM the reaper stops starting passes and gives a pass
in flight 20s to finish, inside the default 30s termination grace; then it
exits. `RUST_LOG` sets the log filter; logs are JSON. S3 credentials come
from the ambient AWS chain (IRSA).

The configuration file is the only source of namespaces and their owners;
the reaper has no cluster-scoped access:

```json
{"version":1,
 "checkpoint_bucket":"<bucket>","checkpoint_region":"<region>",
 "namespaces":{"<namespace>":{"developer":"<name>",
   "owner_pubkey":"<64 lowercase hex>","checkpoint_prefix":"<name>/"}}}
```

Each listed namespace needs a Role for the reaper's service account:
`sandboxes.agents.x-k8s.io` get/list/watch/patch/delete, `pods`
get/list/watch, and `events` (core and `events.k8s.io`) create/patch. The
reaper needs no Secret access and no `pods/exec`. Its S3 permission is
`s3:ListBucket` on the checkpoint bucket.

Limits: the reaper keeps its timers and captured receipts in memory. A
restart restarts the 60s lost grace and the 24h hold, which only delays a
tombstone. A receipt from a Pod that was deleted while the reaper was not
running is lost; that session falls back to the S3 listing of its own prefix
(see **Checkpoint evidence**).

### Sub-agents

An orchestrating agent can delegate focused work to short-lived worker
Sandboxes, so one long task does not block the others. Workers are headless:
each receives a focus, a repository, and a base branch, runs a model runtime
non-interactively, pushes its own branch, records a result, and exits. They have
no Buzz identity; the orchestrator reports their results in its thread.

With `provider_config.pod_options.enable_subagents: true`, the Pod gets a
projected token for `provider_config.service_account` at
`/var/run/secrets/buzz-subagents` (`token`, `ca.crt`, `namespace`). The
provider refuses `enable_subagents` without `service_account`. The token lasts 600 seconds and the kubelet rotates it.
It is not at the default ServiceAccount path, and `automountServiceAccountToken`
stays `false`, so tools do not pick it up implicitly.

The deployment must scope that token. The reference deployment grants the
ServiceAccount only SandboxClaim create/get/list/watch/delete in the developer
namespace, admits only claims against its worker template with bounded
lifetimes, and caps concurrently existing claims with a quota. Deleting or
expiring a claim frees quota for another worker; this does not bound cumulative
worker creation or cost. A deployment that needs that bound must also enforce
a separate creation-rate or spending budget. A stolen rotating token can keep
starting workers within these controls using credentials the agent already holds.

`priority_class_name` is a scheduling and quota control, and the provider
accepts any valid name. The deployment must therefore restrict the priority
classes that each developer namespace can use. Configure the
`ResourceQuotaAdmission` plugin with `limitedResources` that match the
`PriorityClass` scope, so that a Pod can use a limited class only when a
ResourceQuota in its namespace with a `scopeSelector` on `PriorityClass`
allows it. Where the apiserver admission configuration is managed (EKS), a
ValidatingAdmissionPolicy that allows only the namespace's classes is the
equivalent. The ServiceAccount RBAC, the claim admission policy, and the quotas
are in the infrastructure configuration, not in this repository.

Worker Sandboxes are created by the Agent Sandbox claim controller and do not
carry the `app.kubernetes.io/managed-by` or binding-version labels, so the
sandbox reaper never touches them. Worker claims or their admission policy must
set `shutdownPolicy: Delete` so `shutdownTime` and completion expiry delete the
workers instead of retaining them. Set `restartPolicy: Never` when completion
cleanup depends on worker exit. Enforce these settings for every worker claim;
claim-count quota alone does not ensure cleanup.

### Relay transport {#relay-transport}

A provider can reach the cluster through the Buzz relay instead of a
kubeconfig. It sends each provider protocol request to an in-cluster session
manager as a kind `24210` event (`KIND_SANDBOX_SESSION_CONTROL`), and the
manager does the Kubernetes work with its own credentials. The wire types are
in `crates/buzz-session-control`.

Kind `24210` is ephemeral (20000–29999): the relay fans it out to connected
subscribers and never stores it. No stored fallback kind exists.

| Event | Signer | Clear-text tags | Encrypted content (NIP-44 v2) |
| --- | --- | --- | --- |
| Request | agent key (`private_key_nsec`); owner key for `enroll`, `profile`, and `start` | `["p", <manager>]`, the owner's NIP-OA `auth` tag (agent-signed operations only), `expiration` | `{"v":1,"op","request_id","payload"}`, to the manager |
| Reply | manager key | `["p", <requester>]`, `["e", <request event id>]`, `expiration` | `{"v":1,"request_id","status","response"}`, to the requester |

- `op` is `info`, `deploy`, `stop`, `enroll`, `profile` or `start`. Recovery is a `deploy` with
  `provider_config.sandbox.recovery`, as in the stdin protocol.
- For `info`, `deploy`, and `stop`, `payload` is the provider protocol request, the same JSON as the stdin
  request, including `op`. `response` is the provider protocol response,
  including its `code` on a refusal.
- `status` is `accepted`, then optionally `progress`, then `done`. Only
  `done` carries `response`.
- `request_id` is the idempotency key. A retry sends a new event with the
  same `request_id`.
- Every event has a NIP-40 `expiration` 120 s after its `created_at`. The
  receiver refuses a `created_at` more than 60 s from its clock.

**Confidentiality.** A request carries the agent's `private_key_nsec` and
launch secrets, and `enroll` carries model API keys, so no clear-text data
travels in these events:

- `content` is always NIP-44 v2 ciphertext, for requests, replies and
  refusals. The builders take typed envelopes and have no parameter for
  content. The parser refuses plain JSON, NIP-04 and other NIP-44 versions
  (`not_ciphertext`), and ciphertext for a different key (`undecryptable`).
- The parser refuses any tag other than `p`, `e`, `auth` and `expiration`,
  and any repeated tag. The operation, request id, namespace, agent details
  and errors are only in the ciphertext.
- Logs name only the event id, the operation and an error label; never the
  content or a decrypted payload.

**Recipient-only delivery.** A relay built from this repository lists
`24210` in `P_GATED_KINDS` and `RESULT_GATED_KINDS`
(`crates/buzz-core/src/kind.rs`). It closes any REQ that can match the kind
unless its `#p` is exactly the reader's own key, even when the REQ names
event ids, and its live fan-out delivers each event only to the connection
whose key is in the event's `p` tag. Neither the sender nor any other member
receives it.

**Residual risk.** A relay without that change (for example v0.2.1) lets
any community member subscribe to the kind and see who sent a request to
the manager and when. That member can also record the ciphertext. NIP-44
has no forward secrecy, so a later leak of the manager key exposes every
recorded request. Mitigations:

- Run a relay with recipient-only delivery. This is required before
  developers other than admins use the manager.
- Rotate the manager key. Accepting a previous key during a rotation is a
  follow-up: the relay accepts events only from the authenticated key, so it
  needs a second relay connection.
- The short `expiration` on every event limits how long a relay may hold it
  for delivery.

**The session manager.** `buzz-sandbox-reaper serve` authenticates to the
relay as the manager key (NIP-42, with an optional NIP-OA tag for relay
membership) and subscribes to kind `24210` with `#p` set to its own key. It
authorizes each request in this order:

1. The event id and signature verify, and the event passes the parser
   checks above. Otherwise the manager ignores the event: it cannot address
   a reply.
2. For agent-signed operations, the `auth` tag verifies for the signer at the event's `created_at`
   (`verify_auth_tag_for_auth_event`), and its owner is a configured
   developer.
3. Provider payloads bind `private_key_nsec` to the signer, and their `op` matches the envelope's.
   A `start` payload instead proves an owner-signed channel mention addressing its requested agent.
4. `created_at` is within 60 s of the manager's clock, and the event has not
   expired.
5. The manager has not received the event id in the last 10 minutes.
6. The namespace is the verified owner's developer namespace from the
   configuration file. It replaces `provider_config.namespace`, and the verified agent and owner
   replace `identity_policy`. The manager runs Sandbox sessions only.
7. `enroll`, `profile`, and `start` are signed by the owner key itself, without an
   `auth` tag. The owner's hosted gateway (the Paseo daemon key in exactly
   one developer's `paseo-daemon-<developer>` Secret) may also sign
   `profile` and the `workaccounts` actions listed under **Hosted gateway
   operations** below.

**Hosted gateway operations.** The hosted Ghost Kitchen Setup has no owner key. Its
gateway key signs owner-level operations without an `auth` tag. The
manager keeps an index of every developer's hosted gateway key, rebuilt
from the daemon Secrets every 30 seconds and, at most every 5 seconds,
after a key it does not know. Admission looks the signer up before it
checks freshness or takes a replay entry or a request-table slot: a key
that is no configured owner and no single owner's gateway gets
`unauthorized_owner` at no cost, and before the first rebuild a gateway
gets the retryable `gateway_unavailable`. The owner always comes from
enrollment, never from the request, and the job confirms the key against
that owner's own daemon Secret before it runs, so a stale index never
grants anything. A key in two developers' Secrets belongs to neither.
The job also requires the owner's live kind 30181 delegation to the key,
read with a strong relay read through one of the owner's registered agent
identities, as shared tasks read it: a revoked or expired grant is refused
(`unauthorized_owner`), an unreadable relay is retryable
(`gateway_unavailable`), and an owner with no registered agent gets
`gateway_unverified`.

The gateway may send `profile`, and `workaccounts` `list` (with or without
`relay`), `read`, `connect`, `rename`, `assign`, `set_token`, `routing`,
`set_default`, `set_mode`, `signin`, `signin_status`, `signin_code` and
`signin_cancel`. The `workaccounts` actions `enable_codex`, `enroll_gemini`, `revoke` and `pool`, all
of `agentconfig`, `start`, and `enroll` stay owner-key only and get
`signer_mismatch`. `enroll` stays owner-only until its hosted write boundary is
decided, because the profile holds GitHub, SSH signing, model and vault
credentials. An agent key with the owner's attestation is not a gateway
and is still refused.

The hosted Ghost Kitchen Setup finds the manager's key in its own environment
(`BUZZ_SANDBOX_MANAGER_PUBKEY`; `BUZZ_MANAGER_PUBKEY` names the daemon's
optional manager agent and is not read) or in the relay's NIP-11
`sandbox_manager` field,
which the chart value `sandboxManagerPubkey` sets.

**Mobile start.** `start` is an owner-authorized operation that uses a previously registered launch.
Its payload is `{agent_pubkey, relay_url, trigger}`, where `trigger` is the complete owner-signed channel message addressing the agent.
The manager derives the thread scope and replay floor from that message, then uses the ordinary confined Sandbox deploy path.
Every successful agent-signed `deploy` through the manager, such as the ones `buzz paseo import-team` sends, retains its launch payload in an owner-, community-, and agent-bound `buzz-mobile-launch-*` Secret.
These registrations survive individual Sandbox cleanup and require manager Secret `update` permission.
The client that sends `start` receives no agent credentials or launch overrides.

Then the manager replies `accepted` and runs the request in-process with
its own in-cluster credentials (`provider::run`), and replies `done` with the
provider response. A retry is a new event with the same `request_id`: while
the request runs, it is answered `accepted` and then `done`, and for
10 minutes after the request finishes, it is answered with the recorded
response. A `request_id` is scoped to its signer. A different request with
the same `request_id` is refused.

Refusals are `done` replies with one of these codes
(`crates/buzz-backend-kubernetes/src/wire.rs`):

| `code` | Meaning | Client action |
| --- | --- | --- |
| `unauthorized_owner` | No `auth` tag, a tag that does not verify for the signer, or an owner that is not a configured developer. | ask an admin to add the developer |
| `signer_mismatch` | The payload's agent key is not the signer, or `enroll` is not signed by the owner. | sign with the payload's key |
| `stale_request` | `created_at` is more than 60 s from the manager's clock, or the event has expired. | fix the clock, then retry |
| `replayed_request` | The manager has already received this event. | retry with a new event |
| `request_id_reused` | The `request_id` belongs to a different request. | use a new `request_id` |
| `launch_not_registered` | No saved launch exists for this owner, community and agent. | deploy the agent once through the manager, for example with `buzz paseo import-team` |
| `launch_store_failed` | The saved launch could not be read, verified, or updated. | retry; ask an operator to check manager Secret access |
| `invalid_launch_registration` | The saved launch does not name a valid WebSocket relay endpoint. | use a valid `ws://` or `wss://` relay URL |
| `invalid_start` | The payload is not a valid owner-signed channel mention of the requested agent. | send a new signed mention from the owning account |
| `manager_busy` | The manager is at its limit: 16 running requests, 1,024 tracked requests, 10,000 recent event ids, or 8 events for one request. | retry later |
| `unsupported_op` | An unknown operation. | update Buzz |
| `unsupported_version` | An envelope version other than `1`. | update Buzz |
| `profile_owner_mismatch` | `enroll`: the profile's `owner_pubkey` is not the signing key. | sign with the profile's owner |
| `profile_developer_mismatch` | `enroll`: the profile's `developer` is not the signing owner's developer ID. | fix the profile's `developer` |
| `invalid_profile` | `enroll`: the payload is not `{"profile": <object>}`, or the profile fails the image's validation; the message is the image's. | fix the profile |
| `github_login_mismatch` | `enroll`: GitHub reports another login for the profile's token, refuses the token, or cannot be reached. | use a token for `github.login`, or retry |
| `profile_store_failed` | `enroll`: Secrets Manager refused or failed the write; the message carries a label such as `access_denied`. | retry, or ask an admin |
| `paseo_store_failed` | `enroll`: the developer's Paseo daemon Secret was not written (or the pairing could not be generated), or a Paseo read token was sent to a manager without Paseo daemons, so the profile was not stored either. The message carries a label such as `forbidden`. `deploy` never refuses with it: the deploy stays `ok` and reports a failed agent-list refresh under `paseo_sync` (below). | repeat the enroll, or ask an admin |
| `manager_unavailable` | Client-side: the manager did not accept the request within 30 s. Ephemeral events reach only connected subscribers, so a manager that is down never sees it. | retry |
| `manager_timeout` | Client-side: the manager accepted the request but did not finish it within the provider's `timeout_seconds`. | retry; the retry joins or replays the same run |
| `relay_unavailable` | Client-side: the provider could not connect, authenticate or subscribe to the relay, the relay refused the request, or the connection dropped before `done`. The relay's own message is not repeated. | check the relay URL and the agent's owner attestation, then retry |

Provider refusals keep their own codes (§Sandbox error codes).

The configuration file is the only source of developers. Terraform renders
it from the `staging-agent` `developers` map into the ConfigMap
`sandbox-manager-config` (key `config.json`) in the `buzz-sandbox-manager`
namespace:

```json
{"version":1,
 "developers":{"<id>":{"owner_pubkey":"<64 lowercase hex>",
   "namespace":"buzz-agent-staging-<id>","profile_secret_arn":"arn:..."}}}
```

The manager refuses to start on an unknown `version`, an invalid field, or
an owner key that two developers share, because the owner selects the
namespace. `profile_secret_arn` is where `enroll` writes the profile. It
must be that developer's own secret,
`arn:aws:secretsmanager:<region>:<account>:secret:voltage/staging/agents/<id>/profile-<6 characters>`,
so one owner can never reach another developer's secret, and `enroll`
writes to `<region>` (`AWS_REGION` is not used for it). The optional
`"paseo_daemons": true` turns on Paseo daemon provisioning at enrollment
(see **Paseo daemons** below), and the optional `"paseo_relay_endpoint"`
(`host:port`) changes the Paseo relay that pairing offers name. Terraform
omits both when disabled, because older managers refuse unknown fields.

| Flag | Environment | Default |
| --- | --- | --- |
| `--config <path>` | `BUZZ_SANDBOX_MANAGER_CONFIG` | `/etc/buzz-sandbox-manager/config.json` |
| `--relay-url <url>` | `BUZZ_RELAY_URL` | required |
| `--private-key-file <path>` | `BUZZ_PRIVATE_KEY_FILE` | unset: the key (nsec or hex) is read from `BUZZ_PRIVATE_KEY` |
| `--auth-tag <json>` | `BUZZ_AUTH_TAG` | unset |
| `--sandbox-provider-config <json>` | `BUZZ_SANDBOX_PROVIDER_CONFIG` | unset: each request's own fields stand |
| `--mention-launch` | `BUZZ_SANDBOX_MENTION_LAUNCH` | `false` |
| `--github-api-url <url>` | `BUZZ_GITHUB_API_URL` | `https://api.github.com`; `http://` only to a loopback host |
| `--jobs-listen <addr>` | `BUZZ_SANDBOX_JOBS_LISTEN` | unset: direct jobs HTTP API disabled |
| `--jobs-token-file <path>` | `BUZZ_SANDBOX_JOBS_TOKEN_FILE` | required when `--jobs-listen` is set (mode `0400`/`0440`/`0600`) |

**Direct jobs HTTP API.** When `--jobs-listen` and `--jobs-token-file` are set,
`buzz-sandbox-reaper serve` exposes an internal HTTP listener alongside its
relay loop for controllers such as Order Up. Startup fails closed if the token
file is missing, empty, larger than 4 KiB, or outside mode `0400`, `0440`, or
`0600` (same-directory kubelet Secret symlinks are allowed). Every request is
capped at 64 KiB and requires `Authorization: Bearer <token>`, re-read from disk
and checked via constant-time SHA-256 digest and length comparison:

- `POST /v1/jobs/start` starts a job-scoped, tool-isolated Sandbox in one atomic
  call, bypassing `<!-- order-up-bind -->`, `Op::JobBind`, `job-bind-*` Secrets,
  and mention-launch. It enforces `pod_options.tool_isolation=true` and
  `pod_options.enable_subagents=false`, strips `BUZZ_JOB_EVENT_*`,
  `BUZZ_DENY_ONLY`, `BUZZ_ACP_NO_PRESENCE`, `BUZZ_ACP_REPLAY_FLOOR*`,
  `BUZZ_DEVELOPER_*`, and `BUZZ_CHECKPOINT_*` from caller `env`, requires
  `job_events` with `(ingest_url, ingest_token)` or `(owner, grant)` (or both),
  and returns `{"ok": true, "sandbox_name", "namespace", "pod_uid"}`.
- `POST /v1/jobs/stop` stops a Sandbox in the configured `developer` namespace
  by `sandbox_name` or `(channel_id, thread_root)` (plus optional `agent_pubkey`)
  and returns `{"ok": true, "sandbox_name", "namespace", "state"}`.

See [Ghost Kitchen with Order Up](order-up.md) for the end-to-end direct flow
diagram and UID `10001`/`10002` isolation matrix.

`BUZZ_SANDBOX_PROVIDER_CONFIG` is a JSON object of Kubernetes
`provider_config` fields that the manager sets on every request, replacing
the request's own: a digest-pinned `image`, and usually `pod_options`
(Sandbox requires `active_deadline_seconds`), resources and
`service_account`. It may not set `namespace`, `context`, `identity_policy`
or `sandbox`, which the manager derives per request. The manager refuses to
start if the object is invalid. `buzz-backend-relay` clients send none of
these fields, so the manager needs this setting to serve them.

The manager's ServiceAccount (`sandbox-manager`) needs a Role in each
developer namespace: `sandboxes.agents.x-k8s.io` get, create, update, patch
and delete, `pods` get, list and watch, and `secrets` get, create and delete.
Recovery deletes the thread's recovery journal Secret once a newer
tombstone or the bound replacement supersedes it.

Grant Pod watch access before rolling out the manager. During binding and
startup it lists the named Pod and watches from the list resource version
only if still waiting. The agent container must be running in the original
Pod owned by the Sandbox. A closed watch or expired version triggers a fresh
snapshot within the same deadline. Allow direct clients time for both
120-second phases and API overhead. Ready Pods return immediately.
Grant watch on Sandboxes as well so recovery can observe Sandbox and Pod
deletion. If a deletion watch fails, recovery retries reads within its deadline.

Logs are JSON and name only event ids,
operations and codes. The `buzz_ws_client` target is capped at `info`,
because its debug logs quote whole relay frames.

**Enrollment.** `enroll` stores a developer's agent profile, so no one
needs Secrets Manager access to enroll. `buzz paseo setup` (which the Paseo
Ghost Kitchen Setup plugin runs) signs it with the owner key itself, with no `auth`
tag. The payload is `{"profile": <object>}`, where the profile is the
schema `voltage/images/buzz-agent/profile.py` validates, or part of it. A partial profile always carries `version` and
`owner_pubkey`. Any section (`git`, `github`, `via`, `models`), and any key
in a section, may be left out, and the stored value is kept. In `models`, a
string sets a credential and `null` removes it. Setting one of an exclusive
pair (`openai_api_key` and `codex_access_token`, or `anthropic_api_key` and
`claude_oauth_token`) removes the other. A `github` section carries both
`login` and `token`. Enroll Gemini through the manager's named work-account operation. The AWS profile schema rejects Gemini sign-in. On successful profile update, the manager removes the legacy Gemini field written by prerelease builds. If any earlier profile version had a Gemini sign-in, revoke that sign-in at Google before re-enrolling it. AWS version history can remain readable after a profile update.

After the authorization steps above, the manager checks, in order:

1. The signer is a configured developer's `owner_pubkey`
   (`unauthorized_owner`).
2. The profile's `owner_pubkey` is the signer (`profile_owner_mismatch`).
3. The profile's `developer` is that developer's ID
   (`profile_developer_mismatch`).
4. The profile has a partial profile's shape (`invalid_profile`).

Then, as the request's job, the manager:

1. Reads the stored profile with `secretsmanager:GetSecretValue`. With
   nothing stored, the profile must be complete (`invalid_profile`).
2. Merges the profile into the stored one.
3. Checks that the merged profile passes the port of `profile.py`'s
   `validate()` (`crates/buzz-sandbox-reaper/src/profile.rs`,
   `invalid_profile`).
4. If the request carries a `github` section, or nothing is stored, checks
   that `GET <BUZZ_GITHUB_API_URL>/user` with the token reports
   `github.login`, ignoring case (`github_login_mismatch`).
5. Calls `secretsmanager:PutSecretValue` on the developer's
   `profile_secret_arn` with the merged profile JSON, using the ambient AWS
   credentials (IRSA).

It replies `done` with `{"ok":true,"version_id":"<id>","profile":<summary>}`.
A failed read or write is `profile_store_failed`.

**Profile summary.** `profile`, with the payload `{}`, replies
`{"ok":true,"profile":<summary>}`, or `"profile":null` when nothing is
stored. The summary is:

```json
{"version_id": "<id>", "updated_at": "<RFC 3339>",
 "git": {"name": "<name>", "email": "<email>", "signing_key": true},
 "github": {"login": "<login>", "token": true},
 "via": {"profile": true, "op_token": true},
 "models": ["claude_oauth_token"]}
```

It names the GitHub login and the Git identity, and only whether each
credential is present. Replies are encrypted to the owner. Replies, logs and
refusal messages never contain a credential, except the owner's own Paseo
pairing password below; the serialized profile is zeroized after the write.
Neither the merge nor the write uses the filesystem.
The manager does not check the 1Password token (`op whoami`); the image
still refuses a profile it cannot load. A profile with an empty `developer`
gets the signing owner's developer ID before validation, so the client need
not know it.

**Paseo daemons.** With `paseo_daemons` in the config, each developer has one
always-on Paseo daemon (Deployment `paseo-daemon-<id>` in namespace
`buzz-paseo`): a low-privilege personal assistant that delegates work to the
developer's remote agents through the Buzz relay. Paseo apps pair with it
through the Paseo relay at `paseo_relay_endpoint` (`host:port`, default
`relay.example.invalid:443`), always over TLS. Before first enrollment, an operator
reserves the gateway with `buzz-sandbox-reaper reserve-paseo-gateway`
([`reserve_paseo_gateway.rs`](../crates/buzz-sandbox-reaper/src/reserve_paseo_gateway.rs)),
then admits it to the community and channels
([Enroll and grant](agent-gateway-key.md#enroll-and-grant)).
The reservation uses the existing `paseo-daemon-<id>` Secret in `buzz-paseo`.
Its `buzz.voltage.cloud/paseo-state=reserved` annotation identifies a complete
reservation containing only the gateway key. Required runtime pairing keys remain
absent, so the Terraform Deployment cannot start the daemon container.
Kubernetes elects the create winner; retries return the committed public key.
Enrollment atomically replaces the same resourceVersion with complete runtime
fields and state `active`. No RBAC or manager configuration format change is needed.

Within a manager with `paseo_daemons` enabled, an existing reservation or active
Secret selects hosted enrollment. Without either, developers can enroll a
Sandbox profile while the daemon Secret stays absent. `paseo_enabled` still reports
manager capability; `paseo_gateway_reserved` separately reports custody readiness.
Current setup refuses an explicit unreserved response before credential extraction,
semantic validation or enrollment. Malformed structured JSON or wrong field types
remain local syntax errors without manager contact. Valid-shaped input is
reservation-checked before login or via configuration validation and file reads.
Older responses without the new field retain their existing setup behavior.
Explicit daemon credentials without a reservation are refused.

Legacy Secrets require verified operator adoption (`reserve-paseo-gateway --adopt-legacy-gateway`)
before the new manager starts. Inventory every configured ID with an existing daemon Secret,
including Sandbox-only IDs and absent or disabled Deployments. Adoption changes metadata only, preserving runtime
data and pairing. Old writers must be drained before adoption because they discard
new annotations. Current config alone cannot prove an old owner's binding.

`enroll` then also:

1. Checks that a gateway belongs to the configured developer and owner before
   staging credentials. The same Secret carries developer and owner binding in metadata.
   Unadopted legacy runtime Secrets fail closed.
2. After validation and the GitHub check, reads the binding again before writing.
   If the Secret is reserved, generates pairing fields and uses the
   reserved gateway. An existing runtime Secret keeps its pairing and gateway.
   A failed read or malformed identity returns `paseo_store_failed`.
   The runtime Secret holds these keys:

   | Key | Value |
   | --- | --- |
   | `PASEO_PASSWORD` | 32 random bytes, unpadded base64url |
   | `PASEO_SERVER_ID` | `srv_` plus 9 random bytes, unpadded base64url |
   | `PASEO_DAEMON_KEYPAIR` | JSON `{"v":2,"publicKeyB64","secretKeyB64"}`, a NaCl box keypair |
   | `BUZZ_PRIVATE_KEY` | The reserved or existing secp256k1 gateway secret key, 64 hex characters |
   | `BUZZ_PASEO_AGENTS` | The developer's registered agents, below |
   | `CLAUDE_CODE_OAUTH_TOKEN` | `models.claude_oauth_token`, when set |
   | `github_read_token` | The optional daemon Git read token, below |
   | `CODEX_ACCESS_TOKEN` | Optional workspace token for the profile assistant |
   | `codex_login` | Activated broker grant, projected as a file only |

3. Writes the Secret before the profile. A failure returns
   `paseo_store_failed` and leaves the profile unchanged. If the profile
   write fails, retrying enrollment preserves the same pairing and gateway
   identity while rewriting the profile-derived fields. A shared login keeps
   the prior grant until the manager stores the profile and activates the
   new login. If publishing that grant fails, run setup again to retry.

The profile's GitHub token, 1Password, API keys, and upstream ChatGPT refresh token
never reach the daemon. Its only Git credential is the optional
`github_read_token`: a fine-grained token for selected repositories, which the
developer sends in the enroll payload as `{"paseo": {"github_read_token":
"github_pat_..."}}`, beside the profile and never inside it. The manager
checks only its form; give it read-only Contents and Pull requests access,
because the manager cannot see its permissions. Omitting `paseo` keeps the
stored token. To remove it, send `{"paseo": {"github_read_token": null}}`;
`"paseo": null` is refused.
The gateway needs an owner-signed grant before it can drive remote agents.
While that grant is live, shared-task admission judges this daemon gateway as
the owner whose Secret holds it, so its handoffs and its mentions of shared
teammate agents get the owner's result
([Gateway keys](agent-gateway-key.md#shared-tasks-and-handoffs)).
To rotate both identities, first revoke the old gateway grant and have an
operator retire the old gateway key's community membership, and confirm both.
Follow [revocation and failure behavior](agent-gateway-key.md#revocation-and-failure-behavior).
Shared admission recognizes a managed gateway while its daemon Secret exists
in either reserved or active state. Retire the old key's community membership
before deleting that Secret.

`BUZZ_PASEO_AGENTS` is a JSON array of objects with `id`, `label`, `agent`,
and an optional legacy `channel`. It includes every valid registration from
the developer's `buzz-mobile-launch-*` Secrets on the manager's relay
(`BUZZ_RELAY_URL`), subject to the bounds below.

- `agent` is the registered agent's hex public key.
- `channel`, when present, is the frozen legacy channel from the registration's
  `buzz.voltage.cloud/paseo-channel` annotation. Deploys and starts never write
  this annotation. Registrations without a valid annotation omit `channel`.
- `label` is the launch's `BUZZ_ACP_DISPLAY_NAME` (`launch.env`, then
  `launch.policy_env`, then `env_vars`), or `Agent <first 8 hex>`.
- Shared namespaces can contain several owners' registrations for one agent.
  Select one per agent before assigning IDs or applying the cap. Prefer legacy
  entries, ordered by label, key, then channel. Otherwise prefer creation time,
  key, then label. Identical entries produce the same provider.
- Legacy entries keep their existing `id` rule, computed among legacy entries
  only: the label's slug, with a key suffix for reserved or repeated slugs.
- Other entries use `<label-slug>-<first 8 hex of agent key>`. If this ID
  collides with a legacy ID or another new entry, use `<label-slug>-<full key>`.
  A forced prefix collision expands both new entries, including an existing
  provider. Otherwise adding an agent preserves existing IDs.

Each successful registering deploy refreshes `BUZZ_PASEO_AGENTS` in an
existing daemon Secret and preserves its other keys. A successful start also
retries this refresh. A failed refresh adds `paseo_sync` to the successful
response; it does not report the committed launch as failed.
Enroll again to rebuild the list from saved registrations. Repeating a deploy
with the same `request_id` only replays its first answer.

The list holds at most 64 agents. Legacy entries come first, sorted by label
and key. Other entries follow by registration Secret `creationTimestamp`,
then key. A later-second registration cannot displace an existing provider
at the cap. Within the same second, a smaller key can displace a larger key.
The manager reads at most 256 registrations and logs a warning on truncation.
Without an existing daemon Secret, a launch writes none. The daemon reads its
environment at startup, so Secret changes apply at its next restart.

Deploy PR 5's workspace-aware daemon image before this manager change (PR 6).
Older `providers.mjs` rejects entries without `channel`: startup exits 64,
and the watcher retains old providers. After PR 6 deploys, PR 5's image is the
rollback floor. Roll the manager back below PR 6 before using an older image.
A PR 6 rollback restores annotation writes; agents without annotations lose
providers. Reapplying PR 6 can change IDs for agents annotated during rollback.

The `enroll` and `profile` replies then add the pairing the owner opens in a
Paseo app. Neither the daemon secret key nor the gateway secret key is returned:

```json
"paseo": {"password": "<base64url>", "server_id": "srv_<id>",
  "offer_url": "https://app.paseo.sh/#offer=<base64url ConnectionOfferV2 JSON>",
  "gateway_pubkey": "<64 hex characters>"}
```

The `profile` reply also includes `paseo_enabled`, including when no profile or daemon Secret exists.
The `profile` and `enroll` replies include `developer`, the requester's developer ID, so a client can
build an `enroll` profile without asking for it.
Clients can distinguish disabled provisioning from a missing Secret and idempotently re-enroll without replacing stored credentials.
Older clients ignore this additional field.

The offer is the daemon's own encoding: `{"v":2,"serverId","daemonPublicKeyB64",
"relay":{"endpoint":"<paseo_relay_endpoint>","useTls":true}}`, unpadded
base64url. The daemon gets no profile, IAM role, or Kubernetes token, and no
Git credential other than its optional read token. The manager's ServiceAccount needs `secrets` get, create, and
update in `buzz-paseo`, and nothing else there.

**Pairing a Paseo app.** The developer runs
`buzz paseo pairing --manager <manager-pubkey>` with their own key
(`BUZZ_PRIVATE_KEY`, not delegated auth) and their community's `BUZZ_RELAY_URL`.
No Kubernetes access is needed. The command sends the encrypted
`profile` request. On an interactive terminal's stderr, it then prints a QR code
and the matching link, `https://app.paseo.sh/#connect=<URI-encoded
relay://<endpoint>/<server id>?key=<daemon public key>&ssl=true&password=<password>>`.
This is Paseo's own connection URI. The Paseo apps take it from Scan QR, from a
pasted pairing link, or from an opened link, and pair without asking for the
password. Anyone with the QR code or the link can use the daemon, so treat both
as the password. The command also prints the password by itself. It refuses
redirected stderr. Its stdout JSON holds only `offer_url`, `server_id`, and
`gateway_pubkey`. The daemon's own "Pair a device" dialog in Paseo shows only
the `#offer=` link, which has no password.

**The relay provider.** `buzz-backend-relay` (`crates/buzz-backend-relay`)
speaks the provider protocol on stdin and stdout like
`buzz-backend-kubernetes`, and advertises `info`, `deploy`, `stop` and
`recover`. `info` and every local refusal answer without contacting the
relay. Its `provider_config`, with no other field accepted:

| Field | Required | Value |
| --- | --- | --- |
| `relay_url` | yes | `wss://` URL of the community relay the manager listens on; `ws://` only to a loopback host |
| `manager_pubkey` | yes | the manager's key, 64 lowercase hex |
| `timeout_seconds` | no | 1 to 900, default 600: how long the manager has to finish a request |
| `sandbox` | yes, at launch | as for Kubernetes; a client stores `true` and binds the thread at launch |
| `identity_policy` | yes, at launch | as for Kubernetes |

For `deploy` and `stop` it runs the Kubernetes provider's checks that
precede cluster contact (the `sandbox` scope and the approved identity),
then:

1. It connects to `relay_url` as the agent (`private_key_nsec`), with the
   payload's `auth_tag` in NIP-42 AUTH, and subscribes to kind `24210`
   events `p`-tagged to the agent.
2. It publishes one request to `manager_pubkey`. The payload is the stdin
   request with `provider_config` reduced to `sandbox` and
   `identity_policy`; the `request_id` is the stdin one, or a new UUID.
3. It waits for the `done` reply, skipping `accepted`, `progress` and any
   event that is not the manager's reply to this request, and prints the
   manager's response unchanged.

It answers `manager_unavailable` if nothing accepts the request within
30 s, `manager_timeout` if `done` does not arrive within `timeout_seconds`,
and `relay_unavailable` for a relay failure.

Limits of this version:

- One replica. The replay cache and the request records are in memory, so a
  restart forgets them. The 60 s freshness window still refuses old events.
- The manager reconnects with backoff from 1 s to 60 s. At shutdown it
  aborts running requests. Deploy and stop are idempotent and journaled, so
  a retry resumes them.
- No `progress` replies and no health listener.

### Distribution

This fork has no release workflow for provider binaries. Build one with
`cargo build --release -p buzz-backend-kubernetes` (or `-p buzz-backend-relay`)
and install it to `~/.local/bin`, which is already on the discovery path.
The Sandbox manager links the Kubernetes provider as a library and needs no
binary. v1 ships no Windows binary [DECISION B]; bundling into a client app
is deferred [DECISION D].

## Conformance

Obligations are split by layer per §Launchers: the **[L1] agent/harness
contract** binds every launcher; the **[L2] provider/deployer contract**
binds provider-managed launches; the **[L3] binding policy** here is the
Kubernetes binding's own. A non-provider launcher (bash script, systemd
unit) owes only the L1 items; a provider on a different substrate owes
L1 + L2 and writes its own L3 realization of the generic L3 property.

### [L1] Launcher conformance — every launcher

A launcher — client, provider-deployed pod, systemd unit, bash script —
is conforming iff:

1. It launches the harness with a **valid, nonempty identity**: a
   parseable private key, a relay URL, and an auth tag or resolved owner
   pubkey — refusing to launch rather than launching identityless (I1's
   property, enforced wherever the env is assembled).
2. It does not suppress the harness's promises on a remote agent:
   presence stays enabled (`BUZZ_ACP_NO_PRESENCE` never set — remotely,
   presence is the only signal, I3), and the inactivity knob
   (`BUZZ_ACP_EXIT_AFTER_INACTIVITY`) carries the owner's *deliberate*
   lifetime policy, never an accidental passthrough of user env (I5; the
   reserved-key rule is the provider path's realization of this).
3. The substrate's **termination signal reaches the harness process**,
   with enough grace for its full graceful shutdown before force-kill (I3
   staleness minimization). "Allows" is not enough — a wrapper that
   swallows the signal conforms to nothing.
4. Intentional termination (owner `!shutdown`, inactivity reap) exits
   through the harness's graceful path under the **pinned clean-exit
   contract** (intentional exit ⇒ exit code 0 — Known Defect 6 until the
   contract lands).
5. Any supervisor the launcher configures **never restarts an intentional
   clean exit** (I5). `Restart=always` and equivalents are non-conforming
   at this layer no matter what the substrate calls them.

### [L2] Provider conformance — provider-managed launches

A provider is conforming iff, in addition to deploying only L1-conforming
invocations:

1. `info` and `deploy` implement the wire contract (§Provider
   Protocol), including one-JSON-in/one-JSON-out and in-band
   `{"ok": false}` errors. **Exit codes carry exactly one bit** — zero =
   the operation's output is trustworthy, nonzero = failure regardless of
   stdout (§Invocation's rule restated from the provider's side): a
   provider MUST exit nonzero on any crash path and MUST NOT encode
   structured meaning in nonzero values, because `D` discards partial
   output rather than interpreting codes.
2. It never requests or accepts credentials through
   `provider_config` (I2).
3. It builds agent identity env from top-level payload fields, never
   from `env_vars` (reserved-key rule), applies §Launch data mechanically —
   three-tier precedence, host-resolved re-derivation, no re-merge of
   legacy `env_vars`, no provider-side model/provider mapping — and refuses
   a deploy that resolves neither `auth_tag` nor `launch.owner_pubkey`, or
   whose provider is `relay-mesh`.
4. `deploy` implements the reconciliation loop (I4), stated
   substrate-neutrally: identity derived from the nsec before any
   mutation; candidates verified by **full-identity evidence** before any
   action; live (= **started**: the harness process confirmed running, not
   merely the body accepted) → strict no-op (zero mutation); never-started
   states classified by evidence, not by substrate status strings
   (provably-broken → fenced replace; recoverable + same recorded create
   intent → observe, never delete, on this call or any later one;
   recoverable + divergent intent → fenced replace); every read that can
   authorize a destruction uses most-recent semantics; every destructive
   write is **fenced to the exact observation that authorized it**
   (compare-and-delete — the write fails if the object changed since the
   read) and touches only objects carrying the provider's **management
   marker** (the auto-repair fence, §Deploy State Machine);
   same-status-code conflicts discriminated by a **machine-readable
   conflict discriminator**, never the status code alone; success only on
   confirmed harness start; conflicts converge by re-entry;
   delete-of-absent is success.
5. It emits no secret material in any output (belt to `D`'s
   redaction suspenders).
6. **Generic L3 obligation:** its binding *documents* how it realizes each
   L2 term on its substrate, and how the owner's lifetime policy (bounded
   vs indefinite) and clean-exit restart behavior are realized there —
   stating the properties in its own vocabulary, not skipping them.

### [L3] Kubernetes binding conformance — this binding

The realization the two lists above require, in this binding's vocabulary:

1. Each L2 item-4 term maps to the mechanism in §Deploy State Machine:
   full-pubkey annotation for identity evidence, container `state.running`
   for "started", `resourceVersion`-unset quorum reads for most-recent
   semantics, UID+`resourceVersion` delete preconditions for fencing,
   `Status.reason` as the 409 discriminator, and the
   `app.kubernetes.io/managed-by` + binding-version labels as the
   management marker.
2. The deployed invocation realizes the lifetime policy the owner chose
   (I5) through this binding's `inactivity_seconds` field: `> 0` →
   a working inactivity bound and `restartPolicy: Never`; `0` (the
   blessed indefinite opt-in) → no bound and `restartPolicy: OnFailure`,
   **only after both prerequisites land** — the pinned exit-code contract
   (I5 ordering rule) *and* the crash-loop classification row (§Pod
   shape); until then the provider MUST refuse the combination.
3. The harness is the deployed container's **signal-receiving process**
   (PID 1 or the target of the pod's termination signal — §K8s
   Entrypoint's `exec` rule), and `terminationGracePeriodSeconds` carries
   the declared grace budget (§Pod shape).

Conformance is testable without mechanization: a fake-provider harness can
exercise L2 items 1–3 and 5 over the wire contract — including the pre-secret
negotiation gate (§Discovery): an incompatible **or absent**
`protocol_version` MUST be rejected before any request carrying
`private_key_nsec` is sent; a **same-inode content rewrite** of the
resolved binary after resolution MUST NOT reach the deploy invocation
(the staged artifact still carries the bytes that answered `info`); and a
**pathname swap after validation** — the resolved path re-pointed at a
different file between the gate's checks and process spawn — likewise
MUST NOT redirect the nsec (both cases are exactly what path+metadata
comparison misses) — and an envtest/kind suite
can drive L2 item 4's reconciler against a real apiserver — concurrent
deploys, a deletion-marked pod, terminal restart, an annotation-mismatch
collision, and SIGTERM→presence-offline for the L3 items. Three families of
cases are mandatory because they were the review-found failure modes:
**startup discrimination** (slow-but-valid scheduling → poll-then-succeed;
`Unschedulable` during scale-from-zero → observed until the autoscaler
provisions capacity, then success — never delete, **including when
provisioning completes only after the 600s deadline**: the original pod
identity and `creationTimestamp` survive the expired call and become the
no-op winner on a later deploy, the case that pins the anti-livelock rule;
a label-and-annotation-matching object **without the management marker** →
never deleted, never GC'd, reported (the auto-repair fence under test);
referenced Secret *confirmed absent* → preconditioned delete-recreate or
actionable error, never silent success or no-op; a **never-started winner
is repairable** — pod exists, Secret absent, container never started: a
later deploy MUST delete-and-recreate rather than no-op, the test that pins
started-not-phase as the no-op criterion; and the **classification→DELETE
race** — the container transitions to running between the classifying read
and the delete: the UID+resourceVersion precondition MUST fail and the
live agent MUST be preserved) and the **GC/attempt interleaving** (attempt B's
preflight GC running between attempt A's Secret create and pod create MUST
NOT delete Secret A — the §K8s GC age gate under test; provider death after
Secret create → the age gate protects, then a later GC reaps; and a
**provider local clock fast beyond the margin** MUST NOT delete an
in-flight Secret — cheap with a fake clock, and the same-clock rule's
skip-on-absent-`Date` arm is exercised by stripping the header). A third
family pins the **divergence discriminator and the 409 split**: a failed
delete precondition (code 409, reason `Conflict`) → re-read and
re-classify, never the create-conflict cleanup/adoption path; a create
conflict (code 409, reason `AlreadyExists`) → loser-Secret cleanup and
winner adoption, never treated as a failed delete; identical desired
intent + permanently-Pending pod → no delete across arbitrarily many
Starts, regardless of age; a resource/image correction against a
never-started pod → fingerprint differs, preconditioned
delete-and-recreate (the wedge-escape case); the same correction against
a **started** pod → strict zero-mutation no-op; admission
defaulting/mutating the live pod → no false divergence (the comparison
uses the recorded annotation); the fingerprint serializer property,
asserted structurally — changing only Secret *values* or the generated
Secret *name* leaves the fingerprint unchanged, changing any
fingerprinted pod-create field changes it (equivalently: the serializer
has no access to Secret data or attempt identity); and the
conflict-path asymmetry — two no-instance contenders with different
payloads: the create loser adopts the elected winner rather than
deleting it for divergence, while a subsequent deploy observing that
never-started divergent winner replaces it. A model checker is
the wrong tool here: the failure modes found in review were wrong
*abstractions of Kubernetes* (a nonexistent `Terminating` phase, non-atomic
delete, phase-as-readiness, non-atomic Secret→pod against GC), which a
hand-written model would have reproduced convincingly.

## Known Defects (at `28ae6cd21`)

**Citation pin:** every `file:line` reference in this document was verified
against `28ae6cd21` — the commit at which this spec merged to `main`.
References are to that tree; a later commit may offset them. The `desktop/`
code that these defects and §Implementation Correspondence cite belonged to
the upstream desktop client, which this fork removed.

Desktop- and harness-side, discovered during this design:

1. **Windows discovery id pollution**: the `.exe` suffix survives into the
   provider id, which then fails id validation at deploy — dropdown-visible,
   probe-fine, deploy-broken. Fix is a suffix strip in discovery. (v1
   provider scope is macOS+Linux regardless — [DECISION B].)
2. **Provider env inheritance**: `invoke_provider` passes the desktop's
   environment through unmodified; combined with launchd's minimal PATH this
   breaks kubeconfig exec plugins. Mitigated provider-side (§K8s Auth);
   a desktop-side PATH augmentation would fix the class.
3. **Deploy payload bypasses the launch resolver** (the prerequisite this
   spec names for §Launch data — a desktop code change, not spec text).
   At `28ae6cd21`, `deploy_payload_json` serializes raw record bytes and a
   three-layer `merged_user_env` where the local spawn uses
   `resolve_effective_harness_descriptor`'s six-layer resolution. Concrete
   consequences, each verified in review: (a) no per-runtime model/provider
   env — a remote goose agent silently ignores the user's model choice, and
   `provider_locked` runtimes would receive vars the desktop deliberately
   withholds; (b) persona-derived `agent_command` and definition-provided
   `agent_args` serialize as blank/empty — a different command line than the
   identical local agent; (c) no `owner_pubkey` — a null-`auth_tag` agent
   cannot match `!shutdown` (it *answers* it), stranding §Stop; (d) spawn
   policy (`BUZZ_ACP_RELAY_OBSERVER`, runtime `default_env` such as
   `GOOSE_MODE=auto`, team instructions, session title, lazy-pool selection)
   is absent — remote pods run different observer/approval semantics
   (`BUZZ_ACP_DEDUP`/`BUZZ_ACP_MULTIPLE_EVENT_HANDLING` are *not* on this
   list: the local writes match the harness defaults, §Launch data); (e) a
   mesh-provider agent deploys pointed at a loopback URL that cannot exist
   in the pod instead of being refused. Until `deploy_payload_json` emits
   the `launch` block, no provider can conform to §Launch data, and the
   current payload MUST be treated as insufficient for a
   semantics-preserving remote launch. **Security follow-through:** once
   secrets can arrive via `launch.env`, desktop redaction MUST collect
   candidate values from `launch.env` (and `launch.policy_env`) as well as
   legacy `agent.env_vars` — at `28ae6cd21`, `env_secrets_from_request`
   reads only `agent.env_vars` (`backend.rs`), leaving a
   definition/persona-layer secret outside the literal-value scrub.
   Conformance: a provider that echoes a launch-only secret into an error
   must come back redacted.
4. **The I5 reaper does not exist, and its natural home is a trap**
   (harness code prerequisite). `BUZZ_ACP_EXIT_AFTER_INACTIVITY` appears
   nowhere in the harness at `28ae6cd21`; §Auto-Stop is a design, not a
   description. Worse, the obvious attachment point — the existing 30s
   maintenance tick — is gated on `pool_ready` (`lib.rs:1743`), which under
   `lazy_pool` only becomes true when work arrives, so a never-mentioned
   lazy pod would never evaluate the bound: I5 dead in its most important
   case (§Auto-Stop mechanism rule). The implementation MUST run the expiry
   check on a pool-independent timer and MUST add the env var to
   `RESERVED_ENV_KEYS` in the same change.
5. **The deploy path never checks `protocol_version`** (desktop code
   prerequisite). `provider_deploy` (`backend.rs`) sends the nsec-bearing
   `deploy` request without any preceding `info` on the same resolved
   executable; §Discovery's pre-secret negotiation gate is a design, not a
   description, until the deploy command performs
   resolve-once → stage-and-digest → `info` → explicit-version check →
   `deploy`, both invocations running the staged bytes.
6. **The clean-exit contract is emergent, not defended** (harness code
   prerequisite; gates `OnFailure`). At `28ae6cd21`: the graceful path
   returns `Ok(())` (`lib.rs:2723`), and owner `!shutdown` (`:2045`),
   Ctrl-C (`:1635`), and
   SIGTERM (`:1644`) all route into the same shutdown channel — so clean
   stops exit 0 *today*, but no distinguished exit code exists and no test
   pins "intentional exit ⇒ 0"; every `process::exit(1)` in the crate is a
   startup failure. Until a
   pinned, tested exit-code contract lands, no supervisor restart policy
   (`restartPolicy: OnFailure`, systemd `Restart=on-failure`) may be
   deployed against the harness: a refactor returning `Err` from a drain
   timeout would silently convert every clean stop into a restart loop —
   I5 defeated with no failing test (I5 ordering rule).
7. **The shutdown tail overruns the declared grace budget at default
   config** (harness code prerequisite). At `28ae6cd21`: the post-drain
   reap segment
   (`lib.rs:2664-2688`) runs *after* the 30s drain timeout closes
   (`:2636,:2657`) and serially awaits a 5s post-SIGKILL wait per occupied
   slot (`acp.rs:436`) — that segment alone reaches ~87s at the desktop's
   default parallelism of 10 (`types.rs:814`; #3038 lowered it from 24),
   ~197s at the harness cap of 32 (`config.rs:293`), against the binding's
   60s grace; and it is not the whole tail — the wake-task drain
   (`:2612`) and awakened-pool shutdown (`:2620-2624`, per-slot loop
   `:3747-3751`, no timeout) precede it (§Stop), so the total is
   unbounded by today's segment timeouts. The fix is one shared deadline
   across the entire post-signal
   path with a reserved finalization slice (≥ the finalizers' declared
   bounds, currently 2s presence + 5s relay close = 7s) for presence
   `offline` and
   relay close, child cleanup degrading first (§Stop); natural home is the
   same harness change as the I5 reaper (defect 4).
8. **Cleared numeric config fields ship as strings** (desktop code
   prerequisite, raised by blessing `0`). `coerceConfigValues`
   (`desktop/src/features/agents/ui/ProviderConfigFields.tsx:6` at
   `28ae6cd21`) skips numeric coercion when the value is `""`, so a
   *cleared* numeric field reaches the provider as a JSON string instead
   of a number. Blessing `inactivity_seconds: 0` makes clearing that
   field a legitimate user action, so the empty-string arm now sits on a
   documented path: the provider receives `""` where the schema says
   integer, and "0 MUST NOT be rejected" cannot protect a value that
   never parses as 0. Fix is desktop-side (map cleared numeric →
   omit-or-default, never `""`); provider-side, a non-numeric value for a
   numeric field is an in-band error, not a silent default.

## Implementation Correspondence

| spec concept | code |
|---|---|
| Discovery, resolution rule | `desktop/src-tauri/src/managed_agents/backend.rs` (`discover_provider_candidates`, `resolve_provider_binary`) |
| Invocation, output caps, exit rule | `backend.rs` (`invoke_provider`) |
| Pre-secret negotiation gate | *to be added*: `backend.rs` deploy path — resolve-once → stage-and-digest → `info` → explicit-version check → `deploy` on the staged bytes (Known Defect 5) |
| Redaction | `backend.rs` (`redact_secrets_with`) |
| I2 validation | `backend.rs` (`validate_provider_config`) |
| I1 refusal, payload | `desktop/src-tauri/src/commands/agents_deploy.rs` |
| Launch resolver (shared with local spawn) | `desktop/src-tauri/src/managed_agents/readiness.rs` (`resolve_effective_harness_descriptor`); `launch` block emission *to be added* to `agents_deploy.rs` (Known Defect 3) |
| Mesh rewrite (why relay-mesh is non-deployable) | `desktop/src-tauri/src/managed_agents/relay_mesh.rs`; create-time rejection in `commands/agents.rs` (`normalize_relay_mesh`) |
| Reserved-key strip | `desktop/src-tauri/src/managed_agents/env_vars.rs` (`RESERVED_ENV_KEYS`) |
| Unconditional deploy on Start | `desktop/src-tauri/src/commands/agents.rs` (`start_managed_agent`) |
| Presence publish / offline-on-exit | `crates/buzz-acp/src/lib.rs` (`publish_presence`, shutdown path) |
| `!shutdown` owner check | `crates/buzz-acp/src/lib.rs` (main loop) |
| Graceful shutdown path (budget enforcement *to be added* — Known Defect 7) | `crates/buzz-acp/src/lib.rs` (pool shutdown, then drain / reap / presence / relay close) |
| Clean-exit exit-code contract | *to be added*: `crates/buzz-acp` distinguished exit codes + pinning test (Known Defect 6; gates `OnFailure`) |
| Auto-stop flag | *to be added*: `crates/buzz-acp/src/config.rs` + a pool-independent timer (NOT the `pool_ready`-gated maintenance tick — Known Defect 4) + `RESERVED_ENV_KEYS` entry |
| Kubernetes binding | `crates/buzz-backend-kubernetes` |
| Sprig image | `Dockerfile.sprig` (no publishing workflow in this fork; Voltage runs `voltage/images/buzz-agent`) |

## Open Decisions

Marked `[DECISION]` inline; consolidated:

- **A. Nest scaffolding** — should the image entrypoint scaffold the agent
  workspace (AGENTS.md, RESEARCH/, …) that the desktop's `ensure_nest`
  provides locally? Recommendation (revised): **workspace becomes a
  protocol field the desktop states**, not an image-baked behavior — the
  desktop resolves the nest content it would have written locally and
  carries it in the launch data, so every substrate materializes the same
  workspace from the same source of truth and the image stays
  scaffold-free. An image-side template crate was the earlier
  recommendation; it loses because it forks the nest definition into a
  second implementation that drifts from `ensure_nest`.
- **B. Windows scope** — fix the `.exe` discovery bug in the desktop now;
  ship Windows provider binaries only on demand. Recommended as stated.
- **C. Config budget** — the 9-field v1 set above. Recommended as stated.
- **D. Desktop bundling** — `~/.local/bin` install only for v1. Recommended
  as stated.
- **E. Running-pod semantics** — no-op (recommended, both reviewers) vs
  forcible recycle on Start. Ruled: **per-binding policy**, with one
  universal property every binding must preserve — no sequence of Starts
  yields two live instances in one scope (I4). The Kubernetes binding
  keeps strict no-op in v1; a recycle affordance, if a binding adds one,
  is stop-then-start, never delete-under-a-live-agent.
- **F. Mesh deployability** — the spec refuses relay-mesh agents
  pre-mutation in v1 (§Launch data: the transport is desktop loopback;
  serializing it fails identically but invisibly). Reviewer consensus is
  refusal; ratification requested because it makes a visible product cut
  (shared-compute agents are local-only until an in-image mesh client
  exists).
- **G. Remote override semantics** — the spec keeps local semantics: user
  env continues to beat Buzz behavior defaults remotely (three-tier
  precedence, §Launch data), because the alternative is a quiet behavior
  fork between local and remote spawns of the same record. Flagged because
  it is a policy statement about what power users may do to remote pods.
- **H. Startup budget** — with deploy success now requiring container start
  (§Deploy State Machine), the 600s operation deadline is the de facto
  cold-pull / scale-from-zero budget. The spec fixes the semantics
  narrowly: the deadline bounds how long one Start waits synchronously —
  never when anything is destroyed (recoverable startup is observational
  across calls, so a cluster whose autoscaler `new-pod-scale-up-delay`
  exceeds 600s degrades to "Start reports unconfirmed, a later Start
  adopts the now-running pod", not a livelock). The remaining SLO ruling
  is UX-only: is ten minutes of synchronous waiting the right ceiling for
  the intended cluster class?
- **I. Never-started escape hatch** — the create-intent fingerprint
  (§Deploy State Machine) lets a config *change* replace a never-started
  pod, closing the config wedge. Ruled on the vision-consistency half:
  Start-time auto-repair of never-started bodies is legitimate, **fenced
  to Buzz-authored, positively identified residue** (§Deploy State Machine
  auto-repair rule) — the vision's "never-started body is operator
  residue" line gains that qualifier rather than being waived. The
  remaining product question: does v1 owe users an explicit in-product
  "clear this stuck deployment" affordance for a never-started pod whose
  config they have *not* changed (a genuinely slow or broken cluster)?
  Both reviewers agree on the mechanism; this is the remaining product
  question layered on top of it.

## Summary

Remote agents extend Buzz's managed-agent model across a deliberately thin
boundary: one untrusted binary, two JSON operations, and a relay. The
client's obligations end at a well-formed, fail-closed deploy payload; the
provider's obligations are convergence and honesty about state; the agent's
obligation is to honor its owner's lifetime choice — bounded by default,
indefinite by declaration, and in either case final when told to stop.
Everything else — status, control,
memory — was already on the relay, which is why the design holds: the relay
was the management plane all along, and the client was only ever one of
its doors.

### Owner edits of existing registrations

The encrypted `agentconfig` operation lists, reads or updates existing registrations.
The configured owner must sign directly, without an agent attestation or gateway delegation.
The manager derives the namespace from that owner.
It checks the registration name, owner, agent, relay and saved signing identity before returning settings.

`list` accepts `relay`. It returns `agents` and `truncated`.
Each entry holds an `agent` key and a display `name` from the registration's `BUZZ_ACP_DISPLAY_NAME`, or a name from the key.
The list contains every registration that this owner holds on that relay and that passes the `read` checks.
It does not use a local import journal, so a clean host finds agents created in Buzz Desktop.
It returns at most 64 entries, sorted by name; `truncated` is true when more exist.
Custom launches remain listed; `read` refuses them as unsupported.
Unsupported launches are those with a custom command, nonempty launch arguments, a `BUZZ_ACP_SYSTEM_PROMPT_FILE`, or stored model or effort values that the editor cannot show.
A buzz-agent launch without a model still reads; an `apply` must name one.

`read` accepts `agent` and `relay`. It returns `agent`, `revision`, `settings` and `recovery`.
`settings` contains only `runtime`, `model`, `effort` and `instructions`.
Stored instructions that exceed either `apply` size bound below cannot travel in a reply.
For them, `instructions` is null and `recovery` is `{"code": "stored_instructions_unavailable", "stored_bytes": N}`; otherwise `recovery` is null.
The agent stays listed and readable with its revision, and the manager keeps the stored text unchanged.
A read never truncates the text or reports it as empty.
A null `instructions` is not a valid `apply`, so a client cannot restate the read: the owner must replace the instructions with new text or clear them with an empty string.
The manager does not return environment values, credentials or the launch payload.
Custom launch commands and nonempty launch arguments are unsupported by this editor.

`apply` also requires the displayed `revision` and complete `settings` object.
Every `settings` field is required, including `model` and `effort` when they are null.
An omitted field is refused, never read as a clear.
`instructions` may use at most 16384 UTF-8 bytes, and at most 32768 bytes as a JSON string with quotes and escapes.
The second bound keeps every request and reply inside one session-control envelope.
The manager replaces the registration only at that Kubernetes resource version.
A conflict requires a fresh read and user review; it never retries against a newer version.
A receipt annotation permits an identical retry after a lost response or manager restart.
When a replace conflicts, the manager reads the registration again.
If it holds this apply's exact receipt and settings, a concurrent copy of this apply won, and the manager returns that result.
Any other conflict is refused.
A later agent-signed deploy replaces the settings and removes the receipt.

The editor changes only its runtime command and owned model, effort and instruction variables.
A runtime switch also applies the stock harness default: switching to buzz-agent sets `MCP_HOOK_SERVERS=*` unless either tier already sets it, and switching away removes that stock value.
It clears those variables at both environment precedence tiers before writing the selected values.
A null model or effort removes the override. Empty instructions remove the agent prompt override.
All other launch fields and environments remain unchanged.
The existing start path still validates the saved launch before invoking the provider.
Running threads keep their current configuration; new sessions use the updated registration.

The registration JSON remains version 1 with the same fields.
An older manager can read the updated registration and ignore the receipt annotation.
Deploy the matching manager before distributing the matching Ghost Kitchen Setup bundle.
An older manager refuses the additive operation; the existing agent-signed editor remains available.
