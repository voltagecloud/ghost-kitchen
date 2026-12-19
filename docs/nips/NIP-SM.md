NIP-SM
======

Shared Agent Memory
-------------------

`draft` `optional` `relay`

This NIP defines an ACL-scoped, structured memory format for **shared
(multiplayer) agent memory** on Nostr using addressable `kind:30182` events
([NIP-01](https://github.com/nostr-protocol/nips/blob/master/01.md)). It is the
multiplayer companion to [NIP-AE](NIP-AE.md) (`kind:30174`):

- **Private per-agent memory** stays encrypted to `(agent, owner)` in
  [NIP-AE](NIP-AE.md) `kind:30174`.
- **Shared workspace and channel memory** lives in `NIP-SM` `kind:30182` as
  plaintext, provenance-tracked JSON so multiple agents and human members within
  the same access-control boundary can read, audit, cite, and reconcile
  collective knowledge.

## Kind

This NIP claims `kind:30182` (`KIND_SHARED_MEMORY`). It is in the addressable
(parameterized replaceable) range (`30000–39999`) per
[NIP-01](https://github.com/nostr-protocol/nips/blob/master/01.md): relays keep
only the latest event per `(kind, pubkey, d)`.

## Slugs and Scope-Bound Addressing

A `kind:30182` record has a clean logical **slug** carried in `body.slug` (total
length ≤ 255 bytes). Three namespaces are defined:

1. **`skill/<slug>`** — shared task skills and operational playbooks.
2. **`person-skill/<64-hex-pubkey>/<slug>`** — person-specific task skills and
   collaboration preferences for a specific participant.
3. **`profile/<64-hex-pubkey>`** — shared person profile observations and
   stated preferences for a specific participant.

Where:

- `<64-hex-pubkey>` is 64 lowercase ASCII hex characters (`^[0-9a-f]{64}$`).
- `<slug>` matches the segmented lowercase grammar shared with NIP-AE:

```
^[a-z0-9][a-z0-9_-]{0,63}(/[a-z0-9][a-z0-9_-]{0,63})*$
```

Private per-agent memory slugs (`core`, `mem/…`) belong exclusively to
[NIP-AE](NIP-AE.md) `kind:30174` and are invalid in `kind:30182`.

### Scope-Bound `d` Tag

Because NIP-33 replacement is keyed on `(kind, pubkey, d)`, the event's `d` tag
MUST bind the ACL scope to the slug so workspace-scoped and channel-scoped
records (or records in different channels) never collide or supersede one
another:

- **Workspace scope**: `d = "ws:<slug>"` (e.g. `ws:skill/deploy-staging`)
- **Channel scope**: `d = "ch:<channel-uuid>:<slug>"` (e.g.
  `ch:550e8400-e29b-41d4-a716-446655440000:skill/deploy-staging`)

where `<channel-uuid>` is the canonical lowercase hyphenated UUID matching the
`h` tag and `body.scope.channel_id`. `body.slug` remains the clean logical slug
without the scope prefix.

## ACL Scopes

Every `kind:30182` event declares exactly one ACL scope via its `scope` tag,
its scope-bound `d` tag, and matching `body.scope`.

A **public workspace channel** is a channel in the same community with
`visibility == "open"`, `unlisted == false`, `channel_type != "dm"`, and
`channel_type != "system"`.

### 1. Workspace scope (`["scope", "workspace"]`, `["d", "ws:<slug>"]`)

- MUST NOT carry an `h` tag (`channel_id = NULL` on the relay).
- Readable by any authenticated member of the relay community. Relays MUST NOT
  serve `kind:30182` events to unauthenticated clients.
- **Write ACL**: relays resolve the effective writer principal (for a live
  posting gateway or an owned/NIP-OA-delegated agent, its delegating human
  owner; otherwise `event.pubkey`). When the community requires membership or
  has an `admin`/`owner` steward:
  - Workspace `skill/*` requires community `admin`/`owner` (or an owned agent
    or live gateway of one), because workspace skills are injected into every
    channel in the workspace.
  - Workspace `profile/<pubkey>` and `person-skill/<pubkey>/*` require the
    subject `<pubkey>` (or their owned agent/gateway) or a community
    `admin`/`owner` (or their owned agent/gateway), preventing arbitrary peers
    from injecting third-party requester prompts for another participant.
- **Provenance boundary**: workspace-scoped memory MUST ONLY cite live
  (non-deleted) workspace-visible sources — global public events or events in a
  public workspace channel. It MUST NEVER cite missing/unverifiable events,
  soft-deleted events, private DMs (`kind:1059` gift wraps or
  `channel_type == "dm"`), unlisted/system/private channels, author-only/p-gated
  /result-gated events, private agent engrams (`kind:30174`), team status
  (`kind:30623`), read state (`kind:30078`), owner-private teams (`kind:30176`),
  or unshared `SHARED_GATED_KINDS` (`kind:30175`/`30178` without
  `["shared", "true"]`).

### 2. Channel scope (`["scope", "channel"]`, `["d", "ch:<channel-uuid>:<slug>"]`, `["h", "<channel-uuid>"]`)

- MUST carry exactly one `h` tag whose value is the canonical lowercase
  hyphenated UUID of the target channel, matching both `body.scope.channel_id`
  and the `<channel-uuid>` embedded in the `d` tag.
- Target channel MUST NOT be a DM channel (`channel_type == "dm"`).
- **Ingest gate**: relays enforce existing channel membership, posting-role,
  unarchived-channel, and scoped-token checks on the authoring pubkey before
  accepting the event. Channel-scoped `skill/*` is writable by any active
  channel member with posting rights; channel-scoped `profile/<pubkey>` and
  `person-skill/<pubkey>/*` require the subject `<pubkey>`, a channel
  `admin`/`owner`, or a community `admin`/`owner` (resolving owned agents and
  live gateways to their owner).
- **Deletion gate**: NIP-09 `kind:5` deletions targeting a channel-scoped
  `kind:30182` record — whether by `e` tag OR by `a` tag
  (`30182:<pubkey>:ch:<channel-uuid>:<slug>`) — MUST enforce the same author /
  owner authority, channel membership, posting-role, unarchived-channel, and
  scoped-token checks before deleting the coordinate.
- **Read gate**: relays enforce existing channel membership on `REQ`, `COUNT`,
  HTTP `/query` and `/count`, NIP-50 search, and live fan-out so channel-scoped
  `kind:30182` events NEVER leak to non-members of private channels.
- **Provenance boundary**: sources cited by a channel-scoped memory MUST be
  live (non-deleted), non-restricted events whose author matches
  `SourceRef.author`, and whose channel is either absent (global public event),
  equal to `scope.channel_id` (same channel), or a public workspace channel
  (`visibility == "open" && !unlisted && channel_type != "dm" && channel_type != "system"`).
  Sources referencing DMs, unlisted/system channels, other private channels,
  soft-deleted or missing events, or restricted event kinds MUST be rejected.

## Event Envelope

```jsonc
{
  "kind": 30182,
  "pubkey": "<author_pubkey>",
  "created_at": <unix_seconds>,
  "tags": [
    ["d", "ws:<slug>" | "ch:<channel-uuid>:<slug>"],
    ["scope", "workspace" | "channel"],
    ["h", "<channel-uuid>"],         // REQUIRED iff scope == "channel"; FORBIDDEN for "workspace"
    ["p", "<target_64_hex_pubkey>"], // REQUIRED iff slug is person-skill/* or profile/*; FORBIDDEN for skill/*
    ["e", "<cited_source_event_id>"] // Zero or more; deduplicated subset of cited body.entries[*].sources[*].event_id
  ],
  "content": "<utf8_json_body>"
}
```

### Envelope Validation Rules

An event is valid only if ALL of the following hold:

1. `kind == 30182`.
2. `content` is valid UTF-8 JSON of at most 65,535 bytes with **no duplicate
   object member names** at any nesting depth, and parses into a valid
   `SharedMemoryBody` (`version == 1`).
3. Exactly one `d` tag (`["d", "<scope-bound-d>"]`), equal to
   `ws:<body.slug>` for workspace scope or
   `ch:<body.scope.channel_id>:<body.slug>` for channel scope, with `body.slug`
   valid per *Slugs*.
4. Exactly one `scope` tag (`["scope", "workspace"]` or `["scope", "channel"]`),
   matching `body.scope`.
5. `h` tag presence matches `scope`:
   - Zero `h` tags when `scope == "workspace"`.
   - Exactly one `["h", "<canonical-lowercase-uuid>"]` when `scope == "channel"`,
     matching `body.scope.channel_id`.
6. `p` tag presence matches the slug namespace:
   - Exactly one `["p", "<64-lower-hex>"]` matching the target pubkey for
     `person-skill/<pubkey>/<slug>` and `profile/<pubkey>`.
   - Zero `p` tags for `skill/<slug>`.
7. Every `e` tag has a valid 64 lowercase hex event ID, is unique among `e`
   tags, and appears in `body.entries[*].sources[*].event_id`. Builders SHOULD
   emit one deduplicated `e` tag per cited source event so relays and clients
   can locate dependent memories by `#e` when a source is deleted or edited.

Relays MUST enforce these envelope rules and fail-closed source provenance
checks before NIP-33 parameterized replacement so a malformed or leaky event can
never overwrite a valid head.

## Body Schema

```jsonc
{
  "version": 1,
  "slug": "skill/deploy-staging",
  "title": "Staging deployment checklist",
  "scope": { "type": "workspace" },
  // Or for channel scope:
  // "scope": { "type": "channel", "channel_id": "550e8400-e29b-41d4-a716-446655440000" },
  "entries": [
    {
      "id": "run-migrations-first",
      "text": "Always run database migrations before rolling out API pods.",
      "explicitness": "instructed",
      "sources": [
        {
          "event_id": "<64-lower-hex>",
          "author": "<64-lower-hex>",
          "channel_id": "550e8400-e29b-41d4-a716-446655440000" // optional
        }
      ],
      "applies_to": "team-payments", // optional context/team scope
      "repeat_count": 1,
      "updated_at": 1700000000
    }
  ]
}
```

### Tombstone Body

To withdraw an entire shared memory document, publish a replacement head with
`"tombstone": true` and `"entries": []`:

```jsonc
{
  "version": 1,
  "slug": "skill/deploy-staging",
  "title": "",
  "scope": { "type": "workspace" },
  "entries": [],
  "tombstone": true
}
```

Readers MUST treat a tombstoned head as absent.

### Field Constraints

- `version`: MUST be `1`.
- `slug`: valid NIP-SM logical slug (paired with the scope-bound `d` tag).
- `title`: non-empty (after trimming whitespace) and ≤ 200 bytes for live
  bodies; MAY be empty for tombstones.
- `entries`: at most 256 entries; MUST be empty when `tombstone == true`.
  Entry `id`s MUST be unique within a document, non-empty, ≤ 128 bytes, and free
  of control characters or whitespace.
- `entry.text`: non-empty (after trimming whitespace) and ≤ 8,192 bytes.
- `entry.sources`: non-empty (at least 1 and at most 32 sources per entry).
  Each `SourceRef` has lowercase 64-hex `event_id` and `author` (which MUST
  match the stored source event's signing pubkey), and optional `channel_id`
  (UUID, which if present MUST match the stored source event's channel).
  Relays verify that every cited source exists, is not soft-deleted, is not a
  restricted/private kind, and belongs either to no channel (global public
  event), to a public workspace channel (`open`, listed, non-DM, non-system),
  or — for channel-scoped memories — to `scope.channel_id`.
- `entry.applies_to`: optional non-empty context/team scope string (≤ 128
  bytes). Two entries with distinct `applies_to` values coexist rather than
  overwriting each other via last-write-wins.
- `entry.repeat_count`: non-negative integer (`u32`, `<= 10_000`) tracking
  repeated corrections/reinforcements.
- `entry.updated_at`: Unix timestamp in seconds (`u64`), bounded to at most
  `event.created_at + 60` seconds so future-dated entries cannot pin precedence
  ahead of newer updates.

## Explicitness Precedence

Each entry records how directly its fact was established, ordered from highest
to lowest explicitness:

```
instructed  >  stated  >  observed  >  inferred
```

- **`instructed`**: explicit directive or policy (e.g. "Always do X", "Never do
  Y").
- **`stated`**: directly asserted fact or preference by a participant.
- **`observed`**: directly observed behavior or outcome in an event/artifact.
- **`inferred`**: tentative conclusion derived indirectly from context.

### Conflict Resolution Rules

Two entries only conflict when they target the same fact and share the same
`applies_to` context (entries with different `applies_to` scopes coexist without
overwriting one another). When two entries conflict:

1. **`instructed` wins any conflict** against `stated`, `observed`, or
   `inferred`, regardless of timestamp. Between two `instructed` entries, the
   newer `updated_at` wins.
2. **`stated` beats `observed` and `inferred`**, regardless of timestamp.
   Between two `stated` entries, the newer `updated_at` wins.
3. **`observed` and `inferred` compare by recency** (`updated_at`): a newer
   `inferred` entry supersedes an older `observed` entry and vice versa. On an
   exact same-second timestamp tie, `observed` wins over `inferred`.

This defines a strict, asymmetric precedence order: if entry A supersedes entry
B, B never supersedes A.

## Repeat-Correction Rewrite Rule

When an agent or human corrects an existing entry again, writers MUST update
that entry **in place** rather than appending a duplicate entry:

1. Locate the existing entry by `entry.id`.
2. Rewrite `entry.text` with the corrected wording.
3. Increment `entry.repeat_count` (`repeat_count + 1`).
4. Append the new `SourceRef` to `entry.sources` if its `event_id` is not
   already present.
5. Update `entry.updated_at` to the correction timestamp.

A rising `repeat_count` signals a persistent misunderstanding or high-priority
instruction that should be surfaced prominently without bloating the document
with near-duplicate entries.

## Cascading Withdrawal

Every `MemoryEntry` is grounded in one or more cited `sources` (`event_id`).
When a cited source event is deleted ([NIP-09](https://github.com/nostr-protocol/nips/blob/master/09.md)
`kind:5`) or edited so that it no longer supports the claim:

1. Locate affected `kind:30182` heads (accelerated by querying `#e: [event_id]`).
2. Remove every `SourceRef` matching `withdrawn_event_id` from every entry's
   `sources`.
3. **Surviving entries**: any entry that retains at least one other surviving
   `SourceRef` remains in the document with its reduced `sources` list.
4. **Withdrawn entries**: any entry left with zero remaining `sources` MUST be
   removed from `entries`.
5. Publish a replacement `kind:30182` head (or a tombstone if the document
   should be retired) with a monotonically increasing `created_at`.

## Head Selection

Among valid `kind:30182` events for the same `(pubkey, d)`, the authoritative
head is the event with the greatest `created_at`; same-second ties are broken
by lowest lexicographic event `id` (identical to [NIP-01](https://github.com/nostr-protocol/nips/blob/master/01.md)
and [NIP-AE](NIP-AE.md)).

## Security Considerations

- **No cross-ACL leakage or replacement**: binding the scope into the `d` tag
  (`ws:<slug>` vs `ch:<channel-uuid>:<slug>`) prevents a workspace write or
  another channel's write from replacing a private channel's head.
- **Fail-closed provenance with no oracle**: relays MUST reject missing,
  soft-deleted, author-mismatched, private-kind, DM, unlisted, system, or
  restricted-channel sources using a single uniform error message so callers
  cannot probe the existence or visibility of unknown event IDs or channel
  UUIDs.
- **Deletion ACL parity**: both `e`-tag and `a`-tag `kind:5` deletions of a
  channel-scoped `kind:30182` head MUST enforce channel membership, post-role,
  unarchived-channel, and scoped-token checks.
- **No unauthenticated reads**: `kind:30182` is community/channel-internal
  operational memory; relays MUST require NIP-42 / NIP-98 authentication on all
  read surfaces.
- **No head poisoning**: relays MUST validate the full `kind:30182` envelope
  and JSON body before NIP-33 replacement so malformed payloads cannot displace
  a valid head.
- **Private memory isolation**: secrets, personal owner instructions, and
  DM-derived facts MUST remain encrypted in [NIP-AE](NIP-AE.md) `kind:30174`
  and never be written into `kind:30182`.
