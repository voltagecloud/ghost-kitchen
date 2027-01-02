//! Buzz V2 kind number registry.
//!
//! This module is the authoritative source for Buzz kind numbers.
//! All constants are `u32` — NIP-01 specifies kind as an unsigned integer,
//! and u32 covers the full range without truncation.

// Standard NIP kinds
/// NIP-01: User profile metadata.
pub const KIND_PROFILE: u32 = 0;
/// NIP-01: Short text note.
pub const KIND_TEXT_NOTE: u32 = 1;
/// NIP-02: Contact list / follow list.
pub const KIND_CONTACT_LIST: u32 = 3;
/// NIP-51: Mute list (replaceable, 10000–19999 range) — pubkeys/events/threads/words a user has muted.
///
/// User-owned global state, keyed by `(pubkey, kind)`. Same ownership/scope shape as kind:3.
pub const KIND_MUTE_LIST: u32 = 10000;
/// NIP-51: Pin list (replaceable) — events the user has pinned to their profile.
///
/// User-owned global state, keyed by `(pubkey, kind)`. The events referenced may live in
/// channels, but the pin list itself is profile-level state.
pub const KIND_PIN_LIST: u32 = 10001;
/// NIP-65: Relay list metadata (replaceable) — read/write relay preferences for the outbox model.
///
/// User-owned global state, keyed by `(pubkey, kind)`. Tags are `["r", url]` or
/// `["r", url, "read"]` / `["r", url, "write"]`.
pub const KIND_NIP65_RELAY_LIST_METADATA: u32 = 10002;
/// NIP-51: Bookmark list (replaceable) — events/articles/hashtags/URLs the user has bookmarked.
///
/// User-owned global state, keyed by `(pubkey, kind)`. References content but is not itself
/// channel-scoped content.
pub const KIND_BOOKMARK_LIST: u32 = 10003;
/// NIP-51: Emoji list (replaceable) — user preferred emojis and pointers to emoji sets.
pub const KIND_EMOJI_LIST: u32 = 10030;
/// NIP-51: Follow set (parameterized replaceable, 30000–39999 range) — named curated lists of pubkeys.
///
/// User-owned, keyed by `(pubkey, kind, d_tag)`. Allows multiple named follow lists on top of
/// the single kind:3 contact list (e.g. "close-friends", "news", "devs").
pub const KIND_FOLLOW_SET: u32 = 30000;
/// NIP-51: Bookmark set (parameterized replaceable) — named curated bookmark collections.
///
/// User-owned, keyed by `(pubkey, kind, d_tag)`.
pub const KIND_BOOKMARK_SET: u32 = 30003;
/// NIP-51 / NIP-30: Emoji set (parameterized replaceable).
///
/// User-owned, keyed by `(pubkey, kind, d_tag)`. Each member publishes their own
/// kind:30030 set (signed as themselves); the workspace emoji "palette" is the
/// client-side union of everyone's sets — a view computed on read, not stored
/// state. Ingest allowlists member-authored kind:30030/10030 (see
/// `required_scope_for_kind`), and the generic NIP-33 replace path keeps only the
/// latest per `(pubkey, d_tag)`.
pub const KIND_EMOJI_SET: u32 = 30030;
/// NIP-01: Channel metadata (replaceable). Not used by Buzz today.
pub const KIND_CHANNEL_METADATA: u32 = 41;
/// NIP-09: Event deletion request.
pub const KIND_DELETION: u32 = 5;
/// NIP-25: Content is emoji char or `+`/`-`.
pub const KIND_REACTION: u32 = 7;
/// NIP-17: Outer envelope for private DMs — hides sender, content, timestamp.
pub const KIND_GIFT_WRAP: u32 = 1059;
/// NIP-94: File metadata attachment.
pub const KIND_FILE_METADATA: u32 = 1063;
/// NIP-23: Long-form content (articles, blog posts, RFCs).
/// Parameterized replaceable (NIP-33, 30000–39999 range) — keyed by `(pubkey, kind, d_tag)`.
/// Stored globally (channel_id = NULL); author-owned, not channel-scoped.
pub const KIND_LONG_FORM: u32 = 30023;
/// NIP-38: User status (general, music, or custom d-tag).
/// Parameterized replaceable (NIP-33, 30000–39999 range) — keyed by `(pubkey, kind, d_tag)`.
/// Stored globally (channel_id = NULL); user-owned personal data, not channel-scoped.
pub const KIND_USER_STATUS: u32 = 30315;
/// NIP-78 / NIP-RS: Per-client read state blob for cross-device read position sync.
/// Parameterized replaceable (NIP-33, 30000–39999 range) — keyed by `(pubkey, kind, d_tag)`.
/// Stored globally (channel_id = NULL); user-owned personal data, not channel-scoped.
/// Content is NIP-44 encrypted to the user's own keypair.
pub const KIND_READ_STATE: u32 = 30078;
/// NIP-42 auth event — never stored (carries bearer tokens).
pub const KIND_AUTH: u32 = 22242;
/// BUD-01: Blossom upload auth (used in upload.rs, not stored).
pub const KIND_BLOSSOM_AUTH: u32 = 24242;
/// Buzz custom one-time identity binding proof (ephemeral, not stored).
pub const KIND_NOSTR_IDENTITY_BINDING: u32 = 24243;
/// Operator-listener registration proof: a target pubkey consents to mention
/// delivery to the listener in its `p` tag (HTTP body only, not stored).
pub const KIND_OPERATOR_LISTENER_REGISTRATION: u32 = 24245;
/// NIP-98: HTTP auth event (used in nip98.rs, not stored).
pub const KIND_HTTP_AUTH: u32 = 27235;

// NEW: Buzz command kinds (Pure Nostr plan)
/// Agent metadata + owner reference (replaceable, agent-authored).
pub const KIND_AGENT_PROFILE: u32 = 10100;

/// NIP-AE: Agent Engram (parameterized replaceable, agent-authored).
///
/// Encrypted memory record for AI agents. Addressed by `(pubkey_a, kind, d_tag)`,
/// where `d_tag` is an HMAC over the agent↔owner conversation key. See
/// `docs/nips/NIP-AE.md` and [`crate::engram`].
pub const KIND_AGENT_ENGRAM: u32 = 30174;

/// NIP-ER: Event Reminder (parameterized replaceable, author-only).
///
/// Encrypted, author-only reminder addressed by `(pubkey, kind, d_tag)`. The
/// public `not_before` tag tells supporting relays when the reminder is due;
/// the target, note, and state are NIP-44 encrypted to the author. Reads are
/// author-only (see [`AUTHOR_ONLY_KINDS`]). See `docs/nips/NIP-ER.md`.
pub const KIND_EVENT_REMINDER: u32 = 30300;

/// NIP-PL: encrypted push lease (parameterized replaceable, author-only).
///
/// The source event contains endpoint-bearing NIP-44 ciphertext and is readable
/// only by its authenticated author. Effective delivery state lives in the
/// dedicated push lease tables.
pub const KIND_PUSH_LEASE: u32 = 30350;

/// NIP-PMA: owner-encrypted private managed-agent aggregate.
///
/// Addressed by `(owner pubkey, kind, agent pubkey)`. The signed outer tags
/// expose only the agent coordinate, CAS generation/predecessor, and active/deleted
/// state required for relay enforcement. Content is NIP-44 v2 encrypted from
/// the owner's key to itself and contains the runnable identity/configuration
/// plus exact public projection bindings. See `docs/nips/NIP-PMA.md`.
pub const KIND_PRIVATE_MANAGED_AGENT: u32 = 30179;

// Backing storage for AUTHOR_ONLY_KINDS, sized and filled from the registry.
const AUTHOR_ONLY_COUNT: usize = count_matching(DescriptorFilter::AuthorOnly);
const AUTHOR_ONLY_KINDS_ARR: [u32; AUTHOR_ONLY_COUNT] =
    collect_matching::<AUTHOR_ONLY_COUNT>(DescriptorFilter::AuthorOnly);

/// Kinds whose stored events are readable only by their author.
///
/// Derived at compile time from [`KIND_DESCRIPTORS`]
/// (`capabilities.author_only`), the single source of truth for every kind
/// capability. Ascending by kind; every consumer treats it as a set.
///
/// The relay must never reveal the existence, count, tags, content, schedule,
/// or search matches of these events to anyone but the authenticated author.
/// Shared across the ingest write path (NIP-ER `not_before` validation) and the
/// read path (REQ/COUNT/subscription author-only filtering).
pub const AUTHOR_ONLY_KINDS: &[u32] = &AUTHOR_ONLY_KINDS_ARR;

/// Returns `true` if the event is readable only by its author: an
/// [`AUTHOR_ONLY_KINDS`] event, or a NIP-09 deletion whose `k` tag names one.
///
/// A deletion request reveals its targets' ids and deletion timing, so it
/// inherits the target's privacy. It is classified by its own `k` tag, not by
/// a target lookup, so it stays private after the target is gone; ingest
/// rejects a deletion of a stored author-only event without that tag.
pub fn is_author_only_event_kind(event: &nostr::Event) -> bool {
    let kind = event_kind_u32(event);
    if AUTHOR_ONLY_KINDS.contains(&kind) {
        return true;
    }
    kind == KIND_DELETION && k_tag_kinds(event).any(|k| AUTHOR_ONLY_KINDS.contains(&k))
}

/// Kinds named by an event's well-formed `["k", "<kind>"]` tags.
///
/// Only canonical decimal values count (`"30300"`, not `"030300"` or
/// `"+30300"`), so this agrees with SQL that matches the tag value as text.
pub fn k_tag_kinds(event: &nostr::Event) -> impl Iterator<Item = u32> + '_ {
    event.tags.iter().filter_map(|tag| match tag.as_slice() {
        [name, value, ..] if name == "k" => parse_canonical_u32(value),
        _ => None,
    })
}

fn parse_canonical_u32(value: &str) -> Option<u32> {
    let bytes = value.as_bytes();
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    if bytes.len() > 1 && bytes[0] == b'0' {
        return None;
    }
    value.parse::<u32>().ok()
}

// Backing storage for RESULT_GATED_KINDS, sized and filled from the registry.
const RESULT_GATED_COUNT: usize = count_matching(DescriptorFilter::ResultGated);
const RESULT_GATED_KINDS_ARR: [u32; RESULT_GATED_COUNT] =
    collect_matching::<RESULT_GATED_COUNT>(DescriptorFilter::ResultGated);

/// Kinds that require a result-level read gate beyond the filter-layer
/// `#p` check: even a reader who knows an event id MUST match the event's
/// `#p` tag to receive the event. This closes the kindless `{ids:[…]}` read
/// path for events whose existence must not be leaked.
///
/// Derived at compile time from [`KIND_DESCRIPTORS`]
/// (`capabilities.result_gated`), the single source of truth.
///
/// Membership notices (44100/44101) are here because the relay signs them, so
/// their id is not author-bound, and they name the target, the channel and
/// the actor. A system channel's notice must not reach anyone but its target.
///
/// This is the one list every delivery surface reads: the filter-level `ids`
/// exemption, `reader_authorized_for_event` (WS/HTTP history, push), live
/// fan-out (same pod and Redis), and the COUNT fallback
/// (`filter_can_match_result_gated_kinds`).
pub const RESULT_GATED_KINDS: &[u32] = &RESULT_GATED_KINDS_ARR;

// Backing storage for P_GATED_KINDS, sized and filled from the registry.
const P_GATED_COUNT: usize = count_matching(DescriptorFilter::PGated);
const P_GATED_KINDS_ARR: [u32; P_GATED_COUNT] =
    collect_matching::<P_GATED_COUNT>(DescriptorFilter::PGated);

/// Kinds whose stored events have `#p`-bound read access — readable only by
/// subscribers whose pubkey appears in the event's `#p` tag.
///
/// Derived at compile time from [`KIND_DESCRIPTORS`]
/// (`capabilities.p_gated`), the single source of truth.
///
/// The relay enforces this at the filter layer (`p_gated_filters_authorized`):
/// a REQ that can match any kind in this set is closed unless the filter's
/// `#p` values exactly equal the authenticated reader's pubkey. A stored
/// (non-ephemeral) kind in this set also needs a NULL `search_tsv`, so the
/// event is unsearchable through NIP-50 FTS (`schema/tables/public/events.sql`
/// and the migrations — drift caught by
/// `p_gated_persistent_kinds_have_storage_null_tsvector` in
/// `crates/buzz-search/tests/postgres_fts_integration.rs`), unless ingest
/// enforces ciphertext-only content for it: see
/// [`CIPHERTEXT_ONLY_P_GATED_KINDS`].
///
/// Ephemeral kinds (20000–29999, e.g. [`KIND_AGENT_OBSERVER_FRAME`]) are
/// included for filter-layer enforcement but are never stored, so the
/// storage-layer search defense does not apply to them.
pub const P_GATED_KINDS: &[u32] = &P_GATED_KINDS_ARR;

// Backing storage for CIPHERTEXT_ONLY_P_GATED_KINDS, from the registry.
const CIPHERTEXT_P_GATED_COUNT: usize = count_matching(DescriptorFilter::CiphertextOnlyPGated);
const CIPHERTEXT_P_GATED_ARR: [u32; CIPHERTEXT_P_GATED_COUNT] =
    collect_matching::<CIPHERTEXT_P_GATED_COUNT>(DescriptorFilter::CiphertextOnlyPGated);

/// Stored [`P_GATED_KINDS`] exempt from the NULL `search_tsv` rule because
/// relay ingest admits them only with NIP-44 v2 ciphertext content (base64,
/// version byte `0x02`, NIP-44 length bounds).
///
/// Derived at compile time from [`KIND_DESCRIPTORS`]
/// (`capabilities.p_gated && capabilities.ciphertext_only`), the single
/// source of truth.
///
/// Indexing such content tokenizes base64 ciphertext, which reveals nothing
/// about the plaintext, so the kind needs no `search_tsv` schema change (a
/// change to that generated column rewrites the whole events table; see
/// `docs/database.md`). The filter-level `#p` gate still guards every read.
/// Ingest enforces the content rule for every kind listed here, so adding a
/// kind here is what makes the exemption safe.
pub const CIPHERTEXT_ONLY_P_GATED_KINDS: &[u32] = &CIPHERTEXT_P_GATED_ARR;

/// NIP-AP: Agent Persona (parameterized replaceable, owner-authored).
///
/// Persona definition event published by the workspace owner. Addressed by
/// `(pubkey, kind, d_tag)` where `d_tag` is the plaintext persona slug.
/// Content is a JSON body containing persona fields (system_prompt,
/// display_name, avatar_url, runtime, model, provider, name_pool).
///
/// # Access control: author-only-unless-shared
///
/// Kind 30175 uses **shared-tag-gated** read semantics to protect system
/// prompts and `respond_to_allowlist` pubkeys from being visible to all
/// community members as a side-effect of device sync:
///
/// - Events WITHOUT a `["shared", "true"]` tag are readable only by their
///   author. Foreign REQ/COUNT/fan-out/ids-lookup requests silently omit them.
/// - Events WITH exactly `["shared", "true"]` are readable community-wide,
///   enabling the opt-in agent catalog (`{kinds:[30175]}` all-authors).
///
/// Device sync already queries `authors:[self]`, so this gate never affects
/// self-reads. The `shared` tag is a tag (not a content field) so toggling
/// sharing does not change content bytes or the drift/`source_version` hash
/// (`persona_content_hash`) used by persona sync.
///
/// Ingest rejects malformed `shared` tags (any value other than `"true"`,
/// or more than one `shared` tag) so no ambiguous heads can exist.
pub const KIND_PERSONA: u32 = 30175;

// Backing storage for SHARED_GATED_KINDS, sized and filled from the registry.
const SHARED_GATED_COUNT: usize = count_matching(DescriptorFilter::SharedGated);
const SHARED_GATED_KINDS_ARR: [u32; SHARED_GATED_COUNT] =
    collect_matching::<SHARED_GATED_COUNT>(DescriptorFilter::SharedGated);

/// Kinds that use the author-only-unless-shared read model.
///
/// Derived at compile time from [`KIND_DESCRIPTORS`]
/// (`capabilities.shared_gated`), the single source of truth.
///
/// Events of these kinds may only be delivered to foreign readers when the
/// event carries exactly `["shared", "true"]`. Every relay read chokepoint
/// consults this set: REQ historical delivery, live fan-out, COUNT fallback,
/// the `ids`-lookup result gate, both HTTP surfaces, and the pre-`LIMIT` SQL
/// visibility pushdown in `buzz-db`.
///
/// Membership is a privacy decision, not a convenience: adding a kind here
/// makes its events invisible to foreign readers until their author opts in,
/// and the opt-in must be a `shared` TAG (not a content field) so that
/// toggling it leaves content bytes — and any content hash derived from them —
/// unchanged.
///
/// `KIND_TEAM` (30176) is deliberately NOT a member. Its writers never emit
/// `shared`, so catalog opt-in semantics do not describe it; it needs
/// owner-private read semantics instead, which is a separate change.
pub const SHARED_GATED_KINDS: &[u32] = &SHARED_GATED_KINDS_ARR;

/// Returns `true` if `kind` uses the author-only-unless-shared read model
/// (see [`SHARED_GATED_KINDS`] and [`KIND_DESCRIPTORS`]).
pub const fn is_shared_gated_kind(kind: u32) -> bool {
    match descriptor(kind) {
        Some(desc) => desc.capabilities.shared_gated,
        None => false,
    }
}

/// Returns `true` if the event is a shared-gated kind AND the requester is NOT
/// the author AND the event does NOT carry `["shared", "true"]`. All three
/// conditions must hold to withhold the event.
///
/// This is the per-event gate used by REQ historical delivery, live fan-out,
/// and COUNT fallback paths. It is intentionally independent of
/// `is_author_only_event` — shared-gated events with `["shared", "true"]` MUST
/// reach foreign readers; stripping them at the author-only layer would break
/// the catalog query.
pub fn is_unshared_gated_event(event: &nostr::Event, requester_pubkey_bytes: &[u8]) -> bool {
    let kind = event.kind.as_u16() as u32;
    if !is_shared_gated_kind(kind) {
        return false;
    }
    // Author reads are always allowed.
    if event.pubkey.to_bytes() == requester_pubkey_bytes {
        return false;
    }
    // Foreign reader: allowed only if the event is explicitly shared.
    !event_is_shared(event)
}

/// Returns `true` if the event carries exactly one `["shared", "true"]` tag.
///
/// Kind-agnostic: this is purely the tag-shape predicate. The kind check lives
/// in [`is_shared_gated_kind`], so callers that need "is this event shared"
/// for a kind they already know (e.g. a client deciding whether its own
/// retained head is published) can use this directly.
///
/// Requires the tag to have exactly two elements so that a three-element shape
/// like `["shared","true","extra"]` is NOT treated as shared. Ingest enforces
/// the same exact shape, so a well-stored event either has no `shared` tag
/// (author-only) or exactly one with precisely two elements and value `"true"`
/// (community-readable). This helper fails closed on any non-exact shape
/// independently of ingest guarantees.
pub fn event_is_shared(event: &nostr::Event) -> bool {
    let mut count = 0usize;
    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        if parts.len() == 2 && parts[0].as_str() == "shared" {
            if parts[1].as_str() != "true" {
                return false;
            }
            count += 1;
        } else if !parts.is_empty() && parts[0].as_str() == "shared" {
            // Non-exact shape (wrong length) — fail closed: not shared.
            return false;
        }
    }
    count == 1
}

/// NIP-AP: Agent Team (parameterized replaceable, owner-authored).
///
/// Team definition event published by the workspace owner. Addressed by
/// `(pubkey, kind, d_tag)` where `d_tag` is the team's stable id. Content is a
/// JSON body projecting public team fields (name, description, persona_ids).
/// A team is a user-facing grouping of personas; publishing keeps it
/// authoritative across clients and reboots, mirroring `KIND_PERSONA`.
pub const KIND_TEAM: u32 = 30176;

/// NIP-AP: Managed Agent (parameterized replaceable, owner-authored).
///
/// Managed-agent definition event published by the workspace owner. Addressed
/// by `(pubkey, kind, d_tag)` where `d_tag` is the agent's pubkey. Content is
/// an explicit opt-IN allowlist projection of the agent record — it MUST never
/// carry the agent's secret key, NIP-OA auth tag, env vars, or runtime fields,
/// since these events are world-readable on the relay.
pub const KIND_MANAGED_AGENT: u32 = 30177;

/// Owner-signed, channel-scoped permission to invoke an agent (NIP-33).
/// The coordinate is `<agent hex>:<channel UUID>`. Disabled heads revoke access;
/// absent grants never authorize another member. Credentials are not included.
pub const KIND_AGENT_CHANNEL_GRANT: u32 = 30180;

/// Owner-signed delegation of a gateway key (NIP-33, coordinate = gateway hex).
///
/// A live head lets the named gateway key drive the signer's own remote
/// agents: mention-launch them, prompt them in their threads, cancel a turn,
/// and receive their observer telemetry. It never makes the gateway an owner
/// or an agent anywhere else. Every enabled head carries a NIP-40
/// `expiration`. Revocation is a newer disabled head; the relay ignores NIP-09
/// deletions of this kind so an old signed grant cannot be replayed into an
/// empty coordinate. See `docs/agent-gateway-key.md`.
pub const KIND_AGENT_GATEWAY_DELEGATION: u32 = 30181;
/// Private dispatch control command. Only its coordinate watermark persists.
pub const KIND_DISPATCH_CONTROL: u32 = 30184;

/// Pending sharing choice (parameterized replaceable), signed by the owner's
/// live gateway key (kind 30181 head plus `buzz-gateway` profile tag).
///
/// Addressed by `d = <agent hex>:<channel UUID>`, scoped by `h`, and naming the
/// owner in a `p` tag. The only valid choice is `private`: a gateway can ask
/// the owner's personal host to restrict an agent but never to widen access.
/// 30182 is [`KIND_SHARED_MEMORY`], so this kind is 30183. See
/// `voltage/paseo-agent-allowlist.md`.
pub const KIND_AGENT_SHARING_CHOICE: u32 = 30183;

/// NIP-SM: Shared Agent Memory / Multiplayer Memory (parameterized replaceable).
///
/// ACL-scoped structured memory companion to [`KIND_AGENT_ENGRAM`] (NIP-AE).
/// Addressed by `(pubkey, kind, d_tag)` where `d_tag` binds the ACL scope to a
/// plaintext slug (`ws:<slug>` for workspace scope, `ch:<channel-uuid>:<slug>`
/// for channel scope) and `<slug>` is in one of three namespaces:
/// `skill/<slug>`, `person-skill/<pubkey>/<slug>`, or `profile/<pubkey>`.
///
/// Access control is determined by the `scope` tag:
/// - `["scope", "workspace"]` (no `h` tag): readable by authenticated community
///   members; may only cite workspace-visible sources.
/// - `["scope", "channel"]` + `["h", "<channel-uuid>"]`: membership-gated on
///   ingest and read via the relay's channel membership checks.
///
/// See `docs/nips/NIP-SM.md` and [`crate::shared_memory`].
pub const KIND_SHARED_MEMORY: u32 = 30182;

/// NIP-AP: Team Catalog projection (parameterized replaceable, owner-authored).
///
/// The shareable projection of a team, addressed by `(pubkey, kind, d_tag)`
/// where `d_tag` is the team's stable id. Content is a versioned JSON body
/// carrying sanitized team fields plus ordered, EMBEDDED member definition
/// projections.
///
/// # Why this is not a `shared` tag on [`KIND_TEAM`]
///
/// A team's members live in kind 30175 events that are author-only unless
/// individually shared, so a foreign reader of a shared team could never
/// hydrate its members. This kind therefore embeds the member projections
/// rather than referencing them: the share is atomic, it covers built-in
/// members that have no 30175 head at all, it is immune to local-id/d-tag
/// divergence, and an unshared 30175 stays private. Kind 30176's wire body is
/// untouched, so device sync keeps its contract.
///
/// # Access control
///
/// Member of [`SHARED_GATED_KINDS`]: author-only unless the event carries
/// exactly `["shared", "true"]`. Ingest additionally requires exactly one
/// non-empty, bounded `d` tag — generic NIP-33 storage maps a missing `d` to
/// the empty coordinate, which would collapse every team into one slot.
///
/// Content carries only sanitized fields: no env vars, no `respond_to`
/// allowlist pubkeys, no source or local ids, no filesystem paths, no secrets.
pub const KIND_TEAM_CATALOG: u32 = 30178;

// NIP-56 reporting
/// NIP-56: Report an event, pubkey, or blob to relay moderators (kind:1984).
///
/// Accepted at ingest, persisted to the tenant-scoped `moderation_reports`
/// queue, and never fanned out publicly. Reports are signals, not triggers:
/// the relay never auto-actions on them (NIP-56).
pub const KIND_REPORT: u32 = 1984;

/// Buzz product feedback submission. Accepted at ingest, sidecarred to the
/// deployment feedback table, and never stored or fanned out as an event.
pub const KIND_PRODUCT_FEEDBACK: u32 = 42000;

// NIP-29 group admin events
/// NIP-29: Add a user to a group.
pub const KIND_NIP29_PUT_USER: u32 = 9000;
/// NIP-29: Remove a user from a group.
pub const KIND_NIP29_REMOVE_USER: u32 = 9001;
/// NIP-29: Edit group metadata.
pub const KIND_NIP29_EDIT_METADATA: u32 = 9002;
/// NIP-29: Delete an event from a group.
pub const KIND_NIP29_DELETE_EVENT: u32 = 9005;
/// NIP-29: Create a new group.
pub const KIND_NIP29_CREATE_GROUP: u32 = 9007;
/// NIP-29: Delete a group.
pub const KIND_NIP29_DELETE_GROUP: u32 = 9008;
/// NIP-29: Create an invite to a group.
pub const KIND_NIP29_CREATE_INVITE: u32 = 9009;
/// NIP-29: Request to join a group.
pub const KIND_NIP29_JOIN_REQUEST: u32 = 9021;
/// NIP-29: Request to leave a group.
pub const KIND_NIP29_LEAVE_REQUEST: u32 = 9022;

// Buzz community moderation commands (mod-signed, processed like 9030-series:
// validated + executed directly, never stored as regular events; every
// accepted command writes a `moderation_actions` audit row).
/// Moderation: ban a pubkey from the community (`p` tag target, optional
/// `expiration` + `reason` tags).
pub const KIND_MODERATION_BAN: u32 = 9040;
/// Moderation: lift a community ban (`p` tag target).
pub const KIND_MODERATION_UNBAN: u32 = 9041;
/// Moderation: timeout (write-block) a pubkey until an `expiration` tag
/// timestamp (`p` tag target, optional `reason`).
pub const KIND_MODERATION_TIMEOUT: u32 = 9042;
/// Moderation: clear a timeout early (`p` tag target).
pub const KIND_MODERATION_UNTIMEOUT: u32 = 9043;
/// Moderation: resolve a report (`report` tag = report event id hex,
/// `status` tag = resolved|dismissed, `action` tag =
/// delete|kick|ban|timeout|dismiss|escalate — see
/// `handlers/moderation_commands.rs` for the pinned vocabulary).
pub const KIND_MODERATION_RESOLVE_REPORT: u32 = 9044;

/// Returns `true` for community moderation command kinds (9040–9044).
///
/// The canonical route check — use this instead of scattering
/// `9040..=9044` matches across ingest/dispatch.
pub const fn is_moderation_command_kind(kind: u32) -> bool {
    matches!(
        kind,
        KIND_MODERATION_BAN
            | KIND_MODERATION_UNBAN
            | KIND_MODERATION_TIMEOUT
            | KIND_MODERATION_UNTIMEOUT
            | KIND_MODERATION_RESOLVE_REPORT
    )
}

// NIP-43 relay membership admin commands
/// NIP-43: Add a pubkey to the relay member list.
pub const RELAY_ADMIN_ADD_MEMBER: u32 = 9030;
/// NIP-43: Remove a pubkey from the relay member list.
pub const RELAY_ADMIN_REMOVE_MEMBER: u32 = 9031;
/// NIP-43: Change the role of an existing relay member.
pub const RELAY_ADMIN_CHANGE_ROLE: u32 = 9032;
/// Buzz: Set the workspace profile (icon). Admin/owner-signed command.
pub const RELAY_ADMIN_SET_WORKSPACE_PROFILE: u32 = 9033;
// NIP-43 relay membership announcement events (relay-signed)
/// NIP-43: Relay membership list snapshot (relay-signed, replaceable by convention).
pub const KIND_NIP43_MEMBERSHIP_LIST: u32 = 13534;
/// NIP-43: Member added announcement (relay-signed).
pub const KIND_NIP43_MEMBER_ADDED: u32 = 8000;
/// NIP-43: Member removed announcement (relay-signed).
pub const KIND_NIP43_MEMBER_REMOVED: u32 = 8001;
/// NIP-43: User leave request (user-signed, ephemeral).
pub const KIND_NIP43_LEAVE_REQUEST: u32 = 28936;

// NIP-IA identity archival requests (user/agent/owner-signed)
/// NIP-IA: Request that the relay archive a target identity.
pub const KIND_IA_ARCHIVE_REQUEST: u32 = 9035;
/// NIP-IA: Request that the relay unarchive a target identity.
pub const KIND_IA_UNARCHIVE_REQUEST: u32 = 9036;

// NIP-IA identity archival announcement events (relay-signed)
/// NIP-IA: Archived-identity delta (relay-signed).
pub const KIND_IA_ARCHIVED: u32 = 8002;
/// NIP-IA: Unarchived-identity delta (relay-signed).
pub const KIND_IA_UNARCHIVED: u32 = 8003;
/// NIP-IA: Archived identities list snapshot (relay-signed, replaceable).
pub const KIND_IA_ARCHIVED_LIST: u32 = 13535;

// NIP-29 group state (addressable range 39000–39003)
/// NIP-29: Addressable group metadata state.
pub const KIND_NIP29_GROUP_METADATA: u32 = 39000;
/// NIP-29: Addressable group admins list.
pub const KIND_NIP29_GROUP_ADMINS: u32 = 39001;
/// NIP-29: Addressable group members list.
pub const KIND_NIP29_GROUP_MEMBERS: u32 = 39002;
/// NIP-29: Addressable group roles definition.
pub const KIND_NIP29_GROUP_ROLES: u32 = 39003;

// Channel-window overlays (relay-signed, synthesized at query time, never
// stored). Appended to bridge `/query` responses for `top_level` window
// requests — see docs/bridge-channel-window.md.
/// Thread summary overlay: `e`/`d` tag = root event id, content =
/// `{reply_count, descendant_count, last_reply_at, participants}`.
pub const KIND_THREAD_SUMMARY: u32 = 39005;
/// Window bounds overlay: `d` tag = `<channel_id>:<request-cursor-or-head>`,
/// content = `{has_more, next_cursor}`. The only authority on exhaustion —
/// clients must not infer `has_more` from row counts.
pub const KIND_WINDOW_BOUNDS: u32 = 39006;
/// NIP-CW thread-mode query-time bounds, bound to a normalized newest-first thread request.
pub const KIND_THREAD_WINDOW_BOUNDS: u32 = 39007;

/// Workflow definition (parameterized replaceable, d=workflow_uuid).
pub const KIND_WORKFLOW_DEF: u32 = 30620;

/// NIP-DV: per-viewer DM visibility snapshot (relay-signed, parameterized
/// replaceable, d=viewer_pubkey). Carries one `h` tag per DM the viewer has
/// hidden from their sidebar. Re-published by the relay on every hide/unhide so
/// the latest event is always the authoritative hidden set. The relay knows
/// `hidden_at` per viewer; this is the only Nostr-visible projection of it.
pub const KIND_DM_VISIBILITY: u32 = 30622;

/// Owner-signed, channel-scoped coarse team status snapshot.
/// Uses dedicated owner, audience, root and ordering enforcement.
pub const KIND_TEAM_AGENT_STATUS: u32 = 30623;

/// NIP-IG: integration record (parameterized replaceable, d=dedup key).
///
/// Published by an integration publisher such as `buzz-ingest` for every
/// external occurrence (a Linear comment, a GitHub check run, a Slack message)
/// and every external thread it mirrors. The `d` tag is the stable dedup key,
/// so a redelivered provider webhook resolves to the same record instead of a
/// second message. The `message` tag names the kind:9 event that renders the
/// occurrence in the channel. The record content holds a bounded base64
/// write-ahead plan; ordinary message searches select kind 9. Requires an `h` tag. See
/// `docs/nips/NIP-IG.md`.
pub const KIND_INTEGRATION_RECORD: u32 = 30624;

/// Lower bound of the NIP-33 parameterized replaceable range (30000–39999).
pub const PARAM_REPLACEABLE_KIND_MIN: u32 = 30000;
/// Upper bound of the NIP-33 parameterized replaceable range (30000–39999).
pub const PARAM_REPLACEABLE_KIND_MAX: u32 = 39999;

/// Lower bound of the ephemeral event range (20000–29999). Never stored.
pub const EPHEMERAL_KIND_MIN: u32 = 20000;
/// Upper bound of the ephemeral event range (20000–29999). Never stored.
pub const EPHEMERAL_KIND_MAX: u32 = 29999;

// Ephemeral events (20000–29999) — Redis pub/sub only, never stored.
/// Ephemeral: user presence update (online/away/offline).
pub const KIND_PRESENCE_UPDATE: u32 = 20001;
/// NIP-AB: Device pairing event. Ephemeral — relay may discard after delivery.
pub const KIND_PAIRING: u32 = 24134;
/// Ephemeral: typing indicator for a channel.
pub const KIND_TYPING_INDICATOR: u32 = 20002;
/// Ephemeral: an owner's presence for its agents. Content is the status, each
/// `p` tag names one agent the signer owns. Never the signer's own presence.
pub const KIND_AGENT_PRESENCE: u32 = 20003;
/// Ephemeral: owner-scoped encrypted agent observer telemetry and control frame.
pub const KIND_AGENT_OBSERVER_FRAME: u32 = 24200;
/// Ephemeral: huddle emoji reaction burst. Channel-scoped to the ephemeral
/// huddle channel with an `h` tag; never stored in the timeline.
pub const KIND_HUDDLE_REACTION: u32 = 24810;
/// Ephemeral: NIP-44 encrypted Sandbox session control request or reply
/// between a remote-agent provider and its session manager
/// (`crates/buzz-session-control`). `p`-tagged to the recipient. Must stay
/// ephemeral: the content carries agent keys and launch secrets.
pub const KIND_SANDBOX_SESSION_CONTROL: u32 = 24210;
/// Ephemeral: NIP-44 encrypted, versioned job telemetry from a producer
/// inside a Sandbox to the controller owner, or the owner's acknowledgement
/// back (`docs/nips/NIP-JE.md`, `crates/buzz-sdk/src/job_events.rs`).
/// `p`-tagged to the recipient and bound to an owner-signed scope grant. Never
/// carries an `h` tag, so it can never enter a channel or thread. Must stay
/// ephemeral: the relay never stores it, and producers retry from their own
/// durable outbox until the owner acknowledges.
pub const KIND_SCOPED_JOB_EVENT: u32 = 24211;
// Kind 24212 is reserved for owner-signed, single-use workflow draft
// authorizations (v1 `buzz:workflow-draft:v1` and v2 `buzz:workflow-draft:v2`)
// carried in direct-job HTTP requests (`buzz_sdk::workflow_draft::KIND`
// in `crates/buzz-sdk/src/workflow_draft.rs`). It is not registered as a relay
// kind and is never accepted by or stored on the relay.
// Stream messaging
/// NIP-29 group chat message kind. V1 used kind:10001 (replaceable range — wrong), then 40001.
///
/// Agent shutdown convention: the agent's owner sends a kind:9 message with content
/// `"!shutdown"` and a `#p` tag mentioning the agent. The harness exits gracefully.
/// This is a convention, not a new event kind — uses regular stream messages.
pub const KIND_STREAM_MESSAGE: u32 = 9;
/// V1 used kind:10002 (replaceable range — wrong).
pub const KIND_STREAM_MESSAGE_V2: u32 = 40002;
/// V1 used kind:10004 (replaceable range + NIP-51 collision — wrong).
pub const KIND_STREAM_MESSAGE_EDIT: u32 = 40003;
/// A stream message that has been pinned in a channel.
pub const KIND_STREAM_MESSAGE_PINNED: u32 = 40004;
/// A stream message that has been bookmarked by a user.
pub const KIND_STREAM_MESSAGE_BOOKMARKED: u32 = 40005;
/// A stream message scheduled for future delivery.
pub const KIND_STREAM_MESSAGE_SCHEDULED: u32 = 40006;
/// A reminder attached to a stream message or time.
pub const KIND_STREAM_REMINDER: u32 = 40007;
/// A diff/patch message showing file changes (unified diff format).
pub const KIND_STREAM_MESSAGE_DIFF: u32 = 40008;
/// Canvas (shared document) for a channel.
pub const KIND_CANVAS: u32 = 40100;
/// System message for channel state changes (join, leave, rename, etc.).
pub const KIND_SYSTEM_MESSAGE: u32 = 40099;

// Relay-only sidecar kinds (never client-submitted)
/// Channel metadata with computed fields (relay-signed sidecar).
pub const KIND_CHANNEL_SUMMARY: u32 = 40901;
/// Bulk presence state (relay-signed sidecar).
pub const KIND_PRESENCE_SNAPSHOT: u32 = 40902;

// Direct messages (41000–41999)
/// Open/create DM (p-tags = participants).
pub const KIND_DM_OPEN: u32 = 41010;
/// Add member to group DM.
pub const KIND_DM_ADD_MEMBER: u32 = 41011;
/// Hide DM from sidebar.
pub const KIND_DM_HIDE: u32 = 41012;
/// A new direct-message conversation was created.
pub const KIND_DM_CREATED: u32 = 41001;

// Agent job protocol (43000–43999)
// Not using NIP-90 kinds (5000–6999) — Buzz requires auth chains (depth ≤ 3, breadth ≤ 10).
/// An agent job was requested.
pub const KIND_JOB_REQUEST: u32 = 43001;
/// An agent accepted a job request.
pub const KIND_JOB_ACCEPTED: u32 = 43002;
/// Progress update for an in-flight agent job.
pub const KIND_JOB_PROGRESS: u32 = 43003;
/// Final result of a completed agent job.
pub const KIND_JOB_RESULT: u32 = 43004;
/// A job cancellation was requested.
pub const KIND_JOB_CANCEL: u32 = 43005;
/// An agent job failed with an error.
pub const KIND_JOB_ERROR: u32 = 43006;

/// Relay-signed notification: the target pubkey was added to a channel.
/// Stored globally (channel_id = None) with p-tag = target, h-tag = channel UUID.
pub const KIND_MEMBER_ADDED_NOTIFICATION: u32 = 44100;

/// Relay-signed notification: the target pubkey was removed from a channel.
/// Stored globally (channel_id = None) with p-tag = target, h-tag = channel UUID.
pub const KIND_MEMBER_REMOVED_NOTIFICATION: u32 = 44101;

/// NIP-AM: Agent Turn Metric — durable per-turn token-usage record (agent-authored).
///
/// Regular stored event (append-only, never replaced). The agent publishes one
/// event per completed turn, NIP-44 encrypted to its owner. Tags: exactly one `p`
/// (owner pubkey) and one `agent` (agent pubkey == event pubkey); no `h` tag.
/// Stored globally (channel_id = NULL); owner-scoped reads only (p-gated, NIP-42).
/// See `docs/nips/NIP-AM.md`.
pub const KIND_AGENT_TURN_METRIC: u32 = 44200;

/// NIP-AT: Agent Session Transcript — durable, bounded record of one agent
/// turn's ACP `session/update` items (agent-authored).
///
/// Regular stored event (append-only, never replaced). At every turn end the
/// harness publishes up to 8 parts per recipient, each NIP-44 encrypted to one
/// recipient: the agent's owner and each live owner-delegated gateway. Tags:
/// exactly one `p` (recipient), one root `e` (thread root), one `h` (channel)
/// and one `turn` (`turn_id`, part index, part count); nothing else. Reads are
/// p-gated, including `ids` lookups. Content must be NIP-44 v2 ciphertext,
/// which ingest enforces. See `docs/nips/NIP-AT.md`.
pub const KIND_AGENT_SESSION_TRANSCRIPT: u32 = 44201;

// Forum / social (45000–45999)
// V1 used addressable range (30001–30003) — wrong.
/// A forum post (thread root).
pub const KIND_FORUM_POST: u32 = 45001;
/// NIP-AR complete artifact revision.
pub const KIND_ARTIFACT: u32 = 45010;
/// Relay-authenticated artifact removal.
pub const KIND_ARTIFACT_REMOVAL: u32 = 45011;
/// A vote on a forum post.
pub const KIND_FORUM_VOTE: u32 = 45002;
/// A comment reply on a forum post.
pub const KIND_FORUM_COMMENT: u32 = 45003;

// Workflow engine (46000–46999)
/// Trigger workflow execution.
pub const KIND_WORKFLOW_TRIGGER: u32 = 46020;
/// Grant pending approval.
pub const KIND_APPROVAL_GRANT: u32 = 46030;
/// Deny pending approval.
pub const KIND_APPROVAL_DENY: u32 = 46031;
/// A workflow was triggered by a matching event.
pub const KIND_WORKFLOW_TRIGGERED: u32 = 46001;
/// A workflow step began execution.
pub const KIND_WORKFLOW_STEP_STARTED: u32 = 46002;
/// A workflow step completed successfully.
pub const KIND_WORKFLOW_STEP_COMPLETED: u32 = 46003;
/// A workflow step failed.
pub const KIND_WORKFLOW_STEP_FAILED: u32 = 46004;
/// The entire workflow completed successfully.
pub const KIND_WORKFLOW_COMPLETED: u32 = 46005;
/// The entire workflow failed.
pub const KIND_WORKFLOW_FAILED: u32 = 46006;
/// The workflow was cancelled before completion.
pub const KIND_WORKFLOW_CANCELLED: u32 = 46007;
/// A workflow step is waiting for human approval.
pub const KIND_WORKFLOW_APPROVAL_REQUESTED: u32 = 46010;
/// A pending workflow approval was granted.
pub const KIND_WORKFLOW_APPROVAL_GRANTED: u32 = 46011;
/// A pending workflow approval was denied.
pub const KIND_WORKFLOW_APPROVAL_DENIED: u32 = 46012;

// User groups (47000–47999)

// System / admin custom range (48000–48999)
/// An audit log entry was recorded.
pub const KIND_AUDIT_ENTRY: u32 = 48001;
/// A huddle (audio/video session) was started.
pub const KIND_HUDDLE_STARTED: u32 = 48100;
/// A participant joined a huddle.
pub const KIND_HUDDLE_PARTICIPANT_JOINED: u32 = 48101;
/// A participant left a huddle.
pub const KIND_HUDDLE_PARTICIPANT_LEFT: u32 = 48102;
/// A huddle ended.
pub const KIND_HUDDLE_ENDED: u32 = 48103;
/// Relay-synthesized authoritative liveness for an active huddle session.
pub const KIND_HUDDLE_LIVENESS: u32 = 48104;
/// Huddle channel guidelines/rules document.
pub const KIND_HUDDLE_GUIDELINES: u32 = 48106;

// Media (49000–49999)
/// Internal kind for media upload audit entries. Not a relay event kind.
pub const KIND_MEDIA_UPLOAD: u32 = 49001;

/// NIP-34: Repository announcement (parameterized replaceable, d-tag = repo-id).
pub const KIND_GIT_REPO_ANNOUNCEMENT: u32 = 30617;
/// NIP-34: Repository state — current branch/tag refs (parameterized replaceable, d-tag = repo-id).
pub const KIND_GIT_REPO_STATE: u32 = 30618;
/// NIP-34: Patch (git format-patch output).
pub const KIND_GIT_PATCH: u32 = 1617;
/// NIP-34: Pull request.
pub const KIND_GIT_PULL_REQUEST: u32 = 1618;
/// NIP-34: Pull request update (tip commit change).
pub const KIND_GIT_PR_UPDATE: u32 = 1619;
/// NIP-34: Issue.
pub const KIND_GIT_ISSUE: u32 = 1621;
/// NIP-34: Status — Open.
pub const KIND_GIT_STATUS_OPEN: u32 = 1630;
/// NIP-34: Status — Applied / Merged.
pub const KIND_GIT_STATUS_MERGED: u32 = 1631;
/// NIP-34: Status — Closed.
pub const KIND_GIT_STATUS_CLOSED: u32 = 1632;
/// NIP-34: Status — Draft.
pub const KIND_GIT_STATUS_DRAFT: u32 = 1633;

/// NIP-MP: Multi-repo project — a named grouping of `kind:30617` repository
/// announcements (parameterized replaceable, d=project slug).
///
/// Members are `a` tags holding `30617:<owner-hex>:<repo-d>` coordinates, so one
/// project may span repositories owned by different pubkeys. The signer gains no
/// authority over any member: push policy reads the repository's own
/// announcement, never a project. See `docs/nips/NIP-MP.md`.
pub const KIND_PROJECT: u32 = 30621;

/// Owner-signed command to commit a hosted Paseo request as one relay write.
/// Only the enclosed project and optional channel create event are persisted.
// Keep this outside the ephemeral range, which WebSocket ingress broadcasts
// without calling the stored-event authorization pipeline.
pub const KIND_PASEO_WORKSPACE_APPROVAL: u32 = 40719;

/// Gateway-signed request to act for its owner under a live gateway grant
/// that carries the matching `permission` tag: create a private channel and
/// its workspace, or change one person's channel membership. The relay checks
/// the grant at commit. Only the enclosed create events, or a membership
/// request itself, are persisted. See `docs/hosted-channel-management.md`.
// Outside the ephemeral range for the same reason as the approval above.
pub const KIND_PASEO_DELEGATED_CHANNEL_ACTION: u32 = 40720;

/// All registered kinds in numeric order, including challenge-only kinds.
/// Membership describes registration and does not imply persistence.
pub const ALL_KINDS: &[u32] =
    &collect_matching::<{ KIND_DESCRIPTORS.len() }>(DescriptorFilter::All);

/// Returns `true` if `kind` is in the ephemeral range (20000–29999).
pub const fn is_ephemeral(kind: u32) -> bool {
    kind >= EPHEMERAL_KIND_MIN && kind <= EPHEMERAL_KIND_MAX
}

/// Returns `true` if `kind` is replaceable (NIP-01: kinds 0, 3, 41, 10000–19999).
/// NIP-33 parameterized-replaceable kinds (30000–39999) use a different replacement
/// key (includes `d`-tag) and are handled separately via `replace_parameterized_event`.
pub const fn is_replaceable(kind: u32) -> bool {
    matches!(kind, 0 | 3 | KIND_CHANNEL_METADATA | 10000..=19999)
}

/// Returns `true` if `kind` is in the NIP-33 parameterized replaceable range (30000–39999).
///
/// These events are keyed by `(pubkey, kind, d_tag)` — the latest `created_at` wins.
pub const fn is_parameterized_replaceable(kind: u32) -> bool {
    kind >= PARAM_REPLACEABLE_KIND_MIN && kind <= PARAM_REPLACEABLE_KIND_MAX
}

/// Returns `true` if `kind` is a workflow execution event (46001–46012).
/// These must not trigger workflows (prevents infinite loops).
///
/// This stays a range rather than a [`KIND_DESCRIPTORS`] lookup: 46008 and
/// 46009 are unallocated holes inside the reserved band, and an event of
/// either must keep being treated as workflow output. The registry's
/// [`KindFamily::WorkflowExecution`] entries are pinned to this range by
/// `workflow_execution_family_matches_reserved_range`.
pub const fn is_workflow_execution_kind(kind: u32) -> bool {
    kind >= KIND_WORKFLOW_TRIGGERED && kind <= KIND_WORKFLOW_APPROVAL_DENIED
}

/// Returns `true` if `kind` is a NIP-43 relay membership admin command (9030–9032)
/// or the Buzz workspace-profile admin command (9033).
///
/// Derived from [`KIND_DESCRIPTORS`] (`KindFamily::RelayAdmin`).
pub const fn is_relay_admin_kind(kind: u32) -> bool {
    match descriptor(kind) {
        Some(desc) => matches!(desc.family, KindFamily::RelayAdmin),
        None => false,
    }
}

/// Returns `true` if `kind` is a NIP-IA identity archival request (9035–9036).
///
/// Only the user-signed *request* kinds are matched. The relay-signed delta and
/// snapshot kinds (8002/8003/13535) are emitted by the relay, never ingested as
/// commands, so they are intentionally excluded.
pub const fn is_identity_archive_request_kind(kind: u32) -> bool {
    matches!(kind, KIND_IA_ARCHIVE_REQUEST | KIND_IA_UNARCHIVE_REQUEST)
}

/// Returns `true` if `kind` is a Buzz command kind that requires transactional execution.
///
/// Derived from [`KIND_DESCRIPTORS`] (`KindFamily::Command`).
pub const fn is_command_kind(kind: u32) -> bool {
    match descriptor(kind) {
        Some(desc) => matches!(desc.family, KindFamily::Command),
        None => false,
    }
}

/// NIP-85 relay-signed NIP-FI verified profile (output only).
pub const KIND_VERIFIED_PROFILE: u32 = 30382;

/// Returns `true` if `kind` may only be authored by the relay.
/// Client submission of these kinds must be rejected.
///
/// Derived from [`KIND_DESCRIPTORS`] (`capabilities.relay_only`).
pub const fn is_relay_only_kind(kind: u32) -> bool {
    match descriptor(kind) {
        Some(desc) => desc.capabilities.relay_only,
        None => false,
    }
}

/// Extract the kind from a nostr Event as u32.
/// NIP-01 specifies kind as an unsigned integer; u32 covers the full range.
pub fn event_kind_u32(event: &nostr::Event) -> u32 {
    event.kind.as_u16() as u32
}

/// Extract the kind from a nostr Event as i32 (for Postgres INT columns).
/// Safe: all Buzz kinds fit in i32 (max 65535 < i32::MAX).
pub fn event_kind_i32(event: &nostr::Event) -> i32 {
    event.kind.as_u16() as i32
}

// ---------------------------------------------------------------------------
// Kind registry
//
// `KIND_DESCRIPTORS` is the single source of truth for every per-kind
// capability list in this module. The public slices and predicates above are
// derived from it (at compile time where const-eval allows) or pinned against
// it by the tests at the end of this file, so a capability can only be added
// or removed in one place.
// ---------------------------------------------------------------------------

/// Structural family of a kind: the protocol area it belongs to.
///
/// A family answers "what kind of thing is this", not "who may read it"; read
/// gates live in [`KindCapabilities`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KindFamily {
    /// Ordinary stored event with no more specific family.
    Regular,
    /// NIP-01 replaceable kind (0, 3, 41, 10000–19999).
    Replaceable,
    /// NIP-33 parameterized replaceable kind with no more specific family.
    ParameterizedReplaceable,
    /// Ephemeral kind (20000–29999) with no more specific family.
    Ephemeral,
    /// Channel stream message, a derivative of one, or a channel sidecar.
    Stream,
    /// NIP-29 group management command or group state snapshot.
    Group,
    /// NIP-43 relay membership admin command (see [`is_relay_admin_kind`]).
    RelayAdmin,
    /// Community membership record, request, or notice.
    Membership,
    /// NIP-IA identity archival request or record.
    IdentityArchive,
    /// Report or moderation command.
    Moderation,
    /// Buzz command kind requiring transactional execution (see
    /// [`is_command_kind`]).
    Command,
    /// Workflow execution event (see [`is_workflow_execution_kind`]).
    WorkflowExecution,
    /// Agent job protocol event.
    Job,
    /// Forum post, vote, comment, or artifact.
    Forum,
    /// Huddle lifecycle or reaction event.
    Huddle,
    /// NIP-34 / NIP-MP git collaboration event.
    Git,
    /// Agent identity, memory, session, or telemetry event.
    Agent,
    /// Hosted-Paseo gateway command committed as one relay write.
    Gateway,
    /// Not present in [`KIND_DESCRIPTORS`].
    Unknown,
}

/// How the relay labels a kind in its metrics.
///
/// Metric labels are a published output: dashboards match the exact strings,
/// and an unbounded label explodes cardinality. The registry pins which kinds
/// carry their own number and which fold into the shared bucket, so moving an
/// entry between these variants is a deliberate, reviewable change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricLabel {
    /// The kind's own decimal value is the label.
    Numeric,
    /// Folded into the shared bucket that bounds label cardinality.
    Other,
}

/// Read-gate and storage capabilities of one kind.
///
/// [`KIND_DESCRIPTORS`] is the single source of truth for every field here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KindCapabilities {
    /// Readable only by the event's author — see [`AUTHOR_ONLY_KINDS`].
    pub author_only: bool,
    /// Needs a result-level `#p` gate — see [`RESULT_GATED_KINDS`].
    pub result_gated: bool,
    /// Filter-layer `#p`-bound read access — see [`P_GATED_KINDS`].
    pub p_gated: bool,
    /// Ingest admits only NIP-44 v2 ciphertext content, which is what makes
    /// the search exemption safe — see [`CIPHERTEXT_ONLY_P_GATED_KINDS`].
    pub ciphertext_only: bool,
    /// Author-only unless the event carries `["shared", "true"]` — see
    /// [`SHARED_GATED_KINDS`].
    pub shared_gated: bool,
    /// Only the relay may author it — see [`is_relay_only_kind`].
    pub relay_only: bool,
    /// Stored content is indexed into `search_tsv`. `false` mirrors the
    /// NULL-tsvector `kind IN (…)` list in
    /// `schema/tables/public/events.sql`.
    pub search_indexed: bool,
    /// Covered by the legacy-writer push rollback gate in
    /// `migrations/0059_push_rollback_gate.sql`.
    pub push_gated: bool,
    /// Carries a canonical channel roster snapshot, fenced by
    /// `schema/functions/guard_channel_roster_snapshot.sql`.
    pub roster_snapshot: bool,
}

impl KindCapabilities {
    /// An ordinary kind: no read gate, indexed for search, no SQL fence.
    const PLAIN: Self = Self {
        author_only: false,
        result_gated: false,
        p_gated: false,
        ciphertext_only: false,
        shared_gated: false,
        relay_only: false,
        search_indexed: true,
        push_gated: false,
        roster_snapshot: false,
    };
}

/// One registry entry: everything this module knows about a kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KindDescriptor {
    /// The NIP-01 kind number.
    pub kind: u32,
    /// Stable snake_case name, unique across the registry.
    pub name: &'static str,
    /// Structural family.
    pub family: KindFamily,
    /// Read-gate and storage capabilities.
    pub capabilities: KindCapabilities,
    /// How the relay labels this kind in metrics.
    pub metric_label: MetricLabel,
    /// The earlier kind for the same event type. Both versions stay readable.
    /// Each protocol chooses which kind to write.
    pub supersedes: Option<u32>,
}

impl KindDescriptor {
    /// A plain entry. The builders below name the exceptions, so a reader sees
    /// only what is unusual about a kind.
    const fn new(kind: u32, name: &'static str, family: KindFamily, metric: MetricLabel) -> Self {
        Self {
            kind,
            name,
            family,
            capabilities: KindCapabilities::PLAIN,
            metric_label: metric,
            supersedes: None,
        }
    }

    /// Marks [`KindCapabilities::author_only`].
    const fn author_only(mut self) -> Self {
        self.capabilities.author_only = true;
        self
    }

    /// Marks [`KindCapabilities::result_gated`].
    const fn result_gated(mut self) -> Self {
        self.capabilities.result_gated = true;
        self
    }

    /// Marks [`KindCapabilities::p_gated`].
    const fn p_gated(mut self) -> Self {
        self.capabilities.p_gated = true;
        self
    }

    /// Marks [`KindCapabilities::ciphertext_only`].
    const fn ciphertext_only(mut self) -> Self {
        self.capabilities.ciphertext_only = true;
        self
    }

    /// Marks [`KindCapabilities::shared_gated`].
    const fn shared_gated(mut self) -> Self {
        self.capabilities.shared_gated = true;
        self
    }

    /// Marks [`KindCapabilities::relay_only`].
    const fn relay_only(mut self) -> Self {
        self.capabilities.relay_only = true;
        self
    }

    /// Clears [`KindCapabilities::search_indexed`].
    const fn search_excluded(mut self) -> Self {
        self.capabilities.search_indexed = false;
        self
    }

    /// Marks [`KindCapabilities::push_gated`].
    const fn push_gated(mut self) -> Self {
        self.capabilities.push_gated = true;
        self
    }

    /// Marks [`KindCapabilities::roster_snapshot`].
    const fn roster_snapshot(mut self) -> Self {
        self.capabilities.roster_snapshot = true;
        self
    }

    /// Records [`KindDescriptor::supersedes`].
    const fn supersedes(mut self, kind: u32) -> Self {
        self.supersedes = Some(kind);
        self
    }
}

/// Expands one `KIND => "name", Family, MetricLabel, capability(), …;` line per
/// kind into a [`KindDescriptor`] array. Entries must stay sorted by kind; a
/// compile-time assertion below enforces it for [`descriptor`]'s binary search.
macro_rules! kind_descriptors {
    ($(
        $kind:ident => $name:literal, $family:ident, $metric:ident
        $(, $cap:ident($($arg:expr),*))*;
    )*) => {
        [$(
            KindDescriptor::new($kind, $name, KindFamily::$family, MetricLabel::$metric)
                $(.$cap($($arg),*))*,
        )*]
    };
}

/// The kind registry: one [`KindDescriptor`] per registered kind constant,
/// sorted by `kind`.
///
/// This table is the single source of truth. [`AUTHOR_ONLY_KINDS`],
/// [`RESULT_GATED_KINDS`], [`P_GATED_KINDS`],
/// [`CIPHERTEXT_ONLY_P_GATED_KINDS`] and [`SHARED_GATED_KINDS`] are built from
/// it at compile time; [`is_relay_only_kind`], [`is_command_kind`],
/// [`is_relay_admin_kind`] and [`is_shared_gated_kind`] read it directly. The
/// tests pin the derived sets, the metric labels, and the kinds named by the
/// SQL literal lists in `schema/` and `migrations/`, so SQL that drifts from
/// the registry fails CI.
///
/// [`ALL_KINDS`] includes every descriptor in this table.
pub const KIND_DESCRIPTORS: &[KindDescriptor] = &kind_descriptors! {
    KIND_PROFILE => "profile", Replaceable, Numeric;
    KIND_TEXT_NOTE => "text_note", Regular, Numeric;
    KIND_CONTACT_LIST => "contact_list", Replaceable, Numeric;
    KIND_DELETION => "deletion", Regular, Numeric;
    KIND_REACTION => "reaction", Regular, Numeric;
    KIND_STREAM_MESSAGE => "stream_message", Stream, Numeric, push_gated();
    KIND_CHANNEL_METADATA => "channel_metadata", Replaceable, Other;
    KIND_GIFT_WRAP => "gift_wrap", Regular, Numeric, p_gated(), search_excluded();
    KIND_FILE_METADATA => "file_metadata", Regular, Numeric;
    KIND_GIT_PATCH => "git_patch", Git, Other;
    KIND_GIT_PULL_REQUEST => "git_pull_request", Git, Other;
    KIND_GIT_PR_UPDATE => "git_pr_update", Git, Other;
    KIND_GIT_ISSUE => "git_issue", Git, Other;
    KIND_GIT_STATUS_OPEN => "git_status_open", Git, Other;
    KIND_GIT_STATUS_MERGED => "git_status_merged", Git, Other;
    KIND_GIT_STATUS_CLOSED => "git_status_closed", Git, Other;
    KIND_GIT_STATUS_DRAFT => "git_status_draft", Git, Other;
    KIND_REPORT => "report", Moderation, Other;
    KIND_NIP43_MEMBER_ADDED => "nip43_member_added", Membership, Numeric;
    KIND_NIP43_MEMBER_REMOVED => "nip43_member_removed", Membership, Numeric;
    KIND_IA_ARCHIVED => "ia_archived", IdentityArchive, Numeric;
    KIND_IA_UNARCHIVED => "ia_unarchived", IdentityArchive, Numeric;
    KIND_NIP29_PUT_USER => "nip29_put_user", Group, Numeric;
    KIND_NIP29_REMOVE_USER => "nip29_remove_user", Group, Numeric;
    KIND_NIP29_EDIT_METADATA => "nip29_edit_metadata", Group, Numeric;
    KIND_NIP29_DELETE_EVENT => "nip29_delete_event", Group, Numeric;
    KIND_NIP29_CREATE_GROUP => "nip29_create_group", Group, Numeric;
    KIND_NIP29_DELETE_GROUP => "nip29_delete_group", Group, Numeric;
    KIND_NIP29_CREATE_INVITE => "nip29_create_invite", Group, Numeric;
    KIND_NIP29_JOIN_REQUEST => "nip29_join_request", Group, Numeric;
    KIND_NIP29_LEAVE_REQUEST => "nip29_leave_request", Group, Numeric;
    RELAY_ADMIN_ADD_MEMBER => "relay_admin_add_member", RelayAdmin, Numeric;
    RELAY_ADMIN_REMOVE_MEMBER => "relay_admin_remove_member", RelayAdmin, Numeric;
    RELAY_ADMIN_CHANGE_ROLE => "relay_admin_change_role", RelayAdmin, Numeric;
    RELAY_ADMIN_SET_WORKSPACE_PROFILE => "relay_admin_set_workspace_profile", RelayAdmin, Numeric;
    KIND_IA_ARCHIVE_REQUEST => "ia_archive_request", IdentityArchive, Numeric;
    KIND_IA_UNARCHIVE_REQUEST => "ia_unarchive_request", IdentityArchive, Numeric;
    KIND_MODERATION_BAN => "moderation_ban", Moderation, Other;
    KIND_MODERATION_UNBAN => "moderation_unban", Moderation, Other;
    KIND_MODERATION_TIMEOUT => "moderation_timeout", Moderation, Other;
    KIND_MODERATION_UNTIMEOUT => "moderation_untimeout", Moderation, Other;
    KIND_MODERATION_RESOLVE_REPORT => "moderation_resolve_report", Moderation, Other;
    KIND_MUTE_LIST => "mute_list", Replaceable, Other;
    KIND_PIN_LIST => "pin_list", Replaceable, Other;
    KIND_NIP65_RELAY_LIST_METADATA => "nip65_relay_list_metadata", Replaceable, Other;
    KIND_BOOKMARK_LIST => "bookmark_list", Replaceable, Other;
    KIND_EMOJI_LIST => "emoji_list", Replaceable, Other;
    KIND_AGENT_PROFILE => "agent_profile", Agent, Other;
    KIND_NIP43_MEMBERSHIP_LIST => "nip43_membership_list", Membership, Numeric, relay_only();
    KIND_IA_ARCHIVED_LIST => "ia_archived_list", IdentityArchive, Numeric;
    KIND_PRESENCE_UPDATE => "presence_update", Ephemeral, Numeric;
    KIND_TYPING_INDICATOR => "typing_indicator", Ephemeral, Numeric;
    KIND_AGENT_PRESENCE => "agent_presence", Agent, Numeric;
    KIND_AUTH => "auth", Ephemeral, Numeric;
    KIND_PAIRING => "pairing", Ephemeral, Numeric;
    KIND_AGENT_OBSERVER_FRAME => "agent_observer_frame", Agent, Numeric, p_gated();
    KIND_SANDBOX_SESSION_CONTROL => "sandbox_session_control", Agent, Numeric,
        p_gated(), result_gated();
    KIND_SCOPED_JOB_EVENT => "scoped_job_event", Agent, Numeric, p_gated(), result_gated();
    KIND_BLOSSOM_AUTH => "blossom_auth", Ephemeral, Numeric;
    KIND_NOSTR_IDENTITY_BINDING => "nostr_identity_binding", Ephemeral, Numeric;
    KIND_OPERATOR_LISTENER_REGISTRATION => "operator_listener_registration", Ephemeral, Numeric;
    KIND_HUDDLE_REACTION => "huddle_reaction", Huddle, Numeric;
    KIND_HTTP_AUTH => "http_auth", Ephemeral, Numeric;
    KIND_NIP43_LEAVE_REQUEST => "nip43_leave_request", Membership, Numeric;
    KIND_FOLLOW_SET => "follow_set", ParameterizedReplaceable, Other;
    KIND_BOOKMARK_SET => "bookmark_set", ParameterizedReplaceable, Other;
    KIND_LONG_FORM => "long_form", ParameterizedReplaceable, Numeric;
    KIND_EMOJI_SET => "emoji_set", ParameterizedReplaceable, Other;
    KIND_READ_STATE => "read_state", ParameterizedReplaceable, Other;
    KIND_AGENT_ENGRAM => "agent_engram", Agent, Other;
    KIND_PERSONA => "persona", Agent, Other, shared_gated();
    KIND_TEAM => "team", Agent, Other;
    KIND_MANAGED_AGENT => "managed_agent", Agent, Other;
    KIND_TEAM_CATALOG => "team_catalog", Agent, Other, shared_gated();
    KIND_PRIVATE_MANAGED_AGENT => "private_managed_agent", Agent, Other,
        author_only(), search_excluded();
    KIND_AGENT_CHANNEL_GRANT => "agent_channel_grant", Agent, Other;
    KIND_AGENT_GATEWAY_DELEGATION => "agent_gateway_delegation", Agent, Other;
    KIND_SHARED_MEMORY => "shared_memory", Agent, Other;
    KIND_AGENT_SHARING_CHOICE => "agent_sharing_choice", Agent, Other;
    KIND_DISPATCH_CONTROL => "dispatch_control", Agent, Other;
    KIND_EVENT_REMINDER => "event_reminder", ParameterizedReplaceable, Other,
        author_only(), search_excluded();
    KIND_USER_STATUS => "user_status", ParameterizedReplaceable, Numeric;
    KIND_PUSH_LEASE => "push_lease", ParameterizedReplaceable, Other,
        author_only(), search_excluded();
    KIND_VERIFIED_PROFILE => "verified_profile", ParameterizedReplaceable, Other, relay_only();
    KIND_GIT_REPO_ANNOUNCEMENT => "git_repo_announcement", Git, Other;
    KIND_GIT_REPO_STATE => "git_repo_state", Git, Other;
    KIND_WORKFLOW_DEF => "workflow_def", Command, Other;
    KIND_PROJECT => "project", Git, Other;
    KIND_DM_VISIBILITY => "dm_visibility", Stream, Other,
        p_gated(), result_gated(), relay_only(), search_excluded();
    KIND_TEAM_AGENT_STATUS => "team_agent_status", Agent, Other;
    KIND_INTEGRATION_RECORD => "integration_record", ParameterizedReplaceable, Other;
    KIND_NIP29_GROUP_METADATA => "nip29_group_metadata", Group, Numeric;
    KIND_NIP29_GROUP_ADMINS => "nip29_group_admins", Group, Numeric;
    KIND_NIP29_GROUP_MEMBERS => "nip29_group_members", Group, Numeric, roster_snapshot();
    KIND_NIP29_GROUP_ROLES => "nip29_group_roles", Group, Numeric;
    KIND_THREAD_SUMMARY => "thread_summary", Stream, Other, relay_only();
    KIND_WINDOW_BOUNDS => "window_bounds", Stream, Other, relay_only();
    KIND_THREAD_WINDOW_BOUNDS => "thread_window_bounds", Stream, Other, relay_only();
    KIND_STREAM_MESSAGE_V2 => "stream_message_v2", Stream, Numeric,
        push_gated(), supersedes(KIND_STREAM_MESSAGE);
    KIND_STREAM_MESSAGE_EDIT => "stream_message_edit", Stream, Numeric;
    KIND_STREAM_MESSAGE_PINNED => "stream_message_pinned", Stream, Numeric;
    KIND_STREAM_MESSAGE_BOOKMARKED => "stream_message_bookmarked", Stream, Numeric;
    KIND_STREAM_MESSAGE_SCHEDULED => "stream_message_scheduled", Stream, Numeric;
    KIND_STREAM_REMINDER => "stream_reminder", Stream, Numeric;
    KIND_STREAM_MESSAGE_DIFF => "stream_message_diff", Stream, Numeric;
    KIND_SYSTEM_MESSAGE => "system_message", Stream, Numeric;
    KIND_CANVAS => "canvas", Stream, Numeric;
    KIND_PASEO_WORKSPACE_APPROVAL => "paseo_workspace_approval", Gateway, Other;
    KIND_PASEO_DELEGATED_CHANNEL_ACTION => "paseo_delegated_channel_action", Gateway, Other;
    KIND_CHANNEL_SUMMARY => "channel_summary", Stream, Other, relay_only();
    KIND_PRESENCE_SNAPSHOT => "presence_snapshot", Stream, Other, relay_only();
    KIND_DM_CREATED => "dm_created", Stream, Numeric;
    KIND_DM_OPEN => "dm_open", Command, Numeric;
    KIND_DM_ADD_MEMBER => "dm_add_member", Command, Numeric;
    KIND_DM_HIDE => "dm_hide", Command, Numeric;
    KIND_PRODUCT_FEEDBACK => "product_feedback", Regular, Other;
    KIND_JOB_REQUEST => "job_request", Job, Numeric;
    KIND_JOB_ACCEPTED => "job_accepted", Job, Numeric;
    KIND_JOB_PROGRESS => "job_progress", Job, Numeric;
    KIND_JOB_RESULT => "job_result", Job, Numeric;
    KIND_JOB_CANCEL => "job_cancel", Job, Numeric;
    KIND_JOB_ERROR => "job_error", Job, Numeric;
    KIND_MEMBER_ADDED_NOTIFICATION => "member_added_notification", Membership, Numeric,
        p_gated(), result_gated(), search_excluded();
    KIND_MEMBER_REMOVED_NOTIFICATION => "member_removed_notification", Membership, Numeric,
        p_gated(), result_gated(), search_excluded();
    KIND_AGENT_TURN_METRIC => "agent_turn_metric", Agent, Numeric,
        p_gated(), result_gated(), search_excluded();
    KIND_AGENT_SESSION_TRANSCRIPT => "agent_session_transcript", Agent, Numeric,
        p_gated(), result_gated(), ciphertext_only();
    KIND_FORUM_POST => "forum_post", Forum, Numeric, push_gated();
    KIND_FORUM_VOTE => "forum_vote", Forum, Numeric;
    KIND_FORUM_COMMENT => "forum_comment", Forum, Numeric, push_gated();
    KIND_ARTIFACT => "artifact", Forum, Other;
    KIND_ARTIFACT_REMOVAL => "artifact_removal", Forum, Other, relay_only();
    KIND_WORKFLOW_TRIGGERED => "workflow_triggered", WorkflowExecution, Numeric;
    KIND_WORKFLOW_STEP_STARTED => "workflow_step_started", WorkflowExecution, Numeric;
    KIND_WORKFLOW_STEP_COMPLETED => "workflow_step_completed", WorkflowExecution, Numeric;
    KIND_WORKFLOW_STEP_FAILED => "workflow_step_failed", WorkflowExecution, Numeric;
    KIND_WORKFLOW_COMPLETED => "workflow_completed", WorkflowExecution, Numeric;
    KIND_WORKFLOW_FAILED => "workflow_failed", WorkflowExecution, Numeric;
    KIND_WORKFLOW_CANCELLED => "workflow_cancelled", WorkflowExecution, Numeric;
    KIND_WORKFLOW_APPROVAL_REQUESTED => "workflow_approval_requested", WorkflowExecution, Numeric;
    KIND_WORKFLOW_APPROVAL_GRANTED => "workflow_approval_granted", WorkflowExecution, Numeric;
    KIND_WORKFLOW_APPROVAL_DENIED => "workflow_approval_denied", WorkflowExecution, Numeric;
    KIND_WORKFLOW_TRIGGER => "workflow_trigger", Command, Numeric;
    KIND_APPROVAL_GRANT => "approval_grant", Command, Numeric;
    KIND_APPROVAL_DENY => "approval_deny", Command, Numeric;
    KIND_AUDIT_ENTRY => "audit_entry", Regular, Numeric;
    KIND_HUDDLE_STARTED => "huddle_started", Huddle, Numeric;
    KIND_HUDDLE_PARTICIPANT_JOINED => "huddle_participant_joined", Huddle, Numeric;
    KIND_HUDDLE_PARTICIPANT_LEFT => "huddle_participant_left", Huddle, Numeric;
    KIND_HUDDLE_ENDED => "huddle_ended", Huddle, Numeric;
    KIND_HUDDLE_LIVENESS => "huddle_liveness", Huddle, Numeric;
    KIND_HUDDLE_GUIDELINES => "huddle_guidelines", Huddle, Numeric;
    KIND_MEDIA_UPLOAD => "media_upload", Regular, Numeric;
};

/// Returns the registry entry for `kind`, or `None` if it is not registered.
///
/// Binary search over [`KIND_DESCRIPTORS`], which a compile-time assertion
/// keeps sorted and duplicate-free.
pub const fn descriptor(kind: u32) -> Option<&'static KindDescriptor> {
    let mut low = 0usize;
    let mut high = KIND_DESCRIPTORS.len();
    while low < high {
        let mid = low + (high - low) / 2;
        let probe = KIND_DESCRIPTORS[mid].kind;
        if probe == kind {
            return Some(&KIND_DESCRIPTORS[mid]);
        }
        if probe < kind {
            low = mid + 1;
        } else {
            high = mid;
        }
    }
    None
}

/// Structural family of `kind`.
///
/// A registered kind reports its [`KIND_DESCRIPTORS`] family. An unregistered
/// kind in the ephemeral range reports [`KindFamily::Ephemeral`], because that
/// range is structural rather than a registry fact; anything else reports
/// [`KindFamily::Unknown`].
pub const fn kind_family(kind: u32) -> KindFamily {
    match descriptor(kind) {
        Some(desc) => desc.family,
        // The ephemeral band is structural, so unregistered kinds inside it
        // still report a family rather than falling through to `Unknown`.
        None => {
            if is_ephemeral(kind) {
                KindFamily::Ephemeral
            } else {
                KindFamily::Unknown
            }
        }
    }
}

/// The shared metric bucket every [`MetricLabel::Other`] kind folds into.
///
/// Dashboards match this exact string, so it is pinned here rather than spelled
/// out at each call site.
pub const OTHER_KIND_LABEL: &str = "other";

/// Reserved numeric metric bands.
///
/// A kind inside one of these bands carries its own number as a metric label
/// even when the registry has no entry for it, so a kind allocated in a band
/// before its descriptor lands keeps reporting the same label. The bands bound
/// label cardinality on their own; [`KIND_DESCRIPTORS`] records the per-kind
/// answer, and `descriptor_metric_labels_match_numeric_bands` pins the two
/// together.
const fn in_numeric_metric_band(kind: u32) -> bool {
    matches!(
        kind,
        0..=9
            | 1059
            | 1063
            | 8000..=8003
            | 9000..=9022
            | 9030..=9036
            | 13534..=13535
            | 20000..=29999
            | 30023
            | 30315
            | 39000..=39003
            | 40002..=40100
            | 41001
            | 41010..=41012
            | 43001..=43006
            | 44100..=44101
            | 44200..=44201
            | 45001..=45003
            | 46001..=46012
            | 46020
            | 46030..=46031
            | 48001
            | 48100..=48104
            | 48106
            | 49001
    )
}

/// How the relay labels `kind` in its metrics.
///
/// A registered kind reports its [`KIND_DESCRIPTORS`] label; an unregistered
/// kind falls back to the reserved numeric bands. Callers render
/// [`MetricLabel::Numeric`] as the kind's decimal value and
/// [`MetricLabel::Other`] as [`OTHER_KIND_LABEL`].
pub const fn metric_label(kind: u32) -> MetricLabel {
    match descriptor(kind) {
        Some(desc) => desc.metric_label,
        None => {
            if in_numeric_metric_band(kind) {
                MetricLabel::Numeric
            } else {
                MetricLabel::Other
            }
        }
    }
}

/// Which capability a derived slice selects from [`KIND_DESCRIPTORS`].
#[derive(Clone, Copy)]
enum DescriptorFilter {
    All,
    /// [`KindCapabilities::author_only`].
    AuthorOnly,
    /// [`KindCapabilities::result_gated`].
    ResultGated,
    /// [`KindCapabilities::p_gated`].
    PGated,
    /// `p_gated` and `ciphertext_only` together.
    CiphertextOnlyPGated,
    /// [`KindCapabilities::shared_gated`].
    SharedGated,
}

impl DescriptorFilter {
    const fn matches(self, desc: &KindDescriptor) -> bool {
        match self {
            Self::All => true,
            Self::AuthorOnly => desc.capabilities.author_only,
            Self::ResultGated => desc.capabilities.result_gated,
            Self::PGated => desc.capabilities.p_gated,
            Self::CiphertextOnlyPGated => {
                desc.capabilities.p_gated && desc.capabilities.ciphertext_only
            }
            Self::SharedGated => desc.capabilities.shared_gated,
        }
    }
}

/// Number of registry entries `filter` selects, for sizing the derived array.
const fn count_matching(filter: DescriptorFilter) -> usize {
    let mut count = 0usize;
    let mut i = 0usize;
    while i < KIND_DESCRIPTORS.len() {
        if filter.matches(&KIND_DESCRIPTORS[i]) {
            count += 1;
        }
        i += 1;
    }
    count
}

/// Kinds `filter` selects, in registry order (ascending by kind).
const fn collect_matching<const N: usize>(filter: DescriptorFilter) -> [u32; N] {
    let mut kinds = [0u32; N];
    let mut written = 0usize;
    let mut i = 0usize;
    while i < KIND_DESCRIPTORS.len() {
        if filter.matches(&KIND_DESCRIPTORS[i]) {
            kinds[written] = KIND_DESCRIPTORS[i].kind;
            written += 1;
        }
        i += 1;
    }
    kinds
}

/// `true` when the registry is sorted by kind with no duplicates, which
/// [`descriptor`]'s binary search requires.
const fn descriptors_sorted_and_unique() -> bool {
    let mut i = 1usize;
    while i < KIND_DESCRIPTORS.len() {
        if KIND_DESCRIPTORS[i - 1].kind >= KIND_DESCRIPTORS[i].kind {
            return false;
        }
        i += 1;
    }
    true
}

const _: () = assert!(descriptors_sorted_and_unique());

// Compile-time: new kinds are in the expected ranges.
const _: () = assert!(is_replaceable(KIND_AGENT_PROFILE)); // 10100 ∈ 10000–19999
const _: () = assert!(is_parameterized_replaceable(KIND_PERSONA)); // 30175 ∈ 30000–39999
const _: () = assert!(is_parameterized_replaceable(KIND_TEAM)); // 30176 ∈ 30000–39999
const _: () = assert!(is_parameterized_replaceable(KIND_MANAGED_AGENT)); // 30177 ∈ 30000–39999
const _: () = assert!(is_parameterized_replaceable(KIND_TEAM_CATALOG)); // 30178 ∈ 30000–39999
const _: () = assert!(is_parameterized_replaceable(KIND_PRIVATE_MANAGED_AGENT)); // 30179 ∈ 30000–39999
const _: () = assert!(is_parameterized_replaceable(KIND_AGENT_GATEWAY_DELEGATION)); // 30181 ∈ 30000–39999
const _: () = assert!(is_parameterized_replaceable(KIND_SHARED_MEMORY)); // 30182 ∈ 30000–39999
const _: () = assert!(KIND_SHARED_MEMORY <= u16::MAX as u32);
const _: () = assert!(is_parameterized_replaceable(KIND_AGENT_SHARING_CHOICE)); // 30183
const _: () = assert!(is_parameterized_replaceable(KIND_WORKFLOW_DEF)); // 30620 ∈ 30000–39999
const _: () = assert!(is_parameterized_replaceable(KIND_EVENT_REMINDER)); // 30300 ∈ 30000–39999
const _: () = assert!(is_parameterized_replaceable(KIND_DM_VISIBILITY)); // 30622 ∈ 30000–39999
const _: () = assert!(!is_ephemeral(KIND_PASEO_WORKSPACE_APPROVAL));
const _: () = assert!(!is_ephemeral(KIND_PASEO_DELEGATED_CHANNEL_ACTION));
const _: () = assert!(is_parameterized_replaceable(KIND_PROJECT)); // 30621 ∈ 30000–39999
const _: () = assert!(is_parameterized_replaceable(KIND_INTEGRATION_RECORD)); // 30624 ∈ 30000–39999
const _: () = assert!(is_parameterized_replaceable(KIND_THREAD_SUMMARY)); // 39005 ∈ 30000–39999
const _: () = assert!(is_parameterized_replaceable(KIND_WINDOW_BOUNDS)); // 39006 ∈ 30000–39999

// Compile-time: NIP-34 parameterized replaceable kinds are in the correct range.
const _: () = assert!(
    KIND_GIT_REPO_ANNOUNCEMENT >= PARAM_REPLACEABLE_KIND_MIN
        && KIND_GIT_REPO_ANNOUNCEMENT <= PARAM_REPLACEABLE_KIND_MAX
);
const _: () = assert!(
    KIND_GIT_REPO_STATE >= PARAM_REPLACEABLE_KIND_MIN
        && KIND_GIT_REPO_STATE <= PARAM_REPLACEABLE_KIND_MAX
);

// Compile-time: all Buzz kind constants fit in nostr's u16-backed Kind.
const _: () = assert!(KIND_AUTH <= u16::MAX as u32);
const _: () = assert!(KIND_CANVAS <= u16::MAX as u32);
const _: () = assert!(KIND_HUDDLE_GUIDELINES <= u16::MAX as u32);
const _: () = assert!(EPHEMERAL_KIND_MIN < EPHEMERAL_KIND_MAX);
const _: () = assert!(is_ephemeral(KIND_SANDBOX_SESSION_CONTROL));
const _: () = assert!(is_ephemeral(KIND_SCOPED_JOB_EVENT));
// Compile-time: KIND_AGENT_TURN_METRIC is a regular stored kind (not ephemeral, not replaceable).
const _: () = assert!(!is_ephemeral(KIND_AGENT_TURN_METRIC));
const _: () = assert!(!is_replaceable(KIND_AGENT_TURN_METRIC));
const _: () = assert!(!is_parameterized_replaceable(KIND_AGENT_TURN_METRIC));
const _: () = assert!(KIND_AGENT_TURN_METRIC <= u16::MAX as u32);
// Compile-time: KIND_AGENT_SESSION_TRANSCRIPT is a regular stored kind.
const _: () = assert!(!is_ephemeral(KIND_AGENT_SESSION_TRANSCRIPT));
const _: () = assert!(!is_replaceable(KIND_AGENT_SESSION_TRANSCRIPT));
const _: () = assert!(!is_parameterized_replaceable(KIND_AGENT_SESSION_TRANSCRIPT));
const _: () = assert!(KIND_AGENT_SESSION_TRANSCRIPT <= u16::MAX as u32);
// Moderation kinds fit u16 and are neither replaceable nor ephemeral:
// 1984 is a regular event (persisted to the queue, never fanned out);
// 9040–9044 are direct commands (executed, never stored).
const _: () = assert!(KIND_REPORT <= u16::MAX as u32);
const _: () = assert!(KIND_MODERATION_RESOLVE_REPORT <= u16::MAX as u32);
const _: () = assert!(!is_ephemeral(KIND_REPORT));
const _: () = assert!(is_moderation_command_kind(KIND_MODERATION_BAN));
const _: () = assert!(is_moderation_command_kind(KIND_MODERATION_RESOLVE_REPORT));
const _: () = assert!(!is_moderation_command_kind(KIND_REPORT));

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_duplicate_kind_values() {
        let mut seen = std::collections::HashSet::new();
        for &k in ALL_KINDS {
            assert!(seen.insert(k), "duplicate kind value: {k}");
        }
    }

    #[test]
    fn agent_session_transcript_is_recipient_gated_and_ciphertext_only() {
        assert_eq!(KIND_AGENT_SESSION_TRANSCRIPT, 44201);
        assert!(P_GATED_KINDS.contains(&KIND_AGENT_SESSION_TRANSCRIPT));
        assert!(RESULT_GATED_KINDS.contains(&KIND_AGENT_SESSION_TRANSCRIPT));
        assert!(ALL_KINDS.contains(&KIND_AGENT_SESSION_TRANSCRIPT));
        // The search exemption only covers stored p-gated kinds.
        for &kind in CIPHERTEXT_ONLY_P_GATED_KINDS {
            assert!(P_GATED_KINDS.contains(&kind), "kind {kind}");
            assert!(!is_ephemeral(kind), "kind {kind}");
        }
    }

    #[test]
    fn scoped_job_event_is_recipient_gated_and_ephemeral() {
        assert_eq!(KIND_SCOPED_JOB_EVENT, 24211);
        assert!(is_ephemeral(KIND_SCOPED_JOB_EVENT));
        assert!(P_GATED_KINDS.contains(&KIND_SCOPED_JOB_EVENT));
        assert!(RESULT_GATED_KINDS.contains(&KIND_SCOPED_JOB_EVENT));
        assert!(ALL_KINDS.contains(&KIND_SCOPED_JOB_EVENT));
    }

    #[test]
    fn nip43_membership_snapshot_is_relay_only() {
        assert!(is_relay_only_kind(KIND_NIP43_MEMBERSHIP_LIST));
        assert!(!is_relay_only_kind(KIND_NIP43_LEAVE_REQUEST));
    }

    #[test]
    fn thread_window_bounds_is_relay_only() {
        assert_eq!(KIND_THREAD_WINDOW_BOUNDS, 39007);
        assert!(is_relay_only_kind(KIND_THREAD_WINDOW_BOUNDS));
    }

    #[test]
    fn parameterized_replaceable_range() {
        assert!(!is_parameterized_replaceable(29999));
        assert!(is_parameterized_replaceable(30000));
        assert!(is_parameterized_replaceable(30023)); // NIP-23 long-form
        assert!(is_parameterized_replaceable(39000)); // NIP-29 group metadata
        assert!(is_parameterized_replaceable(39999));
        assert!(!is_parameterized_replaceable(40000));
    }

    #[test]
    fn replaceable_and_parameterized_are_disjoint() {
        for kind in 0..=65535u32 {
            assert!(
                !(is_replaceable(kind) && is_parameterized_replaceable(kind)),
                "kind {kind} is both replaceable and parameterized replaceable"
            );
        }
    }

    // ── event_is_shared / is_unshared_gated_event ────────────────────────

    fn make_event_of_kind(kind: u32, tags: &[&[&str]]) -> nostr::Event {
        use nostr::{EventBuilder, Keys, Kind, Tag};
        let keys = Keys::generate();
        let tag_vec: Vec<Tag> = tags
            .iter()
            .map(|parts| Tag::parse(parts.iter().copied()).unwrap())
            .collect();
        EventBuilder::new(Kind::Custom(kind as u16), "")
            .tags(tag_vec)
            .sign_with_keys(&keys)
            .unwrap()
    }

    #[test]
    fn deletion_privacy_follows_its_k_tag() {
        for &kind in AUTHOR_ONLY_KINDS {
            let k = kind.to_string();
            assert!(is_author_only_event_kind(&make_event_of_kind(kind, &[])));
            assert!(is_author_only_event_kind(&make_event_of_kind(
                KIND_DELETION,
                &[&["e", &"ab".repeat(32)], &["k", &k]]
            )));
            assert!(is_author_only_event_kind(&make_event_of_kind(
                KIND_DELETION,
                &[&["k", "1"], &["k", &k]]
            )));
        }
        for tags in [
            &[][..],
            &[&["k", "1"][..]][..],
            &[&["k", "not-a-kind"][..]][..],
            // Non-canonical spellings are not markers; SQL matches text.
            &[&["k", "030300"][..]][..],
            &[&["k", "+30300"][..]][..],
            &[&["k", " 30300"][..]][..],
        ] {
            assert!(!is_author_only_event_kind(&make_event_of_kind(
                KIND_DELETION,
                tags
            )));
        }
        // A `k` tag classifies only deletions.
        assert!(!is_author_only_event_kind(&make_event_of_kind(
            1,
            &[&["k", &KIND_EVENT_REMINDER.to_string()]]
        )));
    }

    fn make_persona_event(tags: &[&[&str]]) -> nostr::Event {
        make_event_of_kind(KIND_PERSONA, tags)
    }

    #[test]
    fn event_is_shared_true_tag() {
        let ev = make_persona_event(&[&["d", "my-agent"], &["shared", "true"]]);
        assert!(event_is_shared(&ev));
    }

    #[test]
    fn event_is_shared_no_tag() {
        let ev = make_persona_event(&[&["d", "my-agent"]]);
        assert!(!event_is_shared(&ev));
    }

    #[test]
    fn event_is_shared_wrong_value() {
        let ev = make_persona_event(&[&["d", "my-agent"], &["shared", "false"]]);
        assert!(!event_is_shared(&ev));
    }

    #[test]
    fn event_is_shared_duplicate_shared_tags() {
        // Two ["shared","true"] tags → ambiguous; not considered shared.
        let ev =
            make_persona_event(&[&["d", "my-agent"], &["shared", "true"], &["shared", "true"]]);
        assert!(!event_is_shared(&ev));
    }

    #[test]
    fn event_is_shared_three_element_tag_not_shared() {
        // ["shared","true","extra"] — three elements — must NOT be treated as shared.
        // The helper fails closed on any non-exact shape independently of ingest guarantees.
        let ev = make_persona_event(&[&["d", "my-agent"], &["shared", "true", "extra"]]);
        assert!(!event_is_shared(&ev));
    }

    #[test]
    fn event_is_shared_one_element_tag_not_shared() {
        // ["shared"] — only one element — not shared (fails the == 2 check).
        let ev = make_persona_event(&[&["d", "my-agent"], &["shared"]]);
        assert!(!event_is_shared(&ev));
    }

    #[test]
    fn is_unshared_gated_event_author_always_allowed() {
        // Even without a shared tag the event author should not be blocked.
        use nostr::{EventBuilder, Keys, Kind, Tag};
        let keys = Keys::generate();
        let ev = EventBuilder::new(Kind::Custom(KIND_PERSONA as u16), "")
            .tags(vec![Tag::parse(["d", "my-agent"]).unwrap()])
            .sign_with_keys(&keys)
            .unwrap();
        let author_bytes = keys.public_key().to_bytes();
        assert!(!is_unshared_gated_event(&ev, &author_bytes));
    }

    #[test]
    fn is_unshared_gated_event_foreign_no_tag() {
        let ev = make_persona_event(&[&["d", "my-agent"]]);
        let foreign = [0u8; 32];
        assert!(is_unshared_gated_event(&ev, &foreign));
    }

    #[test]
    fn is_unshared_gated_event_foreign_shared_tag() {
        let ev = make_persona_event(&[&["d", "my-agent"], &["shared", "true"]]);
        let foreign = [0u8; 32];
        assert!(!is_unshared_gated_event(&ev, &foreign));
    }

    #[test]
    fn is_unshared_gated_event_ungated_kind_passthrough() {
        use nostr::{EventBuilder, Keys, Kind};
        let keys = Keys::generate();
        let ev = EventBuilder::new(Kind::Custom(KIND_TEAM as u16), "")
            .sign_with_keys(&keys)
            .unwrap();
        let foreign = [0u8; 32];
        // Kinds outside SHARED_GATED_KINDS are never blocked by this gate.
        assert!(!is_unshared_gated_event(&ev, &foreign));
    }

    #[test]
    fn is_unshared_gated_event_team_catalog_foreign_no_tag() {
        // The gate must cover 30178 identically to 30175 — an unshared team
        // catalog projection is author-only.
        let ev = make_event_of_kind(KIND_TEAM_CATALOG, &[&["d", "team-1"]]);
        let foreign = [0u8; 32];
        assert!(is_unshared_gated_event(&ev, &foreign));
    }

    #[test]
    fn is_unshared_gated_event_team_catalog_foreign_shared_tag() {
        let ev = make_event_of_kind(KIND_TEAM_CATALOG, &[&["d", "team-1"], &["shared", "true"]]);
        let foreign = [0u8; 32];
        assert!(!is_unshared_gated_event(&ev, &foreign));
    }

    #[test]
    fn is_unshared_gated_event_team_catalog_author_always_allowed() {
        use nostr::{EventBuilder, Keys, Kind, Tag};
        let keys = Keys::generate();
        let ev = EventBuilder::new(Kind::Custom(KIND_TEAM_CATALOG as u16), "")
            .tags(vec![Tag::parse(["d", "team-1"]).unwrap()])
            .sign_with_keys(&keys)
            .unwrap();
        let author_bytes = keys.public_key().to_bytes();
        assert!(!is_unshared_gated_event(&ev, &author_bytes));
    }

    #[test]
    fn is_unshared_gated_event_team_catalog_malformed_shared_tag_fails_closed() {
        // A three-element `shared` tag can never be stored (ingest rejects it),
        // but the read gate must independently treat it as NOT shared.
        let ev = make_event_of_kind(
            KIND_TEAM_CATALOG,
            &[&["d", "team-1"], &["shared", "true", "extra"]],
        );
        let foreign = [0u8; 32];
        assert!(is_unshared_gated_event(&ev, &foreign));
    }

    #[test]
    fn shared_gated_kinds_membership() {
        assert!(is_shared_gated_kind(KIND_PERSONA));
        assert!(is_shared_gated_kind(KIND_TEAM_CATALOG));
        // 30176 has owner-private semantics, not catalog opt-in semantics: its
        // writers never emit `shared`, so gating it here would hide every team
        // from its own delegated readers.
        assert!(!is_shared_gated_kind(KIND_TEAM));
        assert!(!is_shared_gated_kind(KIND_MANAGED_AGENT));
    }

    #[test]
    fn agent_sharing_choice_kind_is_distinct_and_plain() {
        assert_eq!(KIND_AGENT_SHARING_CHOICE, 30183);
        assert_ne!(KIND_AGENT_SHARING_CHOICE, KIND_SHARED_MEMORY);
        assert!(ALL_KINDS.contains(&KIND_AGENT_SHARING_CHOICE));
        assert!(is_parameterized_replaceable(KIND_AGENT_SHARING_CHOICE));
        assert!(!is_shared_gated_kind(KIND_AGENT_SHARING_CHOICE));
        assert!(!P_GATED_KINDS.contains(&KIND_AGENT_SHARING_CHOICE));
    }

    #[test]
    fn k_tag_kinds_canonical_decimal_edge_cases() {
        let ev = make_event_of_kind(
            KIND_DELETION,
            &[
                &["k", "0"],
                &["k", "9", "extra"],
                &["k", "30300"],
                &["k", "4294967295"],
                &["k", ""],
                &["k", "00"],
                &["k", "01"],
                &["k", "030300"],
                &["k", "+1"],
                &["k", "-1"],
                &["k", " 1"],
                &["k", "1 "],
                &["k", "4294967296"],
                &["k", "not-a-kind"],
                &["k"],
                &["p", "30300"],
            ],
        );
        let kinds: Vec<u32> = k_tag_kinds(&ev).collect();
        assert_eq!(kinds, vec![0, 9, 30300, u32::MAX]);
    }

    #[test]
    fn shared_memory_kind_classification() {
        assert_eq!(KIND_SHARED_MEMORY, 30182);
        assert!(ALL_KINDS.contains(&KIND_SHARED_MEMORY));
        assert!(is_parameterized_replaceable(KIND_SHARED_MEMORY));
        assert!(!is_replaceable(KIND_SHARED_MEMORY));
        assert!(!is_ephemeral(KIND_SHARED_MEMORY));
        assert!(!is_relay_only_kind(KIND_SHARED_MEMORY));
        assert!(!AUTHOR_ONLY_KINDS.contains(&KIND_SHARED_MEMORY));
        assert!(!P_GATED_KINDS.contains(&KIND_SHARED_MEMORY));
        assert!(!RESULT_GATED_KINDS.contains(&KIND_SHARED_MEMORY));
        assert!(!is_shared_gated_kind(KIND_SHARED_MEMORY));
    }

    /// `schema/tables/public/events.sql`.
    const EVENTS_TABLE_SQL: &str = include_str!("../../../schema/tables/public/events.sql");
    /// `migrations/0059_push_rollback_gate.sql`.
    const PUSH_GATE_SQL: &str = include_str!("../../../migrations/0059_push_rollback_gate.sql");
    /// `schema/functions/guard_channel_roster_snapshot.sql`.
    const ROSTER_GUARD_SQL: &str =
        include_str!("../../../schema/functions/guard_channel_roster_snapshot.sql");

    /// Kinds listed in the first `… (<int>, <int>, …)` after `marker`, sorted.
    ///
    /// A missing marker is a hard failure, not an empty list: a renamed SQL
    /// clause must break the drift tests rather than silently pass them.
    fn sql_kind_list(sql: &str, marker: &str) -> Vec<u32> {
        let after_marker = sql.split_once(marker);
        let (_, rest) = after_marker.unwrap_or_else(|| panic!("SQL marker not found: {marker}"));
        let closed = rest.split_once(')');
        let (list, _) = closed.unwrap_or_else(|| panic!("unterminated list after: {marker}"));
        let mut kinds: Vec<u32> = Vec::new();
        for item in list.split(',') {
            let parsed = item.trim().parse::<u32>();
            kinds.push(parsed.unwrap_or_else(|err| panic!("non-numeric kind {item:?}: {err}")));
        }
        kinds.sort_unstable();
        kinds
    }

    /// Registry kinds whose capability `select` reports `true`, sorted.
    fn registry_kinds(select: fn(&KindCapabilities) -> bool) -> Vec<u32> {
        let mut kinds: Vec<u32> = KIND_DESCRIPTORS
            .iter()
            .filter(|desc| select(&desc.capabilities))
            .map(|desc| desc.kind)
            .collect();
        kinds.sort_unstable();
        kinds
    }

    fn sorted(kinds: &[u32]) -> Vec<u32> {
        let mut ascending = kinds.to_vec();
        ascending.sort_unstable();
        ascending
    }

    #[test]
    fn registry_is_sorted_unique_and_named_once() {
        let mut names = std::collections::HashSet::new();
        for pair in KIND_DESCRIPTORS.windows(2) {
            assert!(
                pair[0].kind < pair[1].kind,
                "registry out of order at {pair:?}"
            );
        }
        for desc in KIND_DESCRIPTORS {
            assert!(
                names.insert(desc.name),
                "duplicate descriptor name: {}",
                desc.name
            );
            assert_eq!(
                descriptor(desc.kind),
                Some(desc),
                "lookup missed {}",
                desc.kind
            );
        }
        assert_eq!(descriptor(u32::MAX), None);
    }

    #[test]
    fn registry_and_all_kinds_agree() {
        assert_eq!(ALL_KINDS.len(), KIND_DESCRIPTORS.len());
        for (&kind, desc) in ALL_KINDS.iter().zip(KIND_DESCRIPTORS) {
            assert_eq!(kind, desc.kind);
            assert_eq!(descriptor(kind), Some(desc));
        }
        for kind in [
            KIND_AUTH,
            KIND_NOSTR_IDENTITY_BINDING,
            KIND_PUSH_LEASE,
            KIND_VERIFIED_PROFILE,
        ] {
            assert!(ALL_KINDS.contains(&kind));
        }
    }

    /// The published capability slices are what gates read, so they are pinned
    /// to literal kind numbers here rather than re-derived from the registry.
    #[test]
    fn capability_slices_match_pinned_kind_sets() {
        assert_eq!(sorted(AUTHOR_ONLY_KINDS), vec![30179, 30300, 30350]);
        assert_eq!(
            sorted(RESULT_GATED_KINDS),
            vec![24210, 24211, 30622, 44100, 44101, 44200, 44201]
        );
        assert_eq!(
            sorted(P_GATED_KINDS),
            vec![1059, 24200, 24210, 24211, 30622, 44100, 44101, 44200, 44201]
        );
        assert_eq!(sorted(CIPHERTEXT_ONLY_P_GATED_KINDS), vec![44201]);
        assert_eq!(sorted(SHARED_GATED_KINDS), vec![30175, 30178]);
        assert_eq!(
            registry_kinds(|caps| caps.relay_only),
            vec![13534, 30382, 30622, 39005, 39006, 39007, 40901, 40902, 45011]
        );
    }

    /// Every slice is exactly the registry filter it documents, so a capability
    /// added to the table cannot leave a published slice behind.
    #[test]
    fn capability_slices_equal_their_registry_filter() {
        assert_eq!(sorted(AUTHOR_ONLY_KINDS), registry_kinds(|c| c.author_only));
        assert_eq!(
            sorted(RESULT_GATED_KINDS),
            registry_kinds(|c| c.result_gated)
        );
        assert_eq!(sorted(P_GATED_KINDS), registry_kinds(|c| c.p_gated));
        assert_eq!(
            sorted(CIPHERTEXT_ONLY_P_GATED_KINDS),
            registry_kinds(|c| c.p_gated && c.ciphertext_only)
        );
        assert_eq!(
            sorted(SHARED_GATED_KINDS),
            registry_kinds(|c| c.shared_gated)
        );
        for desc in KIND_DESCRIPTORS {
            assert_eq!(
                is_relay_only_kind(desc.kind),
                desc.capabilities.relay_only,
                "relay-only predicate disagrees for {}",
                desc.kind
            );
            assert_eq!(
                is_shared_gated_kind(desc.kind),
                desc.capabilities.shared_gated,
                "shared-gated predicate disagrees for {}",
                desc.kind
            );
        }
    }

    #[test]
    fn family_predicates_match_the_registry() {
        let family_kinds = |family: KindFamily| {
            KIND_DESCRIPTORS
                .iter()
                .filter(|desc| desc.family == family)
                .map(|desc| desc.kind)
                .collect::<Vec<u32>>()
        };
        assert_eq!(
            family_kinds(KindFamily::RelayAdmin),
            vec![9030, 9031, 9032, 9033]
        );
        assert_eq!(
            family_kinds(KindFamily::Command),
            vec![30620, 41010, 41011, 41012, 46020, 46030, 46031]
        );
        for desc in KIND_DESCRIPTORS {
            assert_eq!(
                is_relay_admin_kind(desc.kind),
                desc.family == KindFamily::RelayAdmin,
                "relay-admin predicate disagrees for {}",
                desc.kind
            );
            assert_eq!(
                is_command_kind(desc.kind),
                desc.family == KindFamily::Command,
                "command predicate disagrees for {}",
                desc.kind
            );
            assert_eq!(kind_family(desc.kind), desc.family);
        }
        assert_eq!(kind_family(24999), KindFamily::Ephemeral);
        assert_eq!(kind_family(u32::MAX), KindFamily::Unknown);
    }

    /// `is_workflow_execution_kind` stays a range because 46008 and 46009 are
    /// unallocated holes the gate must still cover. Every registered workflow
    /// execution kind has to sit inside it, and nothing outside it may claim
    /// the family.
    #[test]
    fn workflow_execution_family_matches_reserved_range() {
        for desc in KIND_DESCRIPTORS {
            assert_eq!(
                desc.family == KindFamily::WorkflowExecution,
                is_workflow_execution_kind(desc.kind),
                "workflow execution range disagrees for {}",
                desc.kind
            );
        }
        assert!(
            is_workflow_execution_kind(46008),
            "reserved hole must stay covered"
        );
        assert!(descriptor(46008).is_none(), "46008 is still unallocated");
        assert!(!is_workflow_execution_kind(KIND_WORKFLOW_TRIGGER));
    }

    #[test]
    fn stream_message_v2_supersedes_v1() {
        let v2 = descriptor(KIND_STREAM_MESSAGE_V2).expect("v2 descriptor");
        assert_eq!(v2.supersedes, Some(KIND_STREAM_MESSAGE));
        let v1 = descriptor(KIND_STREAM_MESSAGE).expect("v1 descriptor");
        assert_eq!(v1.supersedes, None);
        assert_eq!(v1.family, v2.family);
        let superseded: Vec<u32> = KIND_DESCRIPTORS
            .iter()
            .filter_map(|desc| desc.supersedes)
            .collect();
        assert_eq!(superseded, vec![KIND_STREAM_MESSAGE]);
        for kind in superseded {
            assert!(
                descriptor(kind).is_some(),
                "superseded {kind} must stay registered"
            );
        }
    }

    /// Metric labels are published output: the registry must reproduce the
    /// reserved numeric bands exactly, for every kind the relay can see.
    #[test]
    fn descriptor_metric_labels_match_numeric_bands() {
        for desc in KIND_DESCRIPTORS {
            let expected = if in_numeric_metric_band(desc.kind) {
                MetricLabel::Numeric
            } else {
                MetricLabel::Other
            };
            assert_eq!(
                desc.metric_label, expected,
                "metric label for {}",
                desc.kind
            );
        }
        assert_eq!(metric_label(25000), MetricLabel::Numeric);
        assert_eq!(metric_label(KIND_PERSONA), MetricLabel::Other);
        assert_eq!(metric_label(u32::MAX), MetricLabel::Other);
        assert_eq!(OTHER_KIND_LABEL, "other");
    }

    /// `search_tsv` skips exactly the kinds the registry marks unindexed.
    #[test]
    fn search_tsv_exclusions_match_registry() {
        assert_eq!(
            sql_kind_list(EVENTS_TABLE_SQL, "CASE WHEN kind IN ("),
            registry_kinds(|caps| !caps.search_indexed)
        );
    }

    /// The legacy-writer push rollback gate covers exactly the push-gated kinds.
    #[test]
    fn push_rollback_gate_matches_registry() {
        assert_eq!(
            sql_kind_list(PUSH_GATE_SQL, "IF NEW.kind IN ("),
            registry_kinds(|caps| caps.push_gated)
        );
    }

    /// The roster snapshot trigger fences exactly one registry kind.
    #[test]
    fn roster_snapshot_guard_matches_registry() {
        let marked = ROSTER_GUARD_SQL.split_once("IF NEW.kind <> ");
        let (_, rest) = marked.expect("roster guard marker");
        let (value, _) = rest.split_once(' ').expect("roster guard kind");
        let guarded: u32 = value.parse().expect("roster guard kind is numeric");
        assert_eq!(registry_kinds(|caps| caps.roster_snapshot), vec![guarded]);
        assert_eq!(guarded, KIND_NIP29_GROUP_MEMBERS);
    }

    /// A renamed SQL clause has to fail the drift tests, not pass them with an
    /// empty list.
    #[test]
    #[should_panic(expected = "SQL marker not found")]
    fn sql_kind_list_fails_loudly_on_a_renamed_clause() {
        sql_kind_list("SELECT 1", "kind IN (");
    }
}
