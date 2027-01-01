# Ghost Kitchen specs and design notes

This directory holds the relay's protocol specs and design records. Voltage's
runbooks for its own deployment live in [`voltage/`](../voltage/), and the
relay deployment guide is the [chart README](../deploy/charts/buzz/README.md).

**Start here:** the [architecture overview](architecture-overview.md) shows
the components, how a Paseo prompt reaches a Sandbox and returns, and how
Order Up jobs differ.

## Relay operations and database

| Document | Covers |
|---|---|
| [database.md](database.md) | Schema-change rules: read before touching `migrations/` or `schema/` |
| [data-backfills.md](data-backfills.md) | How to repair existing rows outside migrations |
| [partition-catalog-monitoring.md](partition-catalog-monitoring.md) | Partition audit metrics and alert rules |
| [usage-metrics.md](usage-metrics.md) | Relay usage and storage gauges |
| [trace-diff.md](trace-diff.md) | Record relay spans with `BUZZ_TRACE_FILE` and compare two runs |
| [storage-accounting.md](storage-accounting.md) | The optional S3 storage snapshot job |
| [thread-window-deployment.md](thread-window-deployment.md), [artifact-sync-deployment.md](artifact-sync-deployment.md) | Rollout notes for the indexes their migrations add |
| [profile-search.md](profile-search.md) | `POST /profiles/search` |
| [bridge-channel-window.md](bridge-channel-window.md) | The `/query` channel window extension (spec: NIP-CW) |
| [git-on-object-storage.md](git-on-object-storage.md) | Git refs and objects on S3, with a formal safety proof |
| [multi-tenant-relay.md](multi-tenant-relay.md), [multi-tenant-conformance.md](multi-tenant-conformance.md) | The community data and authorization model the schema implements. Voltage runs one community, but every table and key is community-scoped |

## Remote agents and Paseo

| Document | Covers |
|---|---|
| [architecture-overview.md](architecture-overview.md) | Components, request routing, the Sandbox lifecycle, and Order Up job telemetry, with links to code |
| [remote-agents.md](remote-agents.md) | The provider protocol, lifecycle invariants, Kubernetes binding, and relay transport for Sandbox sessions (draft spec; its Known Defects section is pinned to an older commit) |
| [server-mention-launch.md](server-mention-launch.md) | How a channel mention starts or restores an agent's Sandbox |
| [recovery-and-worker-delegation.md](recovery-and-worker-delegation.md) | A guide to restoring ended threads (mention, client and usage-limit recovery) and to delegating from a coder through `buzz-swarm` |
| [swarm-routing.md](swarm-routing.md) | Routing-layer multi-worker swarms with duplicate personas, dynamic worker additions, and parent-thread fan-in |
| [agent-gateway-key.md](agent-gateway-key.md) | Gateway keys: how a Paseo daemon acts for its owner |
| [hosted-channel-management.md](hosted-channel-management.md) | Grant permissions that let the hosted daemon create channels and manage members for its owner |
| [shared-channel-agents.md](shared-channel-agents.md) | Sharing an agent with a channel, handoffs, and scheduled prompts |
| [work-account-routing.md](work-account-routing.md) | Named subscription accounts for Paseo hosts and hosted workers, with usage-aware selection |
| [paseo-relay.md](paseo-relay.md) | The Paseo relay at `/ws`: routing, settings, upgrades |
| [MCP_DRIVEN_HOOKS.md](MCP_DRIVEN_HOOKS.md) | Lifecycle hooks that MCP servers expose to `buzz-agent` |
| [workflow-approvals.md](workflow-approvals.md) | Approval gates that pause a workflow until an authorized member decides |

## Order Up and contributor handoff

| Document | Covers |
|---|---|
| [order-up.md](order-up.md) | The Order Up target, direct job control and telemetry, and verification stages |
| [workflow-draft-publisher.md](workflow-draft-publisher.md) | Authenticated HTTP contract for the isolated trusted workflow draft publisher (`POST /v1/workflow-proposals/publish`) |
| [GHOST-KITCHEN-WORK-AGENTS.md](GHOST-KITCHEN-WORK-AGENTS.md) | Starting worker tasks in a fresh checkout |

## Design records in `voltage/`

These record how Paseo sharing and isolation were designed. Records marked
historical describe a plan; check the code and the guides above for current
behavior.

| Document | Status |
|---|---|
| [channel-agent-sharing.md](../voltage/channel-agent-sharing.md) | Live on `main` |
| [paseo-shared-channels.md](../voltage/paseo-shared-channels.md) | Phases 1–4 on `main`; later phases partly open |
| [paseo-credential-isolation.md](../voltage/paseo-credential-isolation.md), [paseo-credential-isolation-runtime.md](../voltage/paseo-credential-isolation-runtime.md) | Implemented behind `pod_options.tool_isolation`, off by default; forced on for Order Up direct jobs |
| [paseo-shared-workspaces.md](../voltage/paseo-shared-workspaces.md) | Historical staged plan |
| [paseo-agent-allowlist.md](../voltage/paseo-agent-allowlist.md) | Historical design for stage 7, since implemented |
| [paseo-native-shared-conversation.md](../voltage/paseo-native-shared-conversation.md) | Historical proposal |
| [paseo-public-workspaces.md](../voltage/paseo-public-workspaces.md) | Short guidance for shared-channel phase 6, which is still a design for review |

## Protocol specs (`nips/`)

Buzz-specific Nostr extensions. `crates/buzz-core/src/kind.rs` is the registry
of kind numbers, and its doc comments cite these specs.

| Spec | Defines |
|---|---|
| [NIP-AA](nips/NIP-AA.md) | Agent authentication |
| [NIP-AE](nips/NIP-AE.md) | Agent engrams (durable agent memory) |
| [NIP-AM](nips/NIP-AM.md) | Agent turn metrics |
| [NIP-AO](nips/NIP-AO.md) | Agent observability |
| [NIP-AP](nips/NIP-AP.md) | Agent personas |
| [NIP-AR](nips/NIP-AR.md) | Channel artifacts |
| [NIP-AT](nips/NIP-AT.md) | Agent session transcripts |
| [NIP-CL](nips/NIP-CL.md) | Channel identity and discovery |
| [NIP-CW](nips/NIP-CW.md) | Channel and thread windows |
| [NIP-DV](nips/NIP-DV.md) | DM visibility |
| [NIP-ER](nips/NIP-ER.md) | Event reminders |
| [NIP-FI](nips/NIP-FI.md) | Federated identity authorization (not enabled at Voltage) |
| [NIP-GS](nips/NIP-GS.md) | Git object signing with Nostr keys |
| [NIP-IA](nips/NIP-IA.md) | Identity archival |
| [NIP-IG](nips/NIP-IG.md) | Integration occurrences and delivery plans (`buzz-ingest`) |
| [NIP-JE](nips/NIP-JE.md) | Scoped job events (kind 24211) |
| [NIP-MP](nips/NIP-MP.md) | Multi-repository projects |
| [NIP-OA](nips/NIP-OA.md) | Owner attestation for agent keys |
| [NIP-PL](nips/NIP-PL.md) | Push leases (push is off at Voltage) |
| [NIP-PMA](nips/NIP-PMA.md) | Private managed-agent aggregate |
| [NIP-RS](nips/NIP-RS.md) | Cross-device read state sync |
| [NIP-SM](nips/NIP-SM.md) | Shared agent memory (multiplayer memory) |
| [NIP-WP](nips/NIP-WP.md) | Workspace profile |

NIP-AB (device pairing) lives with its code in
[`crates/buzz-core/src/pairing/NIP-AB.md`](../crates/buzz-core/src/pairing/NIP-AB.md).

## Formal models

- [`spec/`](spec/): TLA+ models of the multi-tenant relay and git on object
  storage, and a Tamarin model of multi-tenant authorization.
- [`formal/`](formal/): bounded model checks for NIP-RS manual-unread merging
  and NIP-PL lease acceptance.
