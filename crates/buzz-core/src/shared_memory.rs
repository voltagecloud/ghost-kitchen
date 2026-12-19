//! NIP-SM Shared Agent Memory — pure parsing, validation, and reconciliation primitives.
//!
//! See `docs/nips/NIP-SM.md` for the spec. This module is I/O-free: it does not
//! talk to relays, databases, or filesystems. Callers (such as `buzz-relay`
//! ingest or agent harnesses) supply events and storage lookups.
//!
//! Private per-agent memory remains encrypted in [`crate::engram`] (NIP-AE,
//! `kind:30174`). This module handles ACL-scoped shared/multiplayer memory in
//! `kind:30182` ([`KIND_SHARED_MEMORY`]).

use std::collections::HashSet;
use std::fmt;

use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::kind::KIND_SHARED_MEMORY;

/// Current wire schema version for [`SharedMemoryBody`].
pub const SHARED_MEMORY_VERSION: u32 = 1;

/// Maximum slug length in bytes (shared with NIP-AE).
pub const SLUG_MAX_LEN: usize = 255;

/// Maximum serialized JSON body size in bytes.
pub const SHARED_MEMORY_MAX_BYTES: usize = 65_535;

/// Maximum title length in bytes.
pub const TITLE_MAX_BYTES: usize = 200;

/// Maximum entry ID length in bytes.
pub const ENTRY_ID_MAX_BYTES: usize = 128;

/// Maximum entry text length in bytes.
pub const ENTRY_TEXT_MAX_BYTES: usize = 8_192;

/// Maximum `applies_to` context string length in bytes.
pub const APPLIES_TO_MAX_BYTES: usize = 128;

/// Maximum number of entries in one shared memory document.
pub const MAX_ENTRIES: usize = 256;

/// Maximum number of cited sources per memory entry.
pub const MAX_SOURCES_PER_ENTRY: usize = 32;

const SKILL_PREFIX: &str = "skill/";
const PERSON_SKILL_PREFIX: &str = "person-skill/";
const PROFILE_PREFIX: &str = "profile/";
const D_TAG_WS_PREFIX: &str = "ws:";
const D_TAG_CH_PREFIX: &str = "ch:";

/// Errors from NIP-SM shared memory operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SharedMemoryError {
    /// Slug failed the NIP-SM slug grammar.
    #[error("invalid shared-memory slug: {0}")]
    InvalidSlug(String),
    /// Scope tag or source scope constraint failed.
    #[error("invalid shared-memory scope: {0}")]
    InvalidScope(String),
    /// Body JSON parsing or field validation failed.
    #[error("invalid shared-memory body: {0}")]
    InvalidBody(String),
    /// Event envelope (kind or tags) failed NIP-SM rules.
    #[error("invalid shared-memory envelope: {0}")]
    InvalidEnvelope(String),
    /// Serialized JSON body exceeds [`SHARED_MEMORY_MAX_BYTES`].
    #[error("shared-memory body exceeds {SHARED_MEMORY_MAX_BYTES}-byte limit ({0} bytes)")]
    BodyTooLarge(usize),
    /// Requested entry ID was not found in the document.
    #[error("shared-memory entry not found: {0}")]
    EntryNotFound(String),
    /// Event signing failed.
    #[error("sign failed: {0}")]
    Sign(String),
}

/// Parsed NIP-SM slug identifying a shared memory document.
///
/// Three namespaces are supported:
/// - `skill/<slug>` — shared task skills
/// - `person-skill/<64-hex-pubkey>/<slug>` — person-specific task skills
/// - `profile/<64-hex-pubkey>` — person profiles
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SharedMemorySlug {
    /// `skill/<slug>` — shared task skill.
    Skill {
        /// Segmented lowercase sub-slug.
        slug: String,
    },
    /// `person-skill/<64-hex-pubkey>/<slug>` — person-specific task skill.
    PersonSkill {
        /// Target person's 64 lowercase hex pubkey.
        pubkey: String,
        /// Segmented lowercase sub-slug.
        slug: String,
    },
    /// `profile/<64-hex-pubkey>` — person profile.
    Profile {
        /// Target person's 64 lowercase hex pubkey.
        pubkey: String,
    },
}

impl SharedMemorySlug {
    /// Parse and validate a NIP-SM slug string.
    pub fn parse(raw: &str) -> Result<Self, SharedMemoryError> {
        if raw.len() > SLUG_MAX_LEN {
            return Err(SharedMemoryError::InvalidSlug(format!(
                "length {} exceeds {}",
                raw.len(),
                SLUG_MAX_LEN
            )));
        }

        if let Some(rest) = raw.strip_prefix(SKILL_PREFIX) {
            validate_sub_slug(rest)?;
            return Ok(Self::Skill {
                slug: rest.to_string(),
            });
        }

        if let Some(rest) = raw.strip_prefix(PERSON_SKILL_PREFIX) {
            let Some((pubkey, sub_slug)) = rest.split_once('/') else {
                return Err(SharedMemoryError::InvalidSlug(
                    "person-skill slug must be `person-skill/<64-hex-pubkey>/<slug>`".into(),
                ));
            };
            if !is_lower_hex_64(pubkey) {
                return Err(SharedMemoryError::InvalidSlug(
                    "person-skill pubkey must be 64 lowercase hex chars".into(),
                ));
            }
            validate_sub_slug(sub_slug)?;
            return Ok(Self::PersonSkill {
                pubkey: pubkey.to_string(),
                slug: sub_slug.to_string(),
            });
        }

        if let Some(pubkey) = raw.strip_prefix(PROFILE_PREFIX) {
            if !is_lower_hex_64(pubkey) {
                return Err(SharedMemoryError::InvalidSlug(
                    "profile pubkey must be 64 lowercase hex chars".into(),
                ));
            }
            return Ok(Self::Profile {
                pubkey: pubkey.to_string(),
            });
        }

        Err(SharedMemoryError::InvalidSlug(format!(
            "expected `skill/…`, `person-skill/<pubkey>/…`, or `profile/<pubkey>`, got {raw:?}"
        )))
    }

    /// Return the target person's 64-hex pubkey for `person-skill` and `profile`
    /// slugs, or `None` for `skill` slugs.
    pub fn target_pubkey(&self) -> Option<&str> {
        match self {
            Self::Skill { .. } => None,
            Self::PersonSkill { pubkey, .. } | Self::Profile { pubkey } => Some(pubkey.as_str()),
        }
    }
}

impl fmt::Display for SharedMemorySlug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Skill { slug } => write!(f, "{SKILL_PREFIX}{slug}"),
            Self::PersonSkill { pubkey, slug } => {
                write!(f, "{PERSON_SKILL_PREFIX}{pubkey}/{slug}")
            }
            Self::Profile { pubkey } => write!(f, "{PROFILE_PREFIX}{pubkey}"),
        }
    }
}

/// Validate a NIP-SM slug and return its parsed representation.
pub fn validate_slug(raw: &str) -> Result<SharedMemorySlug, SharedMemoryError> {
    SharedMemorySlug::parse(raw)
}

fn validate_sub_slug(sub_slug: &str) -> Result<(), SharedMemoryError> {
    if sub_slug.is_empty() {
        return Err(SharedMemoryError::InvalidSlug("empty sub-slug".into()));
    }
    for (i, segment) in sub_slug.split('/').enumerate() {
        validate_segment(segment).map_err(|why| {
            SharedMemoryError::InvalidSlug(format!("segment {} ({segment:?}): {why}", i + 1))
        })?;
    }
    Ok(())
}

fn validate_segment(s: &str) -> Result<(), &'static str> {
    if s.is_empty() {
        return Err("empty");
    }
    if s.len() > 64 {
        return Err("longer than 64 bytes");
    }
    let bytes = s.as_bytes();
    if !is_lower_alnum(bytes[0]) {
        return Err("first byte must be [a-z0-9]");
    }
    for &b in &bytes[1..] {
        if !(is_lower_alnum(b) || b == b'_' || b == b'-') {
            return Err("only [a-z0-9_-] allowed after the first byte");
        }
    }
    Ok(())
}

const fn is_lower_alnum(b: u8) -> bool {
    matches!(b, b'a'..=b'z' | b'0'..=b'9')
}

/// Returns `true` if `s` is exactly 64 lowercase ASCII hexadecimal characters.
pub fn is_lower_hex_64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// ACL visibility scope of a shared memory document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MemoryScope {
    /// Readable by any authenticated community member (`["scope", "workspace"]`, no `h` tag).
    Workspace,
    /// Membership-gated to one channel (`["scope", "channel"]` + `["h", "<channel-uuid>"]`).
    Channel {
        /// Canonical UUID of the channel governing access.
        channel_id: Uuid,
    },
}

impl MemoryScope {
    /// Wire value of the Nostr `scope` tag (`"workspace"` or `"channel"`).
    pub const fn as_tag_value(&self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::Channel { .. } => "channel",
        }
    }

    /// Channel UUID when channel-scoped, or `None` for workspace scope.
    pub const fn channel_id(&self) -> Option<Uuid> {
        match self {
            Self::Workspace => None,
            Self::Channel { channel_id } => Some(*channel_id),
        }
    }

    /// Derive the scope-bound NIP-33 `d` tag for `slug`:
    /// - Workspace scope: `ws:<slug>`
    /// - Channel scope: `ch:<channel-uuid>:<slug>`
    ///
    /// Binding scope into `d` guarantees workspace and per-channel heads for
    /// the same logical slug occupy disjoint NIP-33 coordinates and cannot
    /// supersede one another.
    pub fn d_tag(&self, slug: &SharedMemorySlug) -> String {
        match self {
            Self::Workspace => format!("{D_TAG_WS_PREFIX}{slug}"),
            Self::Channel { channel_id } => format!("{D_TAG_CH_PREFIX}{channel_id}:{slug}"),
        }
    }
}

/// Parse a scope-bound NIP-SM `d` tag (`ws:<slug>` or `ch:<channel-uuid>:<slug>`)
/// into its [`MemoryScope`] and [`SharedMemorySlug`].
pub fn parse_d_tag(d: &str) -> Result<(MemoryScope, SharedMemorySlug), SharedMemoryError> {
    if let Some(slug_raw) = d.strip_prefix(D_TAG_WS_PREFIX) {
        let slug = SharedMemorySlug::parse(slug_raw)?;
        return Ok((MemoryScope::Workspace, slug));
    }
    if let Some(rest) = d.strip_prefix(D_TAG_CH_PREFIX) {
        let Some((ch_str, slug_raw)) = rest.split_once(':') else {
            return Err(SharedMemoryError::InvalidEnvelope(
                "channel-scoped `d` tag must be `ch:<channel-uuid>:<slug>`".into(),
            ));
        };
        let channel_id = ch_str.parse::<Uuid>().map_err(|_| {
            SharedMemoryError::InvalidEnvelope(
                "channel-scoped `d` tag has invalid channel UUID".into(),
            )
        })?;
        if ch_str != channel_id.to_string() {
            return Err(SharedMemoryError::InvalidEnvelope(
                "channel-scoped `d` tag UUID must be canonical lowercase hyphenated".into(),
            ));
        }
        let slug = SharedMemorySlug::parse(slug_raw)?;
        return Ok((MemoryScope::Channel { channel_id }, slug));
    }
    Err(SharedMemoryError::InvalidEnvelope(
        "`d` tag must start with `ws:` or `ch:<channel-uuid>:`".into(),
    ))
}

/// How directly a memory entry was established.
///
/// Ordered from lowest to highest explicitness:
/// `Inferred < Observed < Stated < Instructed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Explicitness {
    /// Tentative conclusion inferred indirectly from context.
    Inferred,
    /// Directly observed behavior or outcome.
    Observed,
    /// Directly stated fact or preference by a participant.
    Stated,
    /// Explicit instruction or standing directive.
    Instructed,
}

impl Explicitness {
    /// Precedence tier for conflict resolution:
    /// - `Instructed` (tier 2) beats every lower tier regardless of timestamp.
    /// - `Stated` (tier 1) beats `Observed` and `Inferred` regardless of timestamp.
    /// - `Observed` and `Inferred` share tier 0 and compare primarily by recency.
    const fn precedence_tier(self) -> u8 {
        match self {
            Self::Instructed => 2,
            Self::Stated => 1,
            Self::Observed | Self::Inferred => 0,
        }
    }

    /// Returns `true` if a conflicting entry with `(self, self_ts)` supersedes
    /// an entry with `(other, other_ts)`.
    ///
    /// Precedence rules (NIP-SM §Explicitness Precedence):
    /// - `Instructed` wins any conflict against lower levels regardless of
    ///   timestamp; two `Instructed` entries compare by `self_ts > other_ts`.
    /// - `Stated` beats `Observed` and `Inferred` regardless of timestamp; two
    ///   `Stated` entries compare by `self_ts > other_ts`.
    /// - `Observed` and `Inferred` compare by recency (`self_ts > other_ts`),
    ///   breaking exact same-second ties in favor of `Observed`.
    ///
    /// This relation is strictly asymmetric: if `a.supersedes(b, ta, tb)` is
    /// `true`, `b.supersedes(a, tb, ta)` is always `false`.
    pub fn supersedes(&self, other: &Self, self_ts: u64, other_ts: u64) -> bool {
        let my_tier = self.precedence_tier();
        let other_tier = other.precedence_tier();
        if my_tier != other_tier {
            return my_tier > other_tier;
        }
        if self_ts != other_ts {
            return self_ts > other_ts;
        }
        *self > *other
    }
}

/// Provenance citation linking a memory entry to a Nostr event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRef {
    /// 64 lowercase hex ID of the cited source event.
    pub event_id: String,
    /// 64 lowercase hex pubkey of the source event's author.
    pub author: String,
    /// Optional channel UUID where the source event was posted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<Uuid>,
}

impl SourceRef {
    /// Validate syntactic field shapes (`event_id` and `author` lowercase 64-hex).
    ///
    /// Channel visibility and DM isolation require relay-side channel lookup
    /// (channel-scoped memories may cite either their own channel or an open,
    /// listed, non-DM, non-system community channel).
    pub fn validate(&self) -> Result<(), SharedMemoryError> {
        if !is_lower_hex_64(&self.event_id) {
            return Err(SharedMemoryError::InvalidBody(
                "source `event_id` must be 64 lowercase hex chars".into(),
            ));
        }
        if !is_lower_hex_64(&self.author) {
            return Err(SharedMemoryError::InvalidBody(
                "source `author` must be 64 lowercase hex chars".into(),
            ));
        }
        Ok(())
    }
}

/// One structured fact, preference, or instruction inside a [`SharedMemoryBody`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryEntry {
    /// Stable identifier unique within its parent document.
    pub id: String,
    /// Human- and agent-readable memory statement.
    pub text: String,
    /// Explicitness level governing conflict resolution.
    pub explicitness: Explicitness,
    /// Non-empty provenance citations supporting this entry.
    pub sources: Vec<SourceRef>,
    /// Optional team/context scope enabling scoped coexistence instead of LWW overwrite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applies_to: Option<String>,
    /// Count of repeated corrections/reinforcements applied to this entry.
    #[serde(default)]
    pub repeat_count: u32,
    /// Unix timestamp (seconds) of the last update to this entry.
    pub updated_at: u64,
}

/// Upper bound on `MemoryEntry::repeat_count` to prevent tie-break gaming.
pub const MAX_REPEAT_COUNT: u32 = 10_000;

/// Maximum forward clock skew (seconds) allowed between `entry.updated_at` and
/// the signed outer event's `created_at` to prevent future-dated TTL/LWW pinning.
pub const MAX_ENTRY_UPDATED_AT_SKEW_SECS: u64 = 60;

impl MemoryEntry {
    /// Validate entry fields and source reference shapes.
    pub fn validate(&self) -> Result<(), SharedMemoryError> {
        if self.id.is_empty() || self.id.len() > ENTRY_ID_MAX_BYTES {
            return Err(SharedMemoryError::InvalidBody(format!(
                "entry `id` must be 1..={ENTRY_ID_MAX_BYTES} bytes"
            )));
        }
        if self.repeat_count > MAX_REPEAT_COUNT {
            return Err(SharedMemoryError::InvalidBody(format!(
                "entry `repeat_count` {} exceeds maximum {MAX_REPEAT_COUNT}",
                self.repeat_count
            )));
        }
        if self.id.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(SharedMemoryError::InvalidBody(
                "entry `id` must not contain control characters or whitespace".into(),
            ));
        }
        if self.text.trim().is_empty() || self.text.len() > ENTRY_TEXT_MAX_BYTES {
            return Err(SharedMemoryError::InvalidBody(format!(
                "entry `text` must be non-empty and at most {ENTRY_TEXT_MAX_BYTES} bytes"
            )));
        }
        if self.sources.is_empty() {
            return Err(SharedMemoryError::InvalidBody(format!(
                "entry {:?} must cite at least one source",
                self.id
            )));
        }
        if self.sources.len() > MAX_SOURCES_PER_ENTRY {
            return Err(SharedMemoryError::InvalidBody(format!(
                "entry {:?} exceeds {MAX_SOURCES_PER_ENTRY} sources",
                self.id
            )));
        }
        let mut seen_source_ids = HashSet::with_capacity(self.sources.len());
        for src in &self.sources {
            src.validate()?;
            if !seen_source_ids.insert(src.event_id.as_str()) {
                return Err(SharedMemoryError::InvalidBody(format!(
                    "entry {:?} cites duplicate source event_id {}",
                    self.id, src.event_id
                )));
            }
        }
        if let Some(ref ctx) = self.applies_to {
            if ctx.trim().is_empty() || ctx.len() > APPLIES_TO_MAX_BYTES {
                return Err(SharedMemoryError::InvalidBody(format!(
                    "entry `applies_to` must be non-empty and at most {APPLIES_TO_MAX_BYTES} bytes"
                )));
            }
        }
        Ok(())
    }

    /// Returns `true` if two entries have distinct `applies_to` scopes and
    /// should coexist rather than overwrite each other.
    pub fn coexists_with(&self, other: &Self) -> bool {
        self.applies_to.as_deref().map(str::trim) != other.applies_to.as_deref().map(str::trim)
    }

    /// Returns `true` if `self` conflicts with `other` (same `applies_to`
    /// scope) and supersedes it under [`Explicitness::supersedes`].
    pub fn supersedes(&self, other: &Self) -> bool {
        !self.coexists_with(other)
            && self
                .explicitness
                .supersedes(&other.explicitness, self.updated_at, other.updated_at)
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Structured JSON body carried in the `content` of a NIP-SM `kind:30182` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedMemoryBody {
    /// Schema version (must equal [`SHARED_MEMORY_VERSION`]).
    pub version: u32,
    /// Document slug (must match the event's `d` tag).
    pub slug: String,
    /// Human-readable title (non-empty for live records; may be empty for tombstones).
    #[serde(default)]
    pub title: String,
    /// ACL scope (must match the event's `scope` and optional `h` tag).
    pub scope: MemoryScope,
    /// Active memory entries (must be empty when `tombstone == true`).
    #[serde(default)]
    pub entries: Vec<MemoryEntry>,
    /// When `true`, marks this slug as withdrawn/absent.
    #[serde(default, skip_serializing_if = "is_false")]
    pub tombstone: bool,
}

impl SharedMemoryBody {
    /// Construct a new live v1 [`SharedMemoryBody`].
    pub fn new(
        slug: impl Into<String>,
        title: impl Into<String>,
        scope: MemoryScope,
        entries: Vec<MemoryEntry>,
    ) -> Self {
        Self {
            version: SHARED_MEMORY_VERSION,
            slug: slug.into(),
            title: title.into(),
            scope,
            entries,
            tombstone: false,
        }
    }

    /// Construct a v1 tombstone [`SharedMemoryBody`] withdrawing `slug`.
    pub fn tombstone(slug: impl Into<String>, scope: MemoryScope) -> Self {
        Self {
            version: SHARED_MEMORY_VERSION,
            slug: slug.into(),
            title: String::new(),
            scope,
            entries: Vec::new(),
            tombstone: true,
        }
    }

    /// Returns `true` if this body is a tombstone.
    pub const fn is_tombstone(&self) -> bool {
        self.tombstone
    }

    /// Validate schema version, slug, title, entries, uniqueness, and source scopes.
    pub fn validate(&self) -> Result<SharedMemorySlug, SharedMemoryError> {
        if self.version != SHARED_MEMORY_VERSION {
            return Err(SharedMemoryError::InvalidBody(format!(
                "unsupported version {} (expected {SHARED_MEMORY_VERSION})",
                self.version
            )));
        }
        let parsed_slug = SharedMemorySlug::parse(&self.slug)?;

        if self.tombstone {
            if !self.entries.is_empty() {
                return Err(SharedMemoryError::InvalidBody(
                    "tombstone body must not contain entries".into(),
                ));
            }
            if self.title.len() > TITLE_MAX_BYTES {
                return Err(SharedMemoryError::InvalidBody(format!(
                    "`title` exceeds {TITLE_MAX_BYTES} bytes"
                )));
            }
            return Ok(parsed_slug);
        }

        if self.title.trim().is_empty() || self.title.len() > TITLE_MAX_BYTES {
            return Err(SharedMemoryError::InvalidBody(format!(
                "`title` must be non-empty and at most {TITLE_MAX_BYTES} bytes"
            )));
        }
        if self.entries.len() > MAX_ENTRIES {
            return Err(SharedMemoryError::InvalidBody(format!(
                "document exceeds {MAX_ENTRIES} entries"
            )));
        }
        let mut seen_ids = HashSet::with_capacity(self.entries.len());
        for entry in &self.entries {
            entry.validate()?;
            if !seen_ids.insert(entry.id.as_str()) {
                return Err(SharedMemoryError::InvalidBody(format!(
                    "duplicate entry id {:?}",
                    entry.id
                )));
            }
        }
        Ok(parsed_slug)
    }

    /// Validate and serialize to compact JSON, enforcing [`SHARED_MEMORY_MAX_BYTES`].
    pub fn to_json_string(&self) -> Result<String, SharedMemoryError> {
        self.validate()?;
        let json = serde_json::to_string(self)
            .map_err(|e| SharedMemoryError::InvalidBody(format!("serialize failed: {e}")))?;
        if json.len() > SHARED_MEMORY_MAX_BYTES {
            return Err(SharedMemoryError::BodyTooLarge(json.len()));
        }
        Ok(json)
    }

    /// Parse and validate a [`SharedMemoryBody`] from UTF-8 JSON bytes.
    ///
    /// Rejects payloads exceeding [`SHARED_MEMORY_MAX_BYTES`] and rejects
    /// duplicate object member names at any nesting depth.
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, SharedMemoryError> {
        if bytes.len() > SHARED_MEMORY_MAX_BYTES {
            return Err(SharedMemoryError::BodyTooLarge(bytes.len()));
        }
        let value = parse_strict_json(bytes)?;
        if !value.is_object() {
            return Err(SharedMemoryError::InvalidBody(
                "top-level JSON value must be an object".into(),
            ));
        }
        let body: Self = serde_json::from_value(value)
            .map_err(|e| SharedMemoryError::InvalidBody(format!("schema mismatch: {e}")))?;
        body.validate()?;
        Ok(body)
    }

    /// Return all unique cited source event IDs in first-occurrence order.
    pub fn cited_event_ids(&self) -> Vec<&str> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for entry in &self.entries {
            for src in &entry.sources {
                if seen.insert(src.event_id.as_str()) {
                    out.push(src.event_id.as_str());
                }
            }
        }
        out
    }
}

/// A validated NIP-SM `kind:30182` event's parsed slug and body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSharedMemory {
    /// Validated logical slug from `body.slug` and the scope-bound `d` tag.
    pub slug: SharedMemorySlug,
    /// Validated structured body.
    pub body: SharedMemoryBody,
}

impl ParsedSharedMemory {
    /// Return the scope-bound NIP-33 `d` tag (`ws:<slug>` or `ch:<channel-uuid>:<slug>`).
    pub fn d_tag(&self) -> String {
        self.body.scope.d_tag(&self.slug)
    }
}

/// Build and sign a NIP-SM `kind:30182` event for `body`.
///
/// Emits canonical tags:
/// - `["d", "ws:<slug>" | "ch:<channel-uuid>:<slug>"]`
/// - `["scope", "workspace" | "channel"]`
/// - `["h", "<channel-uuid>"]` when channel-scoped
/// - `["p", "<target-pubkey>"]` when slug is `person-skill/*` or `profile/*`
/// - Deduplicated `["e", "<source-event-id>"]` tags for all cited sources
pub fn build_shared_memory_event(
    author_keys: &Keys,
    body: &SharedMemoryBody,
    created_at: u64,
) -> Result<Event, SharedMemoryError> {
    let slug = body.validate()?;
    let content = body.to_json_string()?;
    let d_tag = body.scope.d_tag(&slug);

    let mut tags = vec![
        Tag::parse(["d", d_tag.as_str()])
            .map_err(|e| SharedMemoryError::InvalidEnvelope(e.to_string()))?,
        Tag::parse(["scope", body.scope.as_tag_value()])
            .map_err(|e| SharedMemoryError::InvalidEnvelope(e.to_string()))?,
    ];

    if let MemoryScope::Channel { channel_id } = body.scope {
        let ch = channel_id.to_string();
        tags.push(
            Tag::parse(["h", ch.as_str()])
                .map_err(|e| SharedMemoryError::InvalidEnvelope(e.to_string()))?,
        );
    }

    if let Some(target_pk) = slug.target_pubkey() {
        tags.push(
            Tag::parse(["p", target_pk])
                .map_err(|e| SharedMemoryError::InvalidEnvelope(e.to_string()))?,
        );
    }

    for ev_id in body.cited_event_ids() {
        tags.push(
            Tag::parse(["e", ev_id])
                .map_err(|e| SharedMemoryError::InvalidEnvelope(e.to_string()))?,
        );
    }

    EventBuilder::new(Kind::Custom(KIND_SHARED_MEMORY as u16), content)
        .tags(tags)
        .custom_created_at(Timestamp::from(created_at))
        .sign_with_keys(author_keys)
        .map_err(|e| SharedMemoryError::Sign(e.to_string()))
}

/// Validate a NIP-SM `kind:30182` event's envelope, tags, and JSON body.
///
/// Caller is responsible for verifying the NIP-01 signature beforehand.
pub fn parse_and_validate_event(event: &Event) -> Result<ParsedSharedMemory, SharedMemoryError> {
    if event.kind.as_u16() as u32 != KIND_SHARED_MEMORY {
        return Err(SharedMemoryError::InvalidEnvelope(format!(
            "wrong kind: {} (expected {KIND_SHARED_MEMORY})",
            event.kind.as_u16()
        )));
    }

    let body = SharedMemoryBody::from_json_bytes(event.content.as_bytes())?;
    let slug = SharedMemorySlug::parse(&body.slug)?;

    let mut d_tags: Vec<&[String]> = Vec::new();
    let mut scope_tags: Vec<&[String]> = Vec::new();
    let mut h_tags: Vec<&[String]> = Vec::new();
    let mut p_tags: Vec<&[String]> = Vec::new();
    let mut e_tags: Vec<&[String]> = Vec::new();

    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        let Some(name) = parts.first().map(String::as_str) else {
            continue;
        };
        match name {
            "d" => d_tags.push(parts),
            "scope" => scope_tags.push(parts),
            "h" => h_tags.push(parts),
            "p" => p_tags.push(parts),
            "e" => e_tags.push(parts),
            _ => {}
        }
    }

    // 1. Exactly one `d` tag equal to the scope-bound coordinate (`ws:<slug>` or `ch:<uuid>:<slug>`).
    if d_tags.len() != 1 {
        return Err(SharedMemoryError::InvalidEnvelope(format!(
            "must have exactly one `d` tag (got {})",
            d_tags.len()
        )));
    }
    let expected_d = body.scope.d_tag(&slug);
    if d_tags[0].len() != 2 || d_tags[0][1] != expected_d {
        return Err(SharedMemoryError::InvalidEnvelope(format!(
            "`d` tag must be [\"d\", {expected_d:?}] matching body scope and slug"
        )));
    }

    // 2. Exactly one `scope` tag matching body.scope.
    if scope_tags.len() != 1 {
        return Err(SharedMemoryError::InvalidScope(format!(
            "must have exactly one `scope` tag (got {})",
            scope_tags.len()
        )));
    }
    if scope_tags[0].len() != 2 || scope_tags[0][1] != body.scope.as_tag_value() {
        return Err(SharedMemoryError::InvalidScope(format!(
            "`scope` tag must be [\"scope\", {:?}] matching body.scope",
            body.scope.as_tag_value()
        )));
    }

    // 3. `h` tag present iff Channel scope, matching canonical lowercase UUID.
    match body.scope {
        MemoryScope::Workspace => {
            if !h_tags.is_empty() {
                return Err(SharedMemoryError::InvalidScope(
                    "workspace-scoped memory must not carry an `h` tag".into(),
                ));
            }
        }
        MemoryScope::Channel { channel_id } => {
            if h_tags.len() != 1 {
                return Err(SharedMemoryError::InvalidScope(format!(
                    "channel-scoped memory must have exactly one `h` tag (got {})",
                    h_tags.len()
                )));
            }
            let expected_h = channel_id.to_string();
            if h_tags[0].len() != 2 || h_tags[0][1] != expected_h {
                return Err(SharedMemoryError::InvalidScope(
                    "`h` tag must be [\"h\", <canonical-lowercase-uuid>] matching body.scope.channel_id".into(),
                ));
            }
        }
    }

    // 4. `p` tag required iff slug targets a person (`person-skill/*` or `profile/*`).
    match slug.target_pubkey() {
        Some(target_pk) => {
            if p_tags.len() != 1 {
                return Err(SharedMemoryError::InvalidEnvelope(format!(
                    "person-targeted slug must have exactly one `p` tag (got {})",
                    p_tags.len()
                )));
            }
            if p_tags[0].len() != 2 || p_tags[0][1] != target_pk {
                return Err(SharedMemoryError::InvalidEnvelope(
                    "`p` tag must match target 64-lowercase-hex pubkey in slug".into(),
                ));
            }
        }
        None => {
            if !p_tags.is_empty() {
                return Err(SharedMemoryError::InvalidEnvelope(
                    "`skill/*` slug must not carry a `p` tag".into(),
                ));
            }
        }
    }

    // 5. `e` tags must be valid, unique, and a subset of cited `sources[*].event_id`.
    let cited: HashSet<&str> = body.cited_event_ids().into_iter().collect();
    let mut seen_e = HashSet::with_capacity(e_tags.len());
    for parts in e_tags {
        if parts.len() < 2 || !is_lower_hex_64(&parts[1]) {
            return Err(SharedMemoryError::InvalidEnvelope(
                "`e` tag value must be 64 lowercase hex chars".into(),
            ));
        }
        let eid = parts[1].as_str();
        if !seen_e.insert(eid) {
            return Err(SharedMemoryError::InvalidEnvelope(format!(
                "duplicate `e` tag: {eid}"
            )));
        }
        if !cited.contains(eid) {
            return Err(SharedMemoryError::InvalidEnvelope(format!(
                "`e` tag {eid} is not cited in body.entries[*].sources"
            )));
        }
    }

    // 6. Bound entry.updated_at against the signed outer event's created_at so
    //    unprivileged writers cannot pin entries permanently with u64::MAX.
    let max_updated_at = event
        .created_at
        .as_secs()
        .saturating_add(MAX_ENTRY_UPDATED_AT_SKEW_SECS);
    for entry in &body.entries {
        if entry.updated_at > max_updated_at {
            return Err(SharedMemoryError::InvalidBody(format!(
                "entry {:?} `updated_at` ({}) exceeds event `created_at` + {MAX_ENTRY_UPDATED_AT_SKEW_SECS}s",
                entry.id, entry.updated_at
            )));
        }
    }

    Ok(ParsedSharedMemory { slug, body })
}

/// Pick the authoritative head from a set of valid events targeting the same
/// `(pubkey, d)` — greatest `created_at`, ties broken by lowest event `id` per
/// NIP-01 / NIP-33.
pub fn select_head<I>(events: I) -> Option<Event>
where
    I: IntoIterator<Item = Event>,
{
    events.into_iter().reduce(|a, b| {
        let a_ts = a.created_at.as_secs();
        let b_ts = b.created_at.as_secs();
        if b_ts > a_ts {
            return b;
        }
        if a_ts > b_ts {
            return a;
        }
        if b.id.to_hex() < a.id.to_hex() {
            b
        } else {
            a
        }
    })
}

/// Compute `created_at` for a replacement write: `max(now, prior_head + 1)`.
pub fn monotonic_created_at(now: u64, prior_head: Option<u64>) -> u64 {
    match prior_head {
        Some(t) => now.max(t.saturating_add(1)),
        None => now,
    }
}

/// Outcome of cascading source withdrawal via [`withdraw_source`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WithdrawalResult {
    /// Updated body with `withdrawn_event_id` removed from every entry and any
    /// source-less entries dropped.
    pub body: SharedMemoryBody,
    /// IDs of entries dropped because they had no remaining sources.
    pub withdrawn_entry_ids: Vec<String>,
    /// IDs of entries that retained at least one surviving source.
    pub surviving_entry_ids: Vec<String>,
}

/// Cascade withdrawal of a deleted or invalidated source event across `body`.
///
/// Removes every [`SourceRef`] whose `event_id` matches `withdrawn_event_id`
/// (case-insensitively). Entries left with zero remaining sources are removed
/// and recorded in [`WithdrawalResult::withdrawn_entry_ids`]; entries that
/// still cite at least one other source survive and are recorded in
/// [`WithdrawalResult::surviving_entry_ids`].
pub fn withdraw_source(body: &SharedMemoryBody, withdrawn_event_id: &str) -> WithdrawalResult {
    let mut updated = body.clone();
    if updated.tombstone {
        return WithdrawalResult {
            body: updated,
            withdrawn_entry_ids: Vec::new(),
            surviving_entry_ids: Vec::new(),
        };
    }

    let mut surviving = Vec::with_capacity(updated.entries.len());
    let mut withdrawn_entry_ids = Vec::new();
    let mut surviving_entry_ids = Vec::new();

    for mut entry in updated.entries {
        entry
            .sources
            .retain(|src| !src.event_id.eq_ignore_ascii_case(withdrawn_event_id));
        if entry.sources.is_empty() {
            withdrawn_entry_ids.push(entry.id);
        } else {
            surviving_entry_ids.push(entry.id.clone());
            surviving.push(entry);
        }
    }

    updated.entries = surviving;
    WithdrawalResult {
        body: updated,
        withdrawn_entry_ids,
        surviving_entry_ids,
    }
}

/// Apply the NIP-SM repeat-correction rewrite rule to an existing entry.
///
/// Updates the matching entry **in place** (never duplicating it): replaces
/// `text`, increments `repeat_count`, updates `updated_at`, and appends
/// `source` if its `event_id` is not already cited on the entry.
pub fn record_repeat_correction<'a>(
    body: &'a mut SharedMemoryBody,
    entry_id: &str,
    new_text: impl Into<String>,
    source: SourceRef,
    now: u64,
) -> Result<&'a MemoryEntry, SharedMemoryError> {
    if body.tombstone {
        return Err(SharedMemoryError::InvalidBody(
            "cannot record repeat correction on a tombstoned memory".into(),
        ));
    }
    source.validate()?;
    let new_text = new_text.into();
    if new_text.trim().is_empty() || new_text.len() > ENTRY_TEXT_MAX_BYTES {
        return Err(SharedMemoryError::InvalidBody(format!(
            "entry `text` must be non-empty and at most {ENTRY_TEXT_MAX_BYTES} bytes"
        )));
    }

    let entry = body
        .entries
        .iter_mut()
        .find(|e| e.id == entry_id)
        .ok_or_else(|| SharedMemoryError::EntryNotFound(entry_id.to_string()))?;

    let already_cited = entry.sources.iter().any(|s| s.event_id == source.event_id);
    if !already_cited && entry.sources.len() >= MAX_SOURCES_PER_ENTRY {
        return Err(SharedMemoryError::InvalidBody(format!(
            "entry {:?} already has {MAX_SOURCES_PER_ENTRY} sources",
            entry.id
        )));
    }

    entry.text = new_text;
    entry.repeat_count = entry.repeat_count.saturating_add(1);
    entry.updated_at = now;
    if !already_cited {
        entry.sources.push(source);
    }

    Ok(entry)
}

/// Strict JSON parser rejecting duplicate object member names at any depth.
fn parse_strict_json(bytes: &[u8]) -> Result<serde_json::Value, SharedMemoryError> {
    use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
    use serde_json::Value;

    struct StrictValue;

    impl<'de> DeserializeSeed<'de> for StrictValue {
        type Value = Value;
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
            d.deserialize_any(StrictValue)
        }
    }

    impl<'de> Visitor<'de> for StrictValue {
        type Value = Value;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("any valid JSON value (objects must have unique keys)")
        }

        fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
            Ok(Value::Bool(v))
        }
        fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
            Ok(Value::Number(v.into()))
        }
        fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
            Ok(Value::Number(v.into()))
        }
        fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Value, E> {
            serde_json::Number::from_f64(v)
                .map(Value::Number)
                .ok_or_else(|| E::custom("non-finite float"))
        }
        fn visit_str<E>(self, v: &str) -> Result<Value, E> {
            Ok(Value::String(v.to_owned()))
        }
        fn visit_string<E>(self, v: String) -> Result<Value, E> {
            Ok(Value::String(v))
        }
        fn visit_unit<E>(self) -> Result<Value, E> {
            Ok(Value::Null)
        }
        fn visit_none<E>(self) -> Result<Value, E> {
            Ok(Value::Null)
        }
        fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
            d.deserialize_any(StrictValue)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
            let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0));
            while let Some(v) = seq.next_element_seed(StrictValue)? {
                out.push(v);
            }
            Ok(Value::Array(out))
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
            use serde::de::Error;
            let mut seen: HashSet<String> = HashSet::new();
            let mut out = serde_json::Map::new();
            while let Some(k) = map.next_key::<String>()? {
                if !seen.insert(k.clone()) {
                    return Err(A::Error::custom(format!(
                        "duplicate object member name: {k}"
                    )));
                }
                let v = map.next_value_seed(StrictValue)?;
                out.insert(k, v);
            }
            Ok(Value::Object(out))
        }
    }

    let mut de = serde_json::Deserializer::from_slice(bytes);
    let v = StrictValue
        .deserialize(&mut de)
        .map_err(|e| SharedMemoryError::InvalidBody(format!("invalid JSON body: {e}")))?;
    de.end().map_err(|e| {
        SharedMemoryError::InvalidBody(format!("trailing data after JSON body: {e}"))
    })?;
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex64(ch: char) -> String {
        std::iter::repeat_n(ch, 64).collect()
    }

    fn sample_source(id_char: char, channel_id: Option<Uuid>) -> SourceRef {
        SourceRef {
            event_id: hex64(id_char),
            author: hex64('b'),
            channel_id,
        }
    }

    fn sample_entry(
        id: &str,
        explicitness: Explicitness,
        sources: Vec<SourceRef>,
        applies_to: Option<&str>,
        updated_at: u64,
    ) -> MemoryEntry {
        MemoryEntry {
            id: id.into(),
            text: format!("memory for {id}"),
            explicitness,
            sources,
            applies_to: applies_to.map(str::to_string),
            repeat_count: 1,
            updated_at,
        }
    }

    // ── Slug grammar ──────────────────────────────────────────────────────

    #[test]
    fn slug_parse_accepts_all_three_namespaces() {
        let pk = hex64('a');

        let s1 = SharedMemorySlug::parse("skill/deploy-staging").unwrap();
        assert_eq!(
            s1,
            SharedMemorySlug::Skill {
                slug: "deploy-staging".into()
            }
        );
        assert_eq!(s1.target_pubkey(), None);
        assert_eq!(s1.to_string(), "skill/deploy-staging");

        let s1_nested = SharedMemorySlug::parse("skill/ops/k8s_rollout/v2").unwrap();
        assert_eq!(s1_nested.to_string(), "skill/ops/k8s_rollout/v2");

        let ps_raw = format!("person-skill/{pk}/code-review/rust");
        let s2 = SharedMemorySlug::parse(&ps_raw).unwrap();
        assert_eq!(
            s2,
            SharedMemorySlug::PersonSkill {
                pubkey: pk.clone(),
                slug: "code-review/rust".into()
            }
        );
        assert_eq!(s2.target_pubkey(), Some(pk.as_str()));
        assert_eq!(s2.to_string(), ps_raw);

        let prof_raw = format!("profile/{pk}");
        let s3 = SharedMemorySlug::parse(&prof_raw).unwrap();
        assert_eq!(s3, SharedMemorySlug::Profile { pubkey: pk.clone() });
        assert_eq!(s3.target_pubkey(), Some(pk.as_str()));
        assert_eq!(s3.to_string(), prof_raw);
    }

    #[test]
    fn slug_parse_rejects_invalid_shapes_and_nip_ae_slugs() {
        let pk = hex64('a');
        let upper_pk = hex64('A');
        let too_long = format!("skill/{}", "a".repeat(250));

        let bad_cases = vec![
            "".to_string(),
            "core".to_string(),
            "mem/private".to_string(),
            "skill/".to_string(),
            "skill/Upper".to_string(),
            "skill/-leading-dash".to_string(),
            "skill/a//b".to_string(),
            "skill/a.b".to_string(),
            format!("person-skill/{pk}"),
            format!("person-skill/{pk}/"),
            format!("person-skill/{upper_pk}/deploy"),
            "person-skill/short/deploy".to_string(),
            format!("profile/{upper_pk}"),
            format!("profile/{pk}/extra"),
            "profile/not-hex".to_string(),
            too_long,
        ];

        for bad in bad_cases {
            assert!(
                SharedMemorySlug::parse(&bad).is_err(),
                "expected invalid slug: {bad:?}"
            );
        }
    }

    // ── Explicitness precedence & scoped coexistence ──────────────────────

    #[test]
    fn explicitness_precedence_rules() {
        use Explicitness::*;

        // Ordering matches instructed > stated > observed > inferred.
        assert!(Instructed > Stated);
        assert!(Stated > Observed);
        assert!(Observed > Inferred);

        // `instructed` wins any conflict regardless of older timestamp.
        for lower in [Stated, Observed, Inferred] {
            assert!(Instructed.supersedes(&lower, 10, 999));
            assert!(!lower.supersedes(&Instructed, 999, 10));
        }

        // `stated` beats `observed` and `inferred` regardless of timestamp.
        for lower in [Observed, Inferred] {
            assert!(Stated.supersedes(&lower, 10, 999));
            assert!(!lower.supersedes(&Stated, 999, 10));
        }

        // `observed` and `inferred` compare by recency!
        assert!(Inferred.supersedes(&Observed, 200, 100));
        assert!(!Observed.supersedes(&Inferred, 100, 200));
        assert!(Observed.supersedes(&Inferred, 200, 100));
        assert!(!Inferred.supersedes(&Observed, 100, 200));

        // Same-second tie between observed and inferred breaks in favor of observed.
        assert!(Observed.supersedes(&Inferred, 100, 100));
        assert!(!Inferred.supersedes(&Observed, 100, 100));

        // Same variant compares strictly by timestamp (irreflexive on ties).
        for level in [Instructed, Stated, Observed, Inferred] {
            assert!(level.supersedes(&level, 200, 100));
            assert!(!level.supersedes(&level, 100, 200));
            assert!(!level.supersedes(&level, 100, 100));
        }
    }

    #[test]
    fn scoped_coexistence_with_applies_to() {
        let a = sample_entry(
            "e1",
            Explicitness::Instructed,
            vec![sample_source('1', None)],
            Some("team-payments"),
            500,
        );
        let b = sample_entry(
            "e2",
            Explicitness::Inferred,
            vec![sample_source('2', None)],
            Some("team-infra"),
            100,
        );
        let c = sample_entry(
            "e3",
            Explicitness::Inferred,
            vec![sample_source('3', None)],
            Some("team-payments"),
            100,
        );

        // Distinct `applies_to` scopes coexist rather than superseding.
        assert!(a.coexists_with(&b));
        assert!(!a.supersedes(&b));
        assert!(!b.supersedes(&a));

        // Same `applies_to` scope resolves by explicitness precedence.
        assert!(!a.coexists_with(&c));
        assert!(a.supersedes(&c));
        assert!(!c.supersedes(&a));
    }

    // ── Event build & envelope / scope validation ─────────────────────────

    #[test]
    fn workspace_skill_event_round_trips_and_validates() {
        let keys = Keys::generate();
        let body = SharedMemoryBody::new(
            "skill/deploy-staging",
            "Staging deploy",
            MemoryScope::Workspace,
            vec![sample_entry(
                "run-migrations",
                Explicitness::Instructed,
                vec![sample_source('1', None), sample_source('2', None)],
                None,
                1_700_000_000,
            )],
        );

        let ev = build_shared_memory_event(&keys, &body, 1_700_000_000).unwrap();
        assert_eq!(ev.kind.as_u16() as u32, KIND_SHARED_MEMORY);

        let parsed = parse_and_validate_event(&ev).unwrap();
        assert_eq!(parsed.body, body);
        assert_eq!(parsed.slug.to_string(), "skill/deploy-staging");
    }

    #[test]
    fn channel_person_skill_event_round_trips_and_validates() {
        let keys = Keys::generate();
        let target_pk = hex64('c');
        let ch = Uuid::new_v4();
        let slug = format!("person-skill/{target_pk}/code-review");
        let body = SharedMemoryBody::new(
            slug.as_str(),
            "Review prefs",
            MemoryScope::Channel { channel_id: ch },
            vec![sample_entry(
                "small-prs",
                Explicitness::Stated,
                vec![sample_source('1', Some(ch))],
                Some("rust"),
                1_700_000_010,
            )],
        );

        let ev = build_shared_memory_event(&keys, &body, 1_700_000_010).unwrap();
        let parsed = parse_and_validate_event(&ev).unwrap();
        assert_eq!(parsed.body, body);
        assert_eq!(parsed.slug.target_pubkey(), Some(target_pk.as_str()));
        assert_eq!(parsed.d_tag(), format!("ch:{ch}:{slug}"));
    }

    #[test]
    fn scope_bound_d_tag_round_trips_and_prevents_cross_scope_collisions() {
        let keys = Keys::generate();
        let ch_a = Uuid::new_v4();
        let ch_b = Uuid::new_v4();
        let slug = SharedMemorySlug::parse("skill/deploy-staging").unwrap();

        let d_ws = MemoryScope::Workspace.d_tag(&slug);
        let d_a = MemoryScope::Channel { channel_id: ch_a }.d_tag(&slug);
        let d_b = MemoryScope::Channel { channel_id: ch_b }.d_tag(&slug);

        assert_eq!(d_ws, "ws:skill/deploy-staging");
        assert_eq!(d_a, format!("ch:{ch_a}:skill/deploy-staging"));
        assert_eq!(d_b, format!("ch:{ch_b}:skill/deploy-staging"));
        assert_ne!(d_ws, d_a);
        assert_ne!(d_ws, d_b);
        assert_ne!(d_a, d_b);

        assert_eq!(
            parse_d_tag(&d_ws).unwrap(),
            (MemoryScope::Workspace, slug.clone())
        );
        assert_eq!(
            parse_d_tag(&d_a).unwrap(),
            (MemoryScope::Channel { channel_id: ch_a }, slug.clone())
        );

        // Same logical slug built for workspace vs channel A vs channel B emits distinct `d` tags.
        let ws_body = SharedMemoryBody::new(
            "skill/deploy-staging",
            "WS",
            MemoryScope::Workspace,
            vec![sample_entry(
                "e1",
                Explicitness::Observed,
                vec![sample_source('1', None)],
                None,
                1,
            )],
        );
        let a_body = SharedMemoryBody::new(
            "skill/deploy-staging",
            "Ch A",
            MemoryScope::Channel { channel_id: ch_a },
            vec![sample_entry(
                "e1",
                Explicitness::Observed,
                vec![sample_source('1', Some(ch_a))],
                None,
                1,
            )],
        );
        let ev_ws = build_shared_memory_event(&keys, &ws_body, 100).unwrap();
        let ev_a = build_shared_memory_event(&keys, &a_body, 100).unwrap();
        assert_eq!(parse_and_validate_event(&ev_ws).unwrap().d_tag(), d_ws);
        assert_eq!(parse_and_validate_event(&ev_a).unwrap().d_tag(), d_a);

        // Invalid `d` tag encodings rejected.
        let upper_uuid = ch_a.to_string().to_uppercase();
        for bad_d in [
            "skill/deploy-staging".to_string(),
            "ws:".to_string(),
            "ws:core".to_string(),
            "ch:not-a-uuid:skill/deploy".to_string(),
            format!("ch:{upper_uuid}:skill/deploy"),
            format!("ch:{ch_a}"),
            format!("ch:{ch_a}:mem/private"),
            "other:skill/deploy".to_string(),
        ] {
            assert!(parse_d_tag(&bad_d).is_err(), "should reject {bad_d:?}");
        }
    }

    #[test]
    fn tombstone_event_round_trips_and_rejects_entries() {
        let keys = Keys::generate();
        let pk = hex64('d');
        let body = SharedMemoryBody::tombstone(format!("profile/{pk}"), MemoryScope::Workspace);
        let ev = build_shared_memory_event(&keys, &body, 1_700_000_020).unwrap();
        let parsed = parse_and_validate_event(&ev).unwrap();
        assert!(parsed.body.is_tombstone());
        assert!(parsed.body.entries.is_empty());

        let mut bad_tomb = body;
        bad_tomb.entries.push(sample_entry(
            "leftover",
            Explicitness::Observed,
            vec![sample_source('1', None)],
            None,
            1_700_000_020,
        ));
        assert!(bad_tomb.validate().is_err());
    }

    #[test]
    fn envelope_rejects_scope_and_tag_mismatches() {
        let keys = Keys::generate();
        let ch = Uuid::new_v4();
        let other_ch = Uuid::new_v4();
        let target_pk = hex64('e');

        // Workspace body with stray `h` tag -> rejected.
        let ws_body = SharedMemoryBody::new(
            "skill/ops",
            "Ops",
            MemoryScope::Workspace,
            vec![sample_entry(
                "e1",
                Explicitness::Observed,
                vec![sample_source('1', None)],
                None,
                1,
            )],
        );
        let ws_json = ws_body.to_json_string().unwrap();
        let ch_str = ch.to_string();
        let other_ch_str = other_ch.to_string();
        let ws_d = "ws:skill/ops";
        let ch_d = format!("ch:{ch}:skill/ops");
        let other_ch_d = format!("ch:{other_ch}:skill/ops");

        // Bare (non-scope-bound) `d` tag -> rejected.
        let bare_d = EventBuilder::new(Kind::Custom(KIND_SHARED_MEMORY as u16), ws_json.as_str())
            .tags([
                Tag::parse(["d", "skill/ops"]).unwrap(),
                Tag::parse(["scope", "workspace"]).unwrap(),
            ])
            .sign_with_keys(&keys)
            .unwrap();
        assert!(matches!(
            parse_and_validate_event(&bare_d),
            Err(SharedMemoryError::InvalidEnvelope(_))
        ));

        // Workspace body with stray `h` tag -> rejected.
        let stray_h = EventBuilder::new(Kind::Custom(KIND_SHARED_MEMORY as u16), ws_json.as_str())
            .tags([
                Tag::parse(["d", ws_d]).unwrap(),
                Tag::parse(["scope", "workspace"]).unwrap(),
                Tag::parse(["h", ch_str.as_str()]).unwrap(),
            ])
            .sign_with_keys(&keys)
            .unwrap();
        assert!(matches!(
            parse_and_validate_event(&stray_h),
            Err(SharedMemoryError::InvalidScope(_))
        ));

        // Channel body missing `h` tag -> rejected.
        let ch_body = SharedMemoryBody::new(
            "skill/ops",
            "Ops",
            MemoryScope::Channel { channel_id: ch },
            vec![sample_entry(
                "e1",
                Explicitness::Observed,
                vec![sample_source('1', Some(ch))],
                None,
                1,
            )],
        );
        let ch_json = ch_body.to_json_string().unwrap();
        let missing_h =
            EventBuilder::new(Kind::Custom(KIND_SHARED_MEMORY as u16), ch_json.as_str())
                .tags([
                    Tag::parse(["d", ch_d.as_str()]).unwrap(),
                    Tag::parse(["scope", "channel"]).unwrap(),
                ])
                .sign_with_keys(&keys)
                .unwrap();
        assert!(matches!(
            parse_and_validate_event(&missing_h),
            Err(SharedMemoryError::InvalidScope(_))
        ));

        // Channel body with wrong `h` UUID -> rejected.
        let wrong_h = EventBuilder::new(Kind::Custom(KIND_SHARED_MEMORY as u16), ch_json.as_str())
            .tags([
                Tag::parse(["d", ch_d.as_str()]).unwrap(),
                Tag::parse(["scope", "channel"]).unwrap(),
                Tag::parse(["h", other_ch_str.as_str()]).unwrap(),
            ])
            .sign_with_keys(&keys)
            .unwrap();
        assert!(matches!(
            parse_and_validate_event(&wrong_h),
            Err(SharedMemoryError::InvalidScope(_))
        ));

        // Channel body with wrong-channel `d` tag -> rejected.
        let wrong_ch_d =
            EventBuilder::new(Kind::Custom(KIND_SHARED_MEMORY as u16), ch_json.as_str())
                .tags([
                    Tag::parse(["d", other_ch_d.as_str()]).unwrap(),
                    Tag::parse(["scope", "channel"]).unwrap(),
                    Tag::parse(["h", ch_str.as_str()]).unwrap(),
                ])
                .sign_with_keys(&keys)
                .unwrap();
        assert!(matches!(
            parse_and_validate_event(&wrong_ch_d),
            Err(SharedMemoryError::InvalidEnvelope(_))
        ));

        // Channel body citing a source from another channel (e.g. an open
        // workspace channel) is syntactically valid in I/O-free `buzz-core`;
        // the relay verifies whether the cited channel is public/open.
        let cross_ch_body = SharedMemoryBody::new(
            "skill/ops",
            "Ops",
            MemoryScope::Channel { channel_id: ch },
            vec![sample_entry(
                "e1",
                Explicitness::Observed,
                vec![sample_source('1', Some(other_ch))],
                None,
                1,
            )],
        );
        assert!(cross_ch_body.validate().is_ok());

        // Profile slug missing `p` tag -> rejected.
        let prof_slug = format!("profile/{target_pk}");
        let prof_d = format!("ws:{prof_slug}");
        let prof_body = SharedMemoryBody::new(
            prof_slug.as_str(),
            "Alice",
            MemoryScope::Workspace,
            vec![sample_entry(
                "tz",
                Explicitness::Stated,
                vec![sample_source('1', None)],
                None,
                1,
            )],
        );
        let prof_json = prof_body.to_json_string().unwrap();
        let missing_p =
            EventBuilder::new(Kind::Custom(KIND_SHARED_MEMORY as u16), prof_json.as_str())
                .tags([
                    Tag::parse(["d", prof_d.as_str()]).unwrap(),
                    Tag::parse(["scope", "workspace"]).unwrap(),
                ])
                .sign_with_keys(&keys)
                .unwrap();
        assert!(matches!(
            parse_and_validate_event(&missing_p),
            Err(SharedMemoryError::InvalidEnvelope(_))
        ));

        // Skill slug carrying stray `p` tag -> rejected.
        let stray_p = EventBuilder::new(Kind::Custom(KIND_SHARED_MEMORY as u16), ws_json.as_str())
            .tags([
                Tag::parse(["d", ws_d]).unwrap(),
                Tag::parse(["scope", "workspace"]).unwrap(),
                Tag::parse(["p", target_pk.as_str()]).unwrap(),
            ])
            .sign_with_keys(&keys)
            .unwrap();
        assert!(matches!(
            parse_and_validate_event(&stray_p),
            Err(SharedMemoryError::InvalidEnvelope(_))
        ));

        // Uncited `e` tag -> rejected.
        let uncited_id = hex64('f');
        let uncited_e =
            EventBuilder::new(Kind::Custom(KIND_SHARED_MEMORY as u16), ws_json.as_str())
                .tags([
                    Tag::parse(["d", ws_d]).unwrap(),
                    Tag::parse(["scope", "workspace"]).unwrap(),
                    Tag::parse(["e", uncited_id.as_str()]).unwrap(),
                ])
                .sign_with_keys(&keys)
                .unwrap();
        assert!(matches!(
            parse_and_validate_event(&uncited_e),
            Err(SharedMemoryError::InvalidEnvelope(_))
        ));

        // Duplicate JSON keys -> rejected.
        let dup_json = r#"{"version":1,"version":1,"slug":"skill/ops","title":"Ops","scope":{"type":"workspace"},"entries":[]}"#;
        assert!(matches!(
            SharedMemoryBody::from_json_bytes(dup_json.as_bytes()),
            Err(SharedMemoryError::InvalidBody(_))
        ));
    }

    // ── Cascading withdrawal ──────────────────────────────────────────────

    #[test]
    fn withdraw_source_drops_unsupported_and_keeps_multi_sourced_entries() {
        let s1 = sample_source('1', None);
        let s2 = sample_source('2', None);
        let body = SharedMemoryBody::new(
            "skill/deploy",
            "Deploy",
            MemoryScope::Workspace,
            vec![
                sample_entry(
                    "only-s1",
                    Explicitness::Observed,
                    vec![s1.clone()],
                    None,
                    10,
                ),
                sample_entry(
                    "both-s1-s2",
                    Explicitness::Stated,
                    vec![s1.clone(), s2.clone()],
                    None,
                    20,
                ),
                sample_entry("only-s2", Explicitness::Instructed, vec![s2], None, 30),
            ],
        );

        let res = withdraw_source(&body, &s1.event_id);
        assert_eq!(res.withdrawn_entry_ids, vec!["only-s1"]);
        assert_eq!(res.surviving_entry_ids, vec!["both-s1-s2", "only-s2"]);
        assert_eq!(res.body.entries.len(), 2);
        assert_eq!(res.body.entries[0].id, "both-s1-s2");
        assert_eq!(res.body.entries[0].sources.len(), 1);
        assert_eq!(res.body.entries[0].sources[0].event_id, hex64('2'));
        assert!(res.body.validate().is_ok());
    }

    // ── Repeat-correction rewrite rule ────────────────────────────────────

    #[test]
    fn record_repeat_correction_rewrites_in_place_without_duplicating() {
        let ch = Uuid::new_v4();
        let mut body = SharedMemoryBody::new(
            "skill/deploy",
            "Deploy",
            MemoryScope::Channel { channel_id: ch },
            vec![sample_entry(
                "run-migrations",
                Explicitness::Instructed,
                vec![sample_source('1', Some(ch))],
                None,
                100,
            )],
        );

        let s2 = sample_source('2', Some(ch));
        let updated = record_repeat_correction(
            &mut body,
            "run-migrations",
            "Run migrations with --dry-run first, then apply.",
            s2.clone(),
            200,
        )
        .unwrap();
        assert_eq!(updated.repeat_count, 2);
        assert_eq!(updated.updated_at, 200);
        assert_eq!(updated.sources.len(), 2);
        assert_eq!(body.entries.len(), 1);

        // Repeating with an already-cited source increments count without duplicating source.
        let updated_again = record_repeat_correction(
            &mut body,
            "run-migrations",
            "Always dry-run migrations before applying.",
            s2,
            300,
        )
        .unwrap();
        assert_eq!(updated_again.repeat_count, 3);
        assert_eq!(updated_again.sources.len(), 2);
        assert_eq!(body.entries.len(), 1);

        // Citing a source from an open workspace channel is syntactically allowed;
        // invalid hex source event_id is rejected.
        let open_ch_source = sample_source('3', Some(Uuid::new_v4()));
        let with_open =
            record_repeat_correction(&mut body, "run-migrations", "ok", open_ch_source, 350)
                .unwrap();
        assert_eq!(with_open.repeat_count, 4);
        assert_eq!(with_open.sources.len(), 3);

        let bad_hex_source = SourceRef {
            event_id: "not-hex".into(),
            author: hex64('b'),
            channel_id: Some(ch),
        };
        assert!(matches!(
            record_repeat_correction(&mut body, "run-migrations", "bad", bad_hex_source, 400),
            Err(SharedMemoryError::InvalidBody(_))
        ));

        // Unknown entry ID rejected.
        assert!(matches!(
            record_repeat_correction(
                &mut body,
                "missing",
                "text",
                sample_source('4', Some(ch)),
                400
            ),
            Err(SharedMemoryError::EntryNotFound(_))
        ));
    }

    // ── Head selection ────────────────────────────────────────────────────

    #[test]
    fn select_head_prefers_newer_created_at_then_lowest_id() {
        let keys = Keys::generate();
        let b1 = SharedMemoryBody::new(
            "skill/a",
            "v1",
            MemoryScope::Workspace,
            vec![sample_entry(
                "e1",
                Explicitness::Observed,
                vec![sample_source('1', None)],
                None,
                100,
            )],
        );
        let b2 = SharedMemoryBody::new(
            "skill/a",
            "v2",
            MemoryScope::Workspace,
            vec![sample_entry(
                "e1",
                Explicitness::Stated,
                vec![sample_source('2', None)],
                None,
                200,
            )],
        );

        let e_old = build_shared_memory_event(&keys, &b1, 1_700_000_000).unwrap();
        let e_new = build_shared_memory_event(&keys, &b2, 1_700_000_001).unwrap();
        let winner = select_head([e_old.clone(), e_new.clone()]).unwrap();
        assert_eq!(winner.id, e_new.id);

        // Same timestamp -> lowest event id wins.
        let tie_a = build_shared_memory_event(&keys, &b1, 1_700_000_050).unwrap();
        let tie_b = build_shared_memory_event(&keys, &b2, 1_700_000_050).unwrap();
        let expected_id = if tie_a.id.to_hex() < tie_b.id.to_hex() {
            tie_a.id
        } else {
            tie_b.id
        };
        assert_eq!(select_head([tie_a, tie_b]).unwrap().id, expected_id);
        assert_eq!(monotonic_created_at(100, Some(100)), 101);
        assert_eq!(monotonic_created_at(100, None), 100);
    }

    #[test]
    fn rejects_excessive_repeat_count_and_future_updated_at() {
        let keys = Keys::generate();
        let mut high_repeat = sample_entry(
            "e1",
            Explicitness::Observed,
            vec![sample_source('1', None)],
            None,
            100,
        );
        high_repeat.repeat_count = MAX_REPEAT_COUNT + 1;
        assert!(high_repeat.validate().is_err());

        let future_body = SharedMemoryBody::new(
            "skill/a",
            "title",
            MemoryScope::Workspace,
            vec![sample_entry(
                "e1",
                Explicitness::Observed,
                vec![sample_source('1', None)],
                None,
                u64::MAX,
            )],
        );
        let ev = build_shared_memory_event(&keys, &future_body, 1_700_000_000).unwrap();
        assert!(
            parse_and_validate_event(&ev).is_err(),
            "future-dated entry.updated_at must be rejected"
        );
    }
}
