# Buzz Architecture

> This document describes the relay that Ghost Kitchen inherited from Buzz.
> For the remote agent stack (Paseo, the Sandbox manager, Sandboxes and
> Order Up jobs), start with the
> [architecture overview](docs/architecture-overview.md).

## 1. Executive Summary

Buzz is a self-hosted team communication platform built on the Nostr protocol (NIP-01 wire format), where AI agents and humans are first-class equals. Every action — a chat message, a reaction, a workflow step, a canvas update, a huddle event — is a cryptographically signed Nostr event identified by a `kind` integer. Adding a new feature means defining a new kind number; existing clients see nothing and break nothing.

The relay is the single source of truth. All reads and writes flow through it. There is no peer-to-peer event exchange, no gossip, no replication — just clients connecting to one relay over WebSocket, and the relay enforcing auth, verifying signatures, persisting events, fanning out to subscribers, indexing for search, and triggering automation.

A Buzz **community** is the tenant-visible workspace selected by the request host.
The self-hosted default remains one host, one relay process, one implicit
community. Multi-community deployments move that semantic boundary one level up:
`req.community = resolve_host(connection.host)` is established before AUTH,
EVENT, REQ, REST, media, git, search, workflow, or pub/sub handling. Unknown
hosts fail closed, and NIP-98 stamps must agree with the host-derived
community rather than overriding it.

Deployment-root operators manage communities with NIP-98-signed
`/operator/communities/*` requests (provision, archive, unarchive, transfer,
delete) and with `buzz-admin communities` and `buzz-admin deletions`. Deletion
is asynchronous: admission records a durable request, and the one-shot
`buzz-admin deletions drain` process executes it. Voltage runs one community and
does not use these workflows.

### How Voltage runs Buzz

The [remote agent overview](README.md#what-runs) describes how a personal
daemon, manager and thread Sandbox use the relay. The
[operator guide](voltage/remote-agents.md) covers their trust boundaries.
This document focuses on the relay.

### System Architecture

```
┌─────────────────────────────────────────────────────────────────────┐
│                           CLIENTS                                    │
│                                                                      │
│  Human (buzz CLI, Paseo daemon)    Agent (CLI tools via buzz-cli)    │
│           │                                    │                     │
│           └──────────── WebSocket ─────────────┘                    │
└─────────────────────────────────────────────────────────────────────┘
                               │
                               ▼
┌─────────────────────────────────────────────────────────────────────┐
│                         buzz-relay (Axum)                          │
│                                                                      │
│  ┌──────────┐  ┌──────────┐  ┌──────────┐  ┌─────────────────────┐ │
│  │ NIP-42   │  │  EVENT   │  │   REQ    │  │  HTTP bridge       │ │
│  │  auth    │  │ pipeline │  │ handler  │  │ /events            │ │
│  └──────────┘  └──────────┘  └──────────┘  │ /query             │ │
│                                             │ /count             │ │
│  ┌──────────────────────────────────────┐   │ /hooks/{id}        │ │
│  │       SubscriptionRegistry           │   │ /media/*           │ │
│  │  DashMap: (channel_id, kind) → conns │   │ /git/*             │ │
│  └──────────────────────────────────────┘   │ /info, NIP-05      │ │
│                                             └─────────────────────┘ │
└──────────┬──────────────┬──────────────────────────────────────────┘
           │              │
     ┌─────▼──────┐  ┌────▼──────┐
     │  Postgres  │  │   Redis   │
     │  (events,  │  │ (presence │
     │  channels, │  │  SET EX,  │
     │  tokens,   │  │  typing   │
     │ workflows, │  │  ZADD,    │
     │   audit)   │  │  PUBLISH) │
     └────────────┘  └───────────┘

     Fan-out: sub_registry.fan_out() → conn_manager.send_to()
     (in-process for local events; Redis round-trip for
     events from other relay instances)

     Redis PUBLISH goes to buzz:{community}:channel:{id} or
     buzz:{community}:global. Each pod SUBSCRIBEs only to topics its
     local subscribers need; a consumer task fans received events out
     to local WS connections (local-echo dedup via AppState.local_event_ids).

     ┌──────────────┐
     │  Postgres    │  ← buzz-search (FTS over the search_tsv
     │ (full-text   │     generated column + GIN index)
     │   search)    │
     └──────────────┘
```

---

### Crate Dependency Hierarchy

```
buzz-core    (zero I/O — types, verification, filter matching, kind registry)
    │
    ├── buzz-db          (Postgres: events, channels, membership, workflows, audit)
    ├── buzz-auth        (NIP-42, NIP-98, NIP-FI, scopes, rate-limit types)
    ├── buzz-pubsub      (Redis pub/sub, presence, rate limiter)
    ├── buzz-search      (Postgres FTS queries)
    ├── buzz-audit       (hash-chain tamper-evident log)
    ├── buzz-workflow    (YAML-as-code automation engine)
    ├── buzz-media       (Blossom/S3 media storage)
    ├── buzz-deletion    (durable whole-community deletion engine)
    └── buzz-relay-mesh  (inter-relay QUIC mesh; off by default, unused by Voltage)
         │
         └── buzz-relay       (ties everything together — the server)

buzz-admin              (operator CLI: relay membership, migrations, maintenance jobs)
buzz-pair-relay         (stateless NIP-AB device-pairing relay; same image as the relay)
buzz-ingest             (verified GitHub, Linear, and Slack webhooks published as threads)
buzz-sdk                (typed Nostr event builders — used by buzz-acp, buzz-cli, and the Sandbox crates)
buzz-ws-client          (shared NIP-42 WebSocket client)
buzz-cli                (agent-first CLI, `buzz`)
buzz-acp                (agent harness — bridges relay @mentions → AI agents via ACP/JSON-RPC)
buzz-agent              (minimal ACP agent)
buzz-dev-mcp            (developer MCP server: shell and file-edit tools)
sprig                   (one binary bundling buzz-acp, buzz-agent, and buzz-dev-mcp)
buzz-persona            (persona pack parser)
buzz-session-control    (kind 24210 Sandbox session control events)
buzz-backend-kubernetes (Kubernetes remote-agent provider)
buzz-backend-relay      (remote-agent provider that reaches the Sandbox manager over the relay)
buzz-remote-sessions    (client library for remote-agent provider binaries)
buzz-sandbox-reaper     (Sandbox manager `serve` and reaper `reconcile`)
git-credential-nostr    (git credential helper producing NIP-98 headers)
git-sign-nostr          (NIP-GS git commit and tag signing)
buzz-conformance        (runtime trace schema and replay checker for the multi-tenant TLA+ model)
buzz-datastore-tracing  (privacy-preserving datastore tracing macros)
buzz-test-client        (integration test harness, manual CLI, and `buzz-loadgen`)
```

**Key architectural principle:** The relay is the single source of truth. `buzz-relay` orchestrates the subsystems by calling them directly. Service crates build on `buzz-core`; the ones that touch storage (`buzz-search`, `buzz-audit`, `buzz-workflow`, `buzz-deletion`) use `buzz-db`, and `buzz-audit` calls `buzz_db::deletion::guard_community_write` to admit each append into its community before taking the chain lock. `buzz-workflow` takes `buzz-deletion`'s serving-write admission before an action writes, `buzz-deletion` uses `buzz-media` to remove objects, and `buzz-pubsub` implements the `buzz-auth` `RateLimiter` trait. Otherwise subsystems do not call each other: `buzz-workflow` never publishes to Redis, and cross-subsystem coordination happens in the relay. In multi-community mode, the relay also owns propagation of `TenantContext`; service crates receive community-scoped inputs rather than independently deriving tenancy from client-controlled event tags.

---

## 2. The Protocol

Buzz uses Nostr NIP-01 on the wire. Every action is a JSON event with seven fields:

```json
{
  "id":      "<sha256 of canonical serialization>",
  "pubkey":  "<secp256k1 public key, hex>",
  "created_at": <unix seconds>,
  "kind":    <unsigned integer>,
  "tags":    [["e", "<event-id>"], ["p", "<pubkey>"], ...],
  "content": "<JSON payload or plain text>",
  "sig":     "<Schnorr signature over id>"
}
```

The `kind` integer is the only dispatch switch. The relay routes, stores, and fans out events based on kind. Clients filter subscriptions by kind. New feature = new kind number = zero breaking changes to existing clients.

### Kind Ranges

| Range | Meaning |
|-------|---------|
| 0–9999 | Standard Nostr kinds (NIP-01 through NIP-XX) |
| 10000–19999 | Replaceable events (NIP-16) |
| 20000–29999 | Ephemeral events — not stored, not audited |
| 30000–39999 | Parameterized replaceable events |
| 40000–49999 | Buzz custom kinds |

### Buzz Custom Kinds (selected)

| Kind | Name | Description |
|------|------|-------------|
| 7 | KIND_REACTION | Emoji reaction (standard NIP-25) |
| 9 | KIND_STREAM_MESSAGE | Chat message in a Stream channel (NIP-29 group chat) |
| 40002 | KIND_STREAM_MESSAGE_V2 | Stream message v2 format |
| 40003 | KIND_STREAM_MESSAGE_EDIT | Edit of a stream message |
| 43001 | KIND_JOB_REQUEST | Agent job request |
| 45001 | KIND_FORUM_POST | Forum thread root |
| 45003 | KIND_FORUM_COMMENT | Forum thread reply |
| 46001–46012 | KIND_WORKFLOW_* | Workflow execution events |
| 20001 | KIND_PRESENCE_UPDATE | Ephemeral presence heartbeat |
| 20003 | KIND_AGENT_PRESENCE | Ephemeral presence heartbeat an owner sends for its agents |

`buzz-core` defines each event kind as a `pub const u32` and exports the full registry as `ALL_KINDS: &[u32]`; `crates/buzz-core/src/kind.rs` is the source of truth for the current list. Kinds are `u32` (NIP-01 specifies unsigned integer; `u32` covers the full range). Buzz uses both standard Nostr kinds (e.g., kind 7 for reactions) and custom ranges (40000+).

Note: `KIND_AUTH` (22242) is `pub const KIND_AUTH: u32` in `buzz-core/src/kind.rs` and imported by `buzz-relay/src/handlers/event.rs`. `KIND_CANVAS` (40100) is likewise `pub const KIND_CANVAS: u32` in `buzz-core/src/kind.rs`.

### Wire Protocol (NIP-01 messages)

| Direction | Message | Purpose |
|-----------|---------|---------|
| Client → Relay | `["EVENT", <event>]` | Submit a signed event |
| Client → Relay | `["REQ", <sub_id>, <filter>, ...]` | Subscribe to events |
| Client → Relay | `["CLOSE", <sub_id>]` | Cancel a subscription |
| Client → Relay | `["COUNT", <sub_id>, <filter>, ...]` | Count matching events (NIP-45) |
| Client → Relay | `["AUTH", <event>]` | Authenticate (NIP-42) |
| Relay → Client | `["EVENT", <sub_id>, <event>]` | Deliver a matching event |
| Relay → Client | `["EOSE", <sub_id>]` | End of stored events |
| Relay → Client | `["OK", <event_id>, true/false, ""]` | Event acceptance result |
| Relay → Client | `["CLOSED", <sub_id>, "reason"]` | Subscription closed |
| Relay → Client | `["NOTICE", "message"]` | Informational message |
| Relay → Client | `["AUTH", <challenge>]` | Authentication challenge |

Max frame size: 512 KiB by default (`BUZZ_MAX_FRAME_BYTES`). Max subscriptions per connection: 1024. Max historical results per filter: 1000 (advertised as NIP-11 `limitation.max_limit`).

---

## 3. Connection Lifecycle

Every WebSocket connection follows this exact sequence:

### Step 0: Community Binding

The server resolves `TenantContext` from the request host before any handler can
observe tenant data. The URL/domain is authoritative for the community, matching
today's "the relay URL is the workspace" behavior. In single-community mode the
configured host maps to the default community. In multi-community mode, an
unknown or unmapped host rejects generically and never falls through to a default
tenant. Client-supplied `#h` tags are still channel identifiers; they must resolve
to a channel inside the host-derived community.

### Step 1: Semaphore Acquire

`state.conn_semaphore.try_acquire_owned()` — if the relay is at connection capacity, the connection is rejected immediately before any data is read. The permit is held for the entire connection lifetime and dropped on cleanup.

### Step 2: NIP-42 Challenge

The relay immediately sends `["AUTH", "<challenge>"]`. The challenge is a random string. The connection is registered in `ConnectionManager` after the challenge is sent.

### Step 3: Authentication

The client must respond with `["AUTH", <signed-event>]` before submitting events or subscriptions. Authentication paths:

| Path | Mechanism | Use Case |
|------|-----------|---------|
| NIP-42 | Signed challenge, pubkey verified | WebSocket connections |
| NIP-98 HTTP Auth | Schnorr-signed `kind:27235` event on HTTP bridge endpoints | HTTP clients |

On success, `ConnectionState.auth_state` transitions from `Pending` → `Authenticated(AuthContext)`. On failure → `Failed`. Unauthenticated EVENT/REQ messages are rejected with `["CLOSED", ...]` or `["OK", ..., false, "auth-required: ..."]`.

### Step 4: Active Loops

Three concurrent tasks run for the lifetime of the connection:

- **recv_loop** (inline): reads frames, parses `ClientMessage`, dispatches to handlers
- **send_loop** (spawned): drains the mpsc channel, writes frames to the WebSocket
- **heartbeat_loop** (spawned): sends WebSocket ping every 30 seconds; 3 missed pongs → disconnect

A `CancellationToken` coordinates shutdown across all three loops.

Slow clients: `ConnectionState::send()` uses `try_send` — if the send buffer is full, a grace counter increments. After `BUZZ_SLOW_CLIENT_GRACE_LIMIT` (default 15) consecutive full-buffer events, the connection is cancelled. A successful send resets the counter.

### Step 5: Cleanup

On disconnect (any cause):
1. `cancel.cancel()` — signals all loops
2. Await send_loop and heartbeat_loop tasks
3. `sub_registry.remove_connection(conn_id)` — removes all subscriptions from the DashMap indexes
4. `conn_manager.deregister(conn_id)` — removes from the send-channel map
5. `drop(permit)` — releases the connection semaphore slot

---

## 4. Event Pipeline

When the relay receives `["EVENT", <event>]`, the handler in `handlers/event.rs` runs this pipeline in order:

```
1. AUTH CHECK        — AuthState::Authenticated? MessagesWrite scope?
2. PUBKEY MATCH      — event.pubkey == auth_context.pubkey?
3. KIND_AUTH REJECT  — kind == 22242 (AUTH events never stored)
4. EPHEMERAL ROUTE   — kind 20000–29999 → ephemeral sub-pipeline (see below)
5. VERIFY            — spawn_blocking(verify_event) — Schnorr sig + ID hash
6. MEMBERSHIP        — channel_id in event tags? → check_channel_membership
7. DB INSERT         — db.insert_event (idempotent; search_tsv generated synchronously)
8. REDIS PUBLISH     — pubsub.publish_event (if channel-scoped)
9. FAN-OUT           — sub_registry.fan_out → conn_manager.send_to
10. AUDIT LOG        — audit.log (spawned async, non-blocking)
11. WORKFLOW TRIGGER — wf.on_event (spawned async, excludes kinds 46001–46012)
```

Steps 10–11 are fire-and-forget: audit and workflow triggers are spawned as independent async tasks. A failure in either does not fail the event submission. Search has no asynchronous indexing step: Postgres maintains the generated `events.search_tsv` column as part of step 7, and `buzz-search` only queries it. The client receives `["OK", <id>, true, ""]` at the end of the pipeline, not immediately after DB insert.

Step 9 (fan-out) explicitly **excludes** global subscriptions (no `channel_id` constraint) from channel-scoped events — global subscriptions do NOT receive events from private channels, regardless of filter match. This is a deliberate security boundary: only subscriptions scoped to an accessible `channel_id` receive those events.

Workflow loop prevention: workflow execution kinds (46001–46012), relay-signed messages with `buzz:workflow` tag, and `KIND_GIFT_WRAP` are excluded from triggering workflows. All other stored events (including kind 9 stream messages) trigger workflow evaluation.

### Ephemeral Sub-Pipeline (kinds 20000–29999)

Ephemeral events bypass DB storage, audit, and search. Two sub-paths:

**Presence events (kind 20001):**
```
1. VERIFY            — spawn_blocking(verify_event)
2. REDIS PRESENCE    — set_presence() or clear_presence() based on content
3. REDIS PUBLISH     — pubsub.publish_event on the community's global topic
4. LOCAL FAN-OUT     — sub_registry.fan_out → conn_manager.send_to
```
Presence events skip channel membership checks. A presence write that fails is refused, and the event is neither published nor fanned out.

**Agent presence (kind 20003):** an owner's one heartbeat for all its agents, so an app that runs agents without a socket per agent can still show them online. Content is the status (`online`, `away` or `offline`) and each `p` tag names an agent, at most 256. WebSocket only. The relay keeps the agents the signer owns (`users.agent_owner_pubkey`, through the owner cache), skips the rest, and sets or clears their presence exactly as their own kind 20001 would, so the presence snapshot reports them unchanged. It is not fanned out, since live presence is matched by author; viewers see it on their next snapshot read.

**Other ephemeral events (e.g., typing indicators):**
```
1. VERIFY            — spawn_blocking(verify_event)
2. MEMBERSHIP        — check_channel_membership (if channel-scoped)
3. MARK LOCAL        — state.mark_local_event (dedup before Redis round-trip)
4. REDIS PUBLISH     — pubsub.publish_event (no DB write)
5. LOCAL FAN-OUT     — sub_registry.fan_out → conn_manager.send_to
```

Typing indicators (kind 20002) are also accepted through HTTP `POST /events`, for clients that sign events but hold no WebSocket, such as app-hosted agents. The HTTP route requires an `h` tag, checks bans/timeouts and the community write fence, then runs steps 1–5 above.

Ephemeral events are never stored in Postgres and never appear in REQ historical queries.

### Handler Semaphore

Beyond the per-connection semaphore, a `handler_semaphore` (capacity 1024) limits concurrent EVENT and REQ processing across all connections. CLOSE is not rate-limited.

---

## 5. Subscription System

### SubscriptionRegistry

The subscription registry is a DashMap-backed structure in `subscription.rs`. Every index key starts with the server-resolved community:

```rust
pub struct SubscriptionRegistry {
    subs: DashMap<ConnId, HashMap<SubId, SubEntry>>,
    channel_kind_index: DashMap<(CommunityId, IndexKey), Vec<(ConnId, SubId)>>,
    channel_wildcard_index: DashMap<(CommunityId, Uuid), Vec<(ConnId, SubId)>>,
    global_kind_index: DashMap<(CommunityId, Kind), Vec<(ConnId, SubId)>>,
    global_selector_index: DashMap<GlobalSelectorIndexKey, Vec<(ConnId, SubId)>>,
    global_wildcard_index: DashMap<CommunityId, Vec<(ConnId, SubId)>>,
}

pub struct IndexKey {
    pub channel_id: Uuid,
    pub kind: Kind,
}
```

### Indexed Fan-Out

`fan_out_scoped` picks indexes by the event's scope:

| Event | Index | Key | Use Case |
|-------|-------|-----|---------|
| Channel-scoped | `channel_kind_index` | `(community, channel_id, kind)` | Subs with a channel and a `kinds` filter |
| Channel-scoped | `channel_wildcard_index` | `(community, channel_id)` | Subs with a channel but no `kinds` constraint |
| Global | `global_selector_index` | `(community, kind or any, #p recipient or author)` | Global subs pinned to a `#p` value or author |
| Global | `global_kind_index` | `(community, kind)` | Global subs with a `kinds` filter |
| Global | `global_wildcard_index` | `community` | Global subs with no `kinds` constraint |

The scoping invariant is symmetric. Channel-scoped events reach only subscriptions that carry a matching `channel_id`, and global events never reach channel-scoped subscriptions. Global subscriptions are excluded from channel fan-out as a security boundary.

### NIP-01 Edge Cases

- `kinds: []` (explicit empty array) means "match nothing" — NOT a wildcard. Subscriptions with empty `kinds` are not indexed and never receive events.
- `kinds` absent (no field) means "match all kinds" — indexed in a wildcard index (channel or global).

### REQ Handler Access Control

The REQ handler checks channel access **before** registering the subscription:

```
1. Parse filters, extract channel_id
2. Load accessible_channel_ids for this connection's pubkey
3. If channel_id not in accessible_channels → send CLOSED "restricted: not a channel member"
4. Only then: sub_registry.register(conn_id, sub_id, filters, channel_id)
```

This prevents a race where a non-member receives live fan-out events from a private channel between registration and the access check.

### Historical Query (EOSE)

After registering, the REQ handler queries Postgres for stored events matching the filters (up to 1000 per filter, hard cap). These are sent as `["EVENT", sub_id, event]` frames before `["EOSE", sub_id]`. New events arriving after EOSE are delivered via the fan-out path. For an ordinary (non-search) REQ, EOSE marks a successful bounded history query, so a failed history read never ends in EOSE: it retires the subscription with `["CLOSED", sub_id, "error: query timed out"]` for a statement timeout or `"error: database error"` for anything else.

**Client consumption invariant.** A client rebuilding channel state must
open its live subscription before (or overlapping) the finite history
REQ — a gap between the last backfill page and live delivery silently
drops events and rebuilds stale state (PR #3995). When the relay sends a
terminal CLOSED, the subscription is removed server-side; any client-side
ownership tied to it (chunk/scope fences) must be released in the same
step, or live delivery stops permanently while the client believes it is
subscribed (PR #6996).

---

## 6. Crate Reference

### buzz-core — Shared Types and Verification

**Zero I/O.** The foundation every other crate builds on. Explicitly prohibits tokio, sqlx, redis, and axum in its `Cargo.toml`.

**Key types:**

```rust
pub struct StoredEvent {
    pub event: nostr::Event,
    pub received_at: DateTime<Utc>,
    pub channel_id: Option<Uuid>,
    verified: bool,          // private — use is_verified()
}

pub const ALL_KINDS: &[u32]  // every registered kind (KIND_AUTH excluded — never stored)
```

**Key functions:**

| Function | Purpose |
|----------|---------|
| `filters_match(filters, event)` | OR across filters, AND within each filter. Includes NIP-01 prefix matching on event IDs. |
| `verify_event(event)` | Schnorr signature + SHA-256 ID check. CPU-bound — callers use `spawn_blocking`. |
| `is_not_global_unicast(ip)` | SSRF guard for outbound requests (compat alias `is_private_ip`). See [SSRF Protection](#ssrf-protection). |

**Does NOT:** store events, make network calls, spawn tasks, or depend on any async runtime.

---

### buzz-auth — Authentication and Authorization

Handles authentication paths, scope enforcement, NIP-98 replay protection, and NIP-FI assertion verification.

**Auth paths:**

| Path | Entry Point | Notes |
|------|-------------|-------|
| NIP-42 | `AuthService::verify_auth_event()` | Schnorr-signed challenge/response; grants `Scope::all_known()` (all 16 scopes); channel access is enforced by relay membership checks |
| NIP-98 HTTP Auth | `nip98::verify_nip98_event()` | HTTP bridge endpoints; Schnorr-signed `kind:27235` event |

**Key types:**

```rust
pub struct AuthContext { pub pubkey: PublicKey, pub scopes: Vec<Scope>, pub channel_ids: Option<Vec<Uuid>>,
                         pub auth_method: AuthMethod, pub agent_owner_pubkey: Option<PublicKey> }
pub enum AuthMethod { Nip42, Nip98 }
pub enum Scope { MessagesRead, MessagesWrite, ChannelsRead, ChannelsWrite,
                 AdminChannels, UsersRead, UsersWrite, AdminUsers,
                 JobsRead, JobsWrite, SubscriptionsRead, SubscriptionsWrite,
                 FilesRead, FilesWrite, ReposRead, ReposWrite, Unknown(String) }
pub trait ChannelAccessChecker: Send + Sync { ... }
pub trait RateLimiter: Send + Sync { ... }
```

**Security details:**
- NIP-98 auth: Schnorr-signed `kind:27235` events with URL + method tags.
- NIP-42 timestamp tolerance: ±60 seconds.
- Dev-only key derivation: `SHA-256("buzz-test-key:{username}")` — gated behind `#[cfg(any(test, feature = "dev"))]`. The `dev` feature must not be enabled in production relay deployments.

**Does NOT:** store rate-limit counters. It defines the `RateLimiter` trait and `RateLimitConfig`; the Redis-backed implementation is `buzz_pubsub::rate_limiter::RedisRateLimiter` (see [buzz-pubsub](#buzz-pubsub--redis-pubsub-presence-rate-limits)).

---

### buzz-db — Postgres Event Store

All database access. Uses `sqlx::query()` (runtime, not compile-time macros) — no `.sqlx/` offline cache required.

**Key operations** (modules under `src/store/`):

| Module | Responsibility |
|--------|---------------|
| `event.rs` | `insert_event` (ON CONFLICT DO NOTHING), `query_events` (QueryBuilder), `get_event_by_id` |
| `channel.rs`, `channel_members.rs` | Channel CRUD, membership management, role enforcement (transactional) |
| `relay_members.rs`, `relay_invite.rs` | NIP-43 relay membership and invitations |
| `feed.rs` | `query_mentions` (INNER JOIN event_mentions), `query_needs_action`, `query_activity` |
| `workflow.rs` | Full workflow/run/approval CRUD; SHA-256 hashed approval tokens |
| `partition.rs` | Monthly range partitioning for `events` and `delivery_log` tables: read-only catalog audit plus advisory-locked, time-bounded maintenance that creates uncovered months and advances an empty catch-all (`partition/maintenance.rs`) |
| `dm.rs` | DM channel management |
| `reaction.rs` | Reaction storage and retrieval |
| `thread.rs` | Thread/reply tracking |
| `user.rs` | User profile storage |

**Channel types:** `Stream`, `Forum`, `Dm`, `Workflow`, `System`  
**Member roles:** `Owner`, `Admin`, `Member`, `Guest`, `Bot`  
**Workflow statuses:** `Active`, `Disabled`, `Archived`  
**Run statuses:** `Pending`, `Running`, `WaitingApproval`, `Completed`, `Failed`, `Cancelled`

**Key behaviors:**
- `ON CONFLICT DO NOTHING` for event dedup — returns `(StoredEvent, was_inserted: bool)`.
- Rejects `KIND_AUTH` (22242) and ephemeral (20000–29999) with distinct error variants.
- Transactional role enforcement in `add_member`/`remove_member`/`create_channel` — TOCTOU-safe.
- Soft-delete for channel members: `remove_member` sets `removed_at`; re-adding reverses it.
- Feed hard cap: `FEED_MAX_LIMIT = 100` rows regardless of caller-requested limit.
- `query_mentions` uses `INNER JOIN event_mentions` — normalized table with composite index on `(pubkey_hex, created_at)`.
- Approval tokens: `create_approval` receives the raw token and hashes it internally with SHA-256.
- DDL injection protection in partition manager: allowlist of table names + strict suffix/date validators.

### Supported Writer Contract (transition state)

The repository is moving toward a **supported-writer contract** where relay-owned
write APIs provide the only supported mutation path for tenant data. The current
shape is an explicit transition, not a flag day:

- **Trajectory:** converge from trigger/function/FK-enforced fencing toward
  application-owned transaction protocols, while keeping existing DB backstops
  in place until coverage and fleet gates are proven.
- **Community fence (transition foundation):** runtime admission APIs now offer
  one shared community deletion lock per transaction, while deletion lifecycle
  transitions take the matching exclusive lock. A supported serving transaction
  never spans communities. Serving leases use the same application admission.
  Startup and deletion catalog validation tolerate the universal fence objects
  being absent; inventories still record live fences for older executors.
  Desired-state bootstraps install only explicitly declared legacy fences.
  New tenant-owned tables rely on application admission, without a fence trigger.
- **Replica floor (transition foundation):** runtime now provides a shared
  replica-floor lock helper for compliant channel-event writers, and the writer
  probe handshake takes the exclusive counterpart before sampling `S`, scanning
  activity, and committing the heartbeat token last. `probe_once` remains the
  sole token/fence-wall publication path; there is no separately persisted active
  floor cutoff. Commit-time trigger+GUC enforcement remains authoritative for all
  paths.
- **Dual enforcement (current):** application-owned lock+precheck paths run in
  front of the existing trigger/function enforcement; commit-time trigger checks
  remain authoritative during this phase. Removing those backstops is a separate
  gated migration, after every pod tolerates their absence and no rollback below
  that version is expected.
- **Role separation:** relay/runtime code owns admission and lock protocols;
  operator maintenance/backfill workflows must either use those protocols or run
  under explicit reviewed procedures that keep routing fences closed.
- **Unsupported shape:** direct owner SQL that bypasses supported transaction and
  lock protocols is not a supported write path.
- **Fleet gates and reconciliation:** startup/fence probes verify guard catalog +
  behavior, pgschema bootstraps run reconciliation, and lock/pool metrics remain
  the operational evidence path for rollout safety.

The database end state (a declarative schema source, applied out of band at
scale; no triggers, functions, or foreign keys; backfills outside migrations)
and the expand → deploy → backfill → contract rules every schema change follows
are in [docs/database.md](docs/database.md).

**Does NOT:** cache queries, implement connection pooling logic (delegated to sqlx), or make network calls outside Postgres.

---

### buzz-pubsub — Redis Pub/Sub, Presence, Rate Limits

Manages Redis pub/sub fan-out, presence tracking, and per-pubkey rate limits. Every key and topic carries the community (`buzz:{community}:...`), so channel fan-out, presence, rate limits, and cache invalidation cannot cross communities.

**Architecture:**

```
Publisher  → pool connection   → PUBLISH buzz:{community}:channel:{uuid} | buzz:{community}:global
Subscriber → dedicated PubSub  → dynamic SUBSCRIBE to the topics local subscribers retain
                                  → broadcast::channel(4096)
```

The subscriber uses a **dedicated** `redis::aio::PubSub` connection — not from the pool. This is intentional: pool connections cannot hold subscription state. The first local subscription that needs a topic subscribes to it; the last one to release it unsubscribes after a short debounce, so a pod receives only the communities and channels its own clients need.

**Current state:** The subscriber loop is spawned in `buzz-relay/src/main.rs` and populates the broadcast channel. A consumer task passes each received event to `handlers::event::fan_out_pubsub_event`, which matches it against the subscription registry and delivers it to local WebSocket connections. Local-echo deduplication uses `AppState.local_event_ids`: events published by this relay instance are skipped when they return through Redis.

**Reconnection:** exponential backoff 1s → 30s.

**Presence:** `SET buzz:{community}:presence:{pubkey_hex} {status} EX 180` — 180-second TTL (3× the 60-second heartbeat interval). A single missed heartbeat does not cause presence flap.

**Typing indicators** (kind 20002) are ephemeral events published on the channel topic. Redis stores no typing state.

**Rate limits:** `RedisRateLimiter` is a fixed-window counter (atomic `INCR` + `EXPIRE` Lua script) keyed by community, pubkey, and limit type. The relay applies it to WebSocket frames, persistable events per minute (separate human and agent limits), HTTP API calls, and GIF searches; limits come from `BUZZ_RATE_LIMIT_*`. A refused frame gets `rate-limited: quota exceeded`. If Redis cannot answer, admission fails closed with `rate-limited: shared admission unavailable`.

HTTP admission uses a 60-second window per community and signing key. By default,
all routes using the shared limiter draw from `BUZZ_RATE_LIMIT_HUMAN_API_CALLS_PER_MIN`
(`api_calls`). Set `BUZZ_RATE_LIMIT_API_READS_PER_MIN` to move `POST /query` and
`POST /count` together to `api_reads`. Set `BUZZ_RATE_LIMIT_API_WRITES_PER_MIN`
to move `POST /events` to `api_writes`. Each override replaces the shared charge
for its group. Set both to keep background reads and other API traffic from
consuming the posting budget. Track rejections by the `bucket` label on
`buzz_admission_rejections_total{transport="http"}`.

**Does NOT:** store events. `PubSubManager` is not `Clone` — callers use `Arc<PubSubManager>`.

---

### buzz-search — Postgres FTS Integration

Full-text search via Postgres FTS. Events are searchable through the
`events.search_tsv` generated `tsvector` column (populated on insert, indexed
by a GIN index) — there is no separate search service or out-of-band indexer.
Privacy-sensitive kinds are excluded at the storage level (the `search_tsv`
`CASE WHEN kind IN (...)` yields `NULL`, which never matches `@@`). In
multi-community mode every query filter includes `community_id`, so the shared
`events` table is infrastructure, not a cross-community result space; the relay
re-authorizes every candidate hit before returning it.

**Key behaviors:**
- `SearchService::new(pool)` wraps a `PgPool`; `search(&SearchQuery)` runs a
  parameterized FTS query against the `events.search_tsv` GIN index and returns
  `SearchResult` (candidate `SearchHit`s). Prefix-mode relevance (outside
  profile search) ranks only the newest 1000 matches, which Postgres may read
  from the primary key backward instead of the GIN index.
- `ChannelScope` makes the channel constraint explicit (`Any` /
  `ChannelLessOnly` / `Channels` / `ChannelsOrChannelLess`), closing the
  ambiguity the old `Option<Vec<Uuid>> + bool` matrix could not express.
- Every query carries `community_id`, and every access path leads with it (the
  FTS predicate BitmapAnd-ed with community-leading btree filters, or the
  `(community_id, created_at, id)` primary key read backward), so a query never
  crosses tenants.
- Permission filtering is **caller's responsibility** — `buzz-search` returns
  candidate hits; the relay re-authorizes each one (channel membership, `#p`,
  owner gates) before delivering it.

**Does NOT:** enforce channel membership or access control. Does NOT write
events (indexing is the `search_tsv` generated column on the `events` insert).

---

### buzz-audit — Hash-Chain Audit Log

Tamper-evident append-only log with SHA-256 hash chaining.

**Hash chain:** each entry stores `prev_hash` (hash of the previous entry). In multi-community mode audit heads/chains are per-community; operator metrics may aggregate, but tenant-readable audit verification walks one community chain. `verify_chain()` walks entries and recomputes hashes to detect tampering. Genesis entry uses `GENESIS_HASH` (64 zeros).

**Hash covers:** seq (big-endian bytes), timestamp (RFC3339), event_id, event_kind (big-endian), actor_pubkey, action string, channel_id (16 bytes or 16 zero bytes if None), canonical metadata JSON (BTreeMap for deterministic key ordering), prev_hash.

**Single-writer guarantee:** each append runs in one transaction that first passes community write admission (the shared community deletion lock plus the active/undeleted check, via `buzz-db`'s `DeletionStore::guard_transaction`), then takes a per-community `pg_advisory_xact_lock`. Both locks release on commit or rollback, including a dropped future.

**11 audit actions:** `EventCreated`, `EventDeleted`, `ChannelCreated`, `ChannelUpdated`, `ChannelDeleted`, `MemberAdded`, `MemberRemoved`, `AuthSuccess`, `AuthFailure`, `RateLimitExceeded`, `MediaUploaded`.

**Does NOT:** log `KIND_AUTH` (22242) events — returns `AuditError::AuthEventForbidden` immediately. Does NOT log ephemeral events (they never reach the audit pipeline).

---

### buzz-workflow — YAML-as-Code Automation Engine

Parses, validates, and executes channel-scoped workflow definitions. In multi-community mode workflow definitions, runs, approvals, webhook routes, and schedules inherit the host-derived community and evaluate triggers only against events in that community.

**Workflow definition structure:**
```yaml
name: "Incident Triage"
trigger:
  on: message_posted
  filter: "str_contains(trigger_text, 'P1')"
steps:
  - id: notify
    action: send_message
    text: "P1 incident detected: {{trigger.text}}"
  - id: page
    if: "str_contains(trigger_text, 'production')"
    action: request_approval
    from: "{{trigger.author}}"
    message: "Page on-call?"
```

Note: Both `TriggerDef` and `ActionDef` use serde internally-tagged enums. Triggers use `on:` as the tag field; actions use `action:` as the tag field. Fields are flattened into the parent struct, not nested.

**4 trigger types:** `message_posted`, `reaction_added`, `schedule`, `webhook`

**7 action types:**

| Action | Description |
|--------|-------------|
| `send_message` | Post to the workflow's channel (or override channel) |
| `send_dm` | Direct message to a user (pubkey hex or `{{trigger.author}}`) |
| `set_channel_topic` | Update channel topic |
| `add_reaction` | React to the trigger message |
| `call_webhook` | HTTP POST to external URL (SSRF-protected, redirects disabled, 1 MiB response cap) |
| `request_approval` | Suspend execution; fields: `from`, `message`, `timeout` (default 24h) |
| `delay` | Pause execution (max 270 seconds) |

**Template variables:** `{{trigger.text}}`, `{{trigger.author}}`, `{{steps.ID.output.FIELD}}`. Single-pass resolution (not recursive). Unknown variables left as literal text.

**Condition evaluation:** `evalexpr` with `HashMapContext`. Dot notation converted to underscores (`trigger.text` → `trigger_text`). Custom functions registered: `str_contains`, `str_starts_with`, `str_ends_with`, `str_len`. 100ms timeout prevents adversarial expressions from blocking.

**Concurrency:** `Arc<Semaphore>` with 100 permits. `try_acquire()` — returns `CapacityExceeded` immediately rather than queuing.

**Approval gates:** `request_approval` atomically persists a pending gate and waiting run trace. Signed grant/deny decisions commit with their command events. The recovery sweep expires gates and dispatches grants under a per-run database session lock. See [workflow approvals](docs/workflow-approvals.md) for recovery, decision, and rollout behavior.

**Cron scheduler:** loop ticks every 60 seconds, evaluates cron expressions with window-based matching, and creates workflow runs for matched triggers. Fully implemented.

**Deletion and recreation:** An authorized kind:5 `a`-tag deletion commits its
public event, executable workflow removal, and visible kind:30620 removal in one
transaction. Rejected deletions are not accepted history; identical concurrent
requests have one dispatch/audit owner. Deletions older than a live definition
leave that newer version intact. Deletion is not a permanent coordinate ban:
clients may publish a distinct signed definition afterward, including a backdated
version, to recreate the workflow and enable triggers again. This intentionally
retains arrival-order recreation without a deletion watermark.

**Does NOT:** recursively resolve templates (single-pass only). Does NOT queue workflow runs when at capacity — returns `CapacityExceeded` immediately.

---

### Huddle Audio

`buzz-relay` also serves huddle audio (`src/audio/`): a NIP-42-authenticated WebSocket at `/huddle/{channel_id}/audio` that forwards Opus frames between channel members, with no external SFU. No Voltage client uses it.

---

### buzz-relay — The Server

Axum WebSocket server. Ties all other crates together. The only crate that imports and orchestrates all subsystems.

**`AppState`** (Arc-wrapped, shared across all connections — key fields shown, not exhaustive):

```rust
pub struct AppState {
    pub db: Db,
    pub audit: Option<Arc<AuditService>>,   // None when BUZZ_AUDIT_ENABLED=false
    pub pubsub: Arc<PubSubManager>,
    pub auth: Arc<AuthService>,
    pub search: Arc<SearchService>,
    pub sub_registry: Arc<SubscriptionRegistry>,
    pub conn_manager: Arc<ConnectionManager>,
    pub workflow_engine: Arc<WorkflowEngine>,
    pub conn_semaphore: Arc<Semaphore>,       // connection limit
    pub handler_semaphore: Arc<Semaphore>,    // BUZZ_MAX_CONCURRENT_HANDLERS (default 1024)
    pub relay_keypair: nostr::Keys,           // relay identity
    pub local_event_ids: Arc<moka::sync::Cache<(CommunityId, [u8; 32]), ()>>, // local-echo dedup
    pub admission_rate_limiter: Arc<RedisRateLimiter>,
    // + config, redis_pool, membership caches, media_storage, git_store, shutdown state
}
```

Postgres pools use the closed physical role vocabulary `writer`, `reader`,
`audit`, and `search`. The periodic sampler retains cheap SQLx pool handles and
exports `buzz_db_pool_connections{pool_role,state}` for the bounded states
`idle` and `active`, `buzz_db_pool_max_connections{pool_role}` for capacity,
and `buzz_db_pool_configured{pool_role}`. All four roles are always present (16
raw gauge series total); absent optional pools report zero. Current pool size is
exactly the sum of its idle and active connection gauges. The legacy
`buzz_db_pool_*` writer gauges and `buzz_db_read_pool_*` reader gauges remain
for dashboard compatibility. Pool sizing and aggregate deployment connection
budgets remain configuration/deployment concerns rather than a relay pool
manager.

**`ConnectionState`** (per-connection):

```rust
pub struct ConnectionState {
    pub auth_state: RwLock<AuthState>,
    pub subscriptions: Mutex<HashMap<String, Vec<Filter>>>,
    // + send_tx, cancel token
}
pub enum AuthState { Pending { challenge: String }, Authenticated(AuthContext), Failed }
```

**HTTP endpoints:**

| Method | Path | Handler |
|--------|------|---------|
| GET | `/` | WebSocket upgrade or NIP-11 relay info |
| GET | `/info` | NIP-11 relay info |
| GET | `/.well-known/nostr.json` | NIP-05 identity |
| GET | `/health` | Health check |
| GET | `/_liveness` | Liveness probe |
| GET | `/_readiness` | Readiness probe — local process lifecycle only |
| POST | `/events` | Submit a signed Nostr event over HTTP (same ingest path as WebSocket `EVENT`) |
| POST | `/query` | Query Nostr events over HTTP with NIP-01 filters |
| POST | `/count` | Count Nostr events over HTTP with NIP-45 filters |
| POST | `/hooks/{id}` | Workflow webhook trigger (secret-authenticated) |
| POST | `/api/invites` | Mint a relay invitation (owner or admin) |
| POST | `/api/invites/claim` | Claim an invitation (exempt from the membership gate) |
| GET | `/api/join-policy` | Join policy documents for the invite flow |
| PUT | `/media/upload`, `/upload` | Upload media blob (Blossom) |
| GET/HEAD | `/media/{sha256_ext}` | Retrieve/probe media blob |
| GET | `/huddle/{channel_id}/audio` | Huddle audio WebSocket |
| GET/POST | `/operator/communities`, `/operator/communities/*` | Operator community provisioning and lifecycle (NIP-98, operator keys) |
| GET | `/git/{owner}/{repo}/info/refs` | Git smart HTTP advertisement |
| POST | `/git/{owner}/{repo}/git-upload-pack` | Git smart HTTP fetch |
| POST | `/git/{owner}/{repo}/git-receive-pack` | Git smart HTTP push |
| POST | `/internal/git/policy` | Internal git hook policy check |

The private health listener (`BUZZ_HEALTH_PORT`, default 8080) serves `/_liveness`, `/_readiness`, and `/_status`, the cached dependency report; see the chart's [readiness contract](deploy/charts/buzz/README.md#readiness-contract).

**Constants:**

| Constant | Value | Purpose |
|----------|-------|---------|
| `DEFAULT_MAX_FRAME_BYTES` | 524,288 | Max WebSocket frame size (`BUZZ_MAX_FRAME_BYTES`) |
| `MAX_SUBSCRIPTIONS` | 1024 | Per-connection subscription limit |
| `buzz_db::DEFAULT_MAX_PAGE_LIMIT` | 1000 | Per-filter historical query cap |
| `handler_semaphore` capacity | 1024 | Concurrent EVENT/REQ handlers (`BUZZ_MAX_CONCURRENT_HANDLERS`) |

**Does NOT:** implement business logic — delegates to the appropriate crate for every operation.

---

### buzz-acp — Agent Communication Protocol Harness

Standalone binary that bridges Buzz relay events to AI agents via the [Agent Communication Protocol](https://agentclientprotocol.com/) (ACP).

**Architecture:**

```
Buzz Relay ──WS──→ buzz-acp ──stdio (ACP/JSON-RPC)──→ Agent (Claude Code, Codex, goose, buzz-agent)
                                                          │
                                                     buzz CLI (replies)
```

`buzz-acp` spawns AI agent subprocesses (1–32, default 1), connects to the relay via WebSocket with NIP-42 auth, discovers channels via REST API, and queues `@mention` events per channel. At most one prompt is in-flight per channel. Queued events are batched into a single prompt sent via `session/prompt` over ACP. In a Voltage agent Sandbox it runs inside `sprig` with `buzz-agent` and `buzz-dev-mcp`.

**Key modules:**

| Module | Responsibility |
|--------|---------------|
| `relay.rs` | WebSocket + REST relay connection, NIP-42 auth |
| `queue.rs` | Per-channel event queue, batching, dedup |
| `pool.rs` | N-agent pool, claim/return lifecycle |
| `config.rs` | CLI/env/TOML configuration |
| `acp.rs` | ACP client, stdio JSON-RPC, timeouts |
| `filter.rs` | Subscription rules, evalexpr filtering |
| `gateway.rs` | Owner-delegated gateway keys the harness accepts |
| `transcript.rs` | NIP-AT turn transcripts (kind 44201) |
| `checkpoint.rs` | Workspace checkpoints after turns and at stop |

**Key behaviors:**
- Pool of 1–32 agent subprocesses with claim/return lifecycle.
- Per-channel queuing: at most one prompt in-flight per channel; subsequent @mentions queue until the agent responds.
- Crash recovery: agent subprocess crashes are detected and the agent is respawned.
- Depends on `buzz-core`, `buzz-sdk`, `buzz-ws-client`, `buzz-session-control`, and `buzz-persona`.

**Does NOT:** use a database.

---

### buzz-admin — Operator CLI

Subcommands:

| Subcommand | Purpose |
|------------|---------|
| `add-member` | Add a pubkey to the relay membership list (`--pubkey`, `--role`); accepts npub or hex; publishes kind:13534 roster |
| `remove-member` | Remove a pubkey from the relay membership list (`--pubkey`, optional `--role` guard); publishes kind:13534 roster |
| `republish-members` | Rewrite the kind:13534 roster from the stored members |
| `list-members` | List all relay members |
| `generate-key` | Generate a new Nostr keypair (for bootstrapping) |
| `migrate` | Run pending database migrations |
| `reconcile-channels` | Emit missing kind:39000/39001/39002 discovery events, or republish one channel's roster with `--channel` |
| `storage-snapshot` | Run one isolated S3 accounting scan and publish its complete Postgres snapshot |
| `partition-audit` | Audit the partition catalog over a read-only session |
| `product-feedback` | List product feedback across communities |
| `communities`, `deletions`, `user-deletions`, `nip-fi` | Multi-community lifecycle, deletion, and NIP-FI binding operations; Voltage does not use them |

The `buzz-admin` binary is shipped in the relay image (`/usr/local/bin/buzz-admin`). The membership commands read `DATABASE_URL`, `REDIS_URL`, `RELAY_URL`, and `BUZZ_RELAY_PRIVATE_KEY` from the environment, so the relay container already has what they need. On Voltage's relay, run it in that container:

```bash
kubectl --context <prod-context> -n buzz exec deploy/buzz -- buzz-admin add-member --pubkey <npub-or-hex>
```

The Helm chart can also schedule `buzz-admin storage-snapshot` and `buzz-admin deletions drain` as CronJobs (`storageAccounting`, `operatorJobs.deletionDrain`); both are off by default.

---

### buzz-test-client — Integration Test Harness

**`BuzzTestClient`** wraps a WebSocket connection with a `VecDeque<RelayMessage>` buffer for message interleaving. Methods: `connect`, `connect_unauthenticated`, `authenticate`, `send_event`, `send_text_message`, `subscribe`, `close_subscription`, `recv_event`, `collect_until_eose`, `disconnect`.

**Test coverage:** the suites in `tests/` include `e2e_relay.rs` (WebSocket protocol: auth, subscriptions, filters, limits, NIP-11), `e2e_media*.rs` (Blossom media), `e2e_nostr_interop.rs` (NIP-50 search, NIP-10 threads, NIP-17 gift wraps, DM discovery), `e2e_git.rs`, and `conformance_multitenant.rs`. The e2e tests are `#[ignore]` and require a running relay.

`src/main.rs` is a manual testing CLI (`buzz-test-cli`) with `--send`, `--subscribe`, `--channel`, `--url`, `--kind` flags. The `buzz-loadgen` binary is the relay load generator ([perf/LOADGEN.md](perf/LOADGEN.md)).

Defines `parse_relay_message`, `OkResponse`, `RelayMessage` directly in `src/lib.rs`.

---

## 7. Security Model

Every security-sensitive operation uses an explicit, verified pattern. No implicit trust.

### Authentication

| Concern | Mechanism |
|---------|-----------|
| NIP-42 timestamp | ±60 second tolerance — prevents replay attacks |
| AUTH events | Never stored in Postgres, never logged in audit chain |
| NIP-98 HTTP Auth | Schnorr-signed `kind:27235` events — URL and method verification |

### Input Validation

| Concern | Mechanism |
|---------|-----------|
| Schnorr signatures | `verify_event()` in `buzz-core` — every event verified before storage |
| Event ID | SHA-256 of canonical serialization verified independently of signature |
| Frame size | `BUZZ_MAX_FRAME_BYTES` (default 512 KiB) — oversized frames rejected, connection closed |
| Search event IDs | 64-char hex validation before URL construction — prevents path injection |
| Workflow step IDs | Alphanumeric + underscore only — prevents evalexpr variable injection |
| Partition names | Allowlist of table names + strict suffix/date validators — prevents DDL injection |

### SSRF Protection

`is_not_global_unicast(ip)` (compat alias `is_private_ip`) in `buzz-core` is an enumerated-deny policy: it blocks a specific set of non-public address classes and accepts everything else, including addresses not covered by an explicit deny rule (e.g. `fe00::1`). Blocked IPv4 classes: loopback (127.0.0.0/8), private RFC 1918 (10/8, 172.16/12, 192.168/16), link-local (169.254/16), unspecified (0/8), broadcast, CGNAT/RFC 6598 (100.64/10), benchmarking/RFC 2544 (198.18/15), IETF Protocol Assignments (192.0.0.0/24, globally reachable exceptions: 192.0.0.9 PCP anycast RFC 7723 and 192.0.0.10 TURN anycast RFC 8155), documentation/RFC 5737 (192.0.2/24, 198.51.100/24, 203.0.113/24), deprecated 6to4 relay anycast (192.88.99.0/24, RFC 7526, global=None/blank → conservative deny), multicast/RFC 5771 (224/4), and reserved class-E (240/4). Blocked IPv6 classes: loopback (::1), unspecified (::), ULA (fc00::/7), link-local (fe80::/10), deprecated site-local (fec0::/10, RFC 3879), multicast (ff00::/8), IETF Protocol Assignments envelope (2001::/23, global exceptions: 2001:1::1–::3 PCP/TURN/DNS-SD anycast, 2001:3::/32 AMT RFC 7450, 2001:4:112::/48 AS112-v6 RFC 7535, 2001:20::/28 ORCHIDv2 RFC 7343, 2001:30::/28 DETs RFC 9374), documentation (2001:db8::/32 RFC 3849, 3fff::/20 RFC 9637), 6to4 (2002::/16, RFC 3056), Discard-Only (100::/64, RFC 6666), Dummy IPv6 Prefix (100:0:0:1::/64, RFC 9780), SRv6 SIDs (5f00::/16, RFC 9252), and NAT64 local-use (64:ff9b:1::/48, RFC 8215). IPv4 embedded in IPv4-mapped, IPv4-compatible, and NAT64 well-known (64:ff9b::/96, RFC 6052) forms is checked recursively against the IPv4 table; SIIT IPv4-translated (::ffff:0:0:0/96) follows the same path.

Applied in: `buzz-auth` (NIP-FI JWKS fetches) and `buzz-workflow` (CallWebhook action).

JWKS uses `public_https` by default and applies this public-address check to
every resolved answer before pinning the first permitted address. Explicit
`mesh` mode accepts HTTP only for a DNS hostname (not an IP literal) without
userinfo, query, fragment, or backslash. It checks every DNS answer against the
positive address allow-list in the
[NIP-FI JWKS snapshot contract](docs/nips/NIP-FI.md#jwks-snapshot), rejects
empty or mixed answers, and pins the first checked address. Mesh selection is
an operator assertion, not a transport property the Rust relay verifies.
Operators must enforce mutual TLS peer authentication and integrity
protection, authorize the JWKS endpoint, and restrict egress. Unauthenticated
HTTP permits key substitution and issuer impersonation.

### Audit Integrity

- Hash chain: each entry's SHA-256 covers all fields including `prev_hash` — tampering any entry breaks all subsequent hashes
- Canonical JSON: `BTreeMap` for deterministic key ordering — hash is reproducible
- Single-writer lock: per-community `pg_advisory_xact_lock` inside the append transaction — prevents concurrent writes from breaking the chain; the lock releases on commit or rollback

### Access Control

- Channel membership is the only gate — enforced by the relay at every operation
- REQ handler checks access before subscription registration — no race window for private channel leaks
- TOCTOU-safe membership operations: all check-then-modify sequences run inside Postgres transactions
- Approval tokens: UUID (CSPRNG), stored as SHA-256 hash, single-use enforced with `AND status = 'pending'` in UPDATE

### Webhook Security

- Workflow webhooks: constant-time XOR comparison of stored UUID secret (not HMAC — compares the secret directly, not a body MAC)
- Outbound webhooks (CallWebhook): SSRF protection + redirects disabled + 1 MiB response cap

---

## 8. Infrastructure

The relay runs on Kubernetes from the Helm chart (see [How Voltage runs Buzz](#how-voltage-runs-buzz)). For local development, the root `docker-compose.yml` provides the backing services. All services include resource limits; most include health checks.

### Local Services

| Service | Image | Port | Purpose |
|---------|-------|------|---------|
| Postgres | `postgres:17-alpine` | 5432 | Primary event store — events, channels, workflows, audit; full-text search (`search_tsv` GIN) |
| Redis | `redis:7-alpine` | 6379 | Pub/sub fan-out, presence (SET EX), rate limits |
| Adminer | `adminer` | 8082 | DB web UI (dev only) |
| Keycloak | `quay.io/keycloak/keycloak:26.0` | 8180 | Local OAuth/OIDC testing |
| Silo (MinIO fork) | `pgsty/silo` | 9000 (API), 9001 (console) | S3-compatible object storage (media) |
| Prometheus | `prom/prometheus` | 9090 | Metrics collection |

### Postgres Schema (key tables)

| Table | Purpose |
|-------|---------|
| `events` | All stored Nostr events; monthly range-partitioned by `PARTITION BY RANGE` on `created_at`; multi-community mode keys every tenant-visible event by `community_id` |
| `channels` | Channel records (type, visibility, canvas, topic); `community_id` is immutable after creation in multi-community mode |
| `channel_members` | Membership with roles; soft-delete via `removed_at` |
| `workflows` | Workflow definitions (YAML stored as canonical JSON); scoped by community in multi-community mode |
| `workflow_runs` | Execution records with trigger context and trace |
| `workflow_approvals` | Approval gates (token stored as SHA-256 hash) |
| `audit_log` | Hash-chain audit entries; per-community chain/head in multi-community mode |
| `delivery_log` | Delivery tracking (partitioned; Rust module pending) |

### Redis Key Patterns

| Pattern | Type | TTL | Purpose |
|---------|------|-----|---------|
| `buzz:{community}:channel:{uuid}` | Pub/Sub channel | — | Channel event fan-out |
| `buzz:{community}:global` | Pub/Sub channel | — | Global (channel-less) event fan-out, including presence |
| `buzz:{community}:presence:{pubkey_hex}` | String | 180s | Online/away status |

### Full-Text Search (Postgres FTS)

Search runs over the `events.search_tsv` generated `tsvector` column on the
`events` table (no separate collection or service). The column is populated on
insert — `to_tsvector('simple', content)` — and excludes privacy-sensitive
kinds via `CASE WHEN kind IN (1059, 30300, 30622) THEN NULL`, so those rows are
storage-level unsearchable (a `NULL` tsvector never matches `@@`). A GIN index
(`idx_events_search_tsv`) backs the `@@` probe; in multi-community mode the
community-leading btree filters BitmapAnd with the GIN probe so every query is
fenced to its `community_id`. Prefix-mode relevance ranks only the newest 1000
matches; for a common prefix Postgres reads the `(community_id, created_at, id)`
primary key backward and stops there, still fenced by its leading
`community_id`.

---

## 9. Known Limitations

These are verified gaps in the current implementation — not design aspirations.

| # | Limitation | Detail |
|---|-----------|--------|
| 1 | **No sqlx offline query cache** | Uses `sqlx::query()` (runtime) not `sqlx::query!()` (compile-time). No `.sqlx/` directory. Queries are not validated at compile time. |
| 2 | **No dedicated typing REST endpoint** | Typing indicators (kind 20002) are delivered via both local fan-out and Redis pub/sub (cross-node). There is no REST endpoint to query current typers. |
| 3 | **Interrupted approval execution needs inspection** | Waiting gates and committed decisions survive restart. A resumed run interrupted during external work fails with `approval_resume_interrupted`; effects are not blindly replayed. |
| 4 | **Workflow actions partially stubbed** | The `send_dm` and `set_channel_topic` workflow actions are in the schema but return `NotImplemented` — a run that reaches one fails at execution (🚧 WF-07). |
