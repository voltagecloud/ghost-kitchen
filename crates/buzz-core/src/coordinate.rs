//! Typed NIP-33 `d` tag coordinates.
//!
//! Every input round-trips through [`DTagCoordinate::parse`] and
//! [`DTagCoordinate::render`]. Unrecognized coordinates are kept verbatim.
//! [`DTagSlot`] distinguishes missing tags from empty ones before storage.

use std::fmt;

use nostr::{Event, EventId};
use uuid::Uuid;

use crate::kind::is_parameterized_replaceable;
use crate::shared_memory::{SharedMemoryError, SharedMemorySlug};

/// Length in characters of a hex-encoded 32-byte event ID, pubkey, or digest.
const HEX32_LEN: usize = 64;

/// Returns `true` when `s` is exactly `len` lowercase ASCII hex digits.
pub(crate) fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// The envelope error a `d` tag earns when it is neither workspace- nor
/// channel-scoped.
fn not_scope_bound() -> SharedMemoryError {
    SharedMemoryError::InvalidEnvelope(
        "`d` tag must start with `ws:` or `ch:<channel-uuid>:`".into(),
    )
}

/// `route:<source>:<key>` — a NIP-IG versioned route record.
///
/// `<source>` is 1 to 32 lowercase ASCII letters or digits and `<key>` is 64
/// lowercase hex digits. The `route:linear:issue:<id>` plans of earlier
/// releases do not match this shape and keep ordinary addressable
/// replacement.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RouteCoordinate {
    /// Integration source that publishes the route.
    pub source: String,
    /// 64 lowercase hex digits naming the routed source object.
    pub key: String,
}

impl RouteCoordinate {
    /// Literal prefix every route coordinate starts with.
    pub const PREFIX: &'static str = "route:";
    /// Maximum `<source>` length in bytes.
    pub const SOURCE_MAX_LEN: usize = 32;
    /// Exact `<key>` length in characters.
    pub const KEY_LEN: usize = HEX32_LEN;

    /// Parse `raw`, or return `None` when it is not a route coordinate.
    pub fn parse(raw: &str) -> Option<Self> {
        let (source, key) = raw
            .strip_prefix(Self::PREFIX)
            .and_then(|rest| rest.split_once(':'))?;
        let source_ok = (1..=Self::SOURCE_MAX_LEN).contains(&source.len())
            && source
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
        if !source_ok || !is_lower_hex(key, Self::KEY_LEN) {
            return None;
        }
        Some(Self {
            source: source.to_owned(),
            key: key.to_owned(),
        })
    }

    /// Render the coordinate for `source` and `key` without owning them.
    pub fn render_parts(source: &str, key: &str) -> String {
        format!("{}{source}:{key}", Self::PREFIX)
    }

    /// Render the coordinate exactly as it is stored.
    pub fn render(&self) -> String {
        Self::render_parts(&self.source, &self.key)
    }
}

/// `ws:<slug>` — a workspace-scoped NIP-SM shared memory document.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkspaceCoordinate {
    /// Logical NIP-SM slug the coordinate addresses.
    pub slug: SharedMemorySlug,
}

impl WorkspaceCoordinate {
    /// Literal prefix every workspace coordinate starts with.
    pub const PREFIX: &'static str = "ws:";

    /// Parse `raw`, or return `None` when it is not a workspace coordinate.
    pub fn parse(raw: &str) -> Option<Self> {
        let slug = raw.strip_prefix(Self::PREFIX)?;
        Self::parse_slug(slug).ok()
    }

    /// Parse `raw`, reporting why it is not a valid workspace coordinate.
    pub fn parse_checked(raw: &str) -> Result<Self, SharedMemoryError> {
        let Some(slug) = raw.strip_prefix(Self::PREFIX) else {
            return Err(not_scope_bound());
        };
        Self::parse_slug(slug)
    }

    fn parse_slug(slug: &str) -> Result<Self, SharedMemoryError> {
        Ok(Self {
            slug: SharedMemorySlug::parse(slug)?,
        })
    }

    /// Render the coordinate that binds `slug` to workspace scope.
    pub fn render_slug(slug: &SharedMemorySlug) -> String {
        format!("{}{slug}", Self::PREFIX)
    }

    /// Render the coordinate exactly as it is stored.
    pub fn render(&self) -> String {
        Self::render_slug(&self.slug)
    }
}

/// `ch:<channel-uuid>:<slug>` — a channel-scoped NIP-SM shared memory
/// document. The UUID must be canonical lowercase hyphenated so one channel
/// cannot hold two spellings of the same coordinate.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChannelCoordinate {
    /// Canonical UUID of the channel governing access.
    pub channel_id: Uuid,
    /// Logical NIP-SM slug the coordinate addresses.
    pub slug: SharedMemorySlug,
}

impl ChannelCoordinate {
    /// Literal prefix every channel coordinate starts with.
    pub const PREFIX: &'static str = "ch:";

    /// Parse `raw`, or return `None` when it is not a channel coordinate.
    pub fn parse(raw: &str) -> Option<Self> {
        Self::parse_parts(raw.strip_prefix(Self::PREFIX)?).ok()
    }

    /// Parse `raw`, reporting why it is not a valid channel coordinate.
    pub fn parse_checked(raw: &str) -> Result<Self, SharedMemoryError> {
        let Some(rest) = raw.strip_prefix(Self::PREFIX) else {
            return Err(not_scope_bound());
        };
        Self::parse_parts(rest)
    }

    fn parse_parts(rest: &str) -> Result<Self, SharedMemoryError> {
        let Some((channel_raw, slug)) = rest.split_once(':') else {
            return Err(SharedMemoryError::InvalidEnvelope(
                "channel-scoped `d` tag must be `ch:<channel-uuid>:<slug>`".into(),
            ));
        };
        let channel_id = channel_raw.parse::<Uuid>().map_err(|_| {
            SharedMemoryError::InvalidEnvelope(
                "channel-scoped `d` tag has invalid channel UUID".into(),
            )
        })?;
        if channel_raw != channel_id.to_string() {
            return Err(SharedMemoryError::InvalidEnvelope(
                "channel-scoped `d` tag UUID must be canonical lowercase hyphenated".into(),
            ));
        }
        Ok(Self {
            channel_id,
            slug: SharedMemorySlug::parse(slug)?,
        })
    }

    /// Render the coordinate that binds `slug` to `channel_id`.
    pub fn render_parts(channel_id: Uuid, slug: &SharedMemorySlug) -> String {
        format!("{}{channel_id}:{slug}", Self::PREFIX)
    }

    /// Render the coordinate exactly as it is stored.
    pub fn render(&self) -> String {
        Self::render_parts(self.channel_id, &self.slug)
    }
}

/// `read-state:<slot>` — a NIP-RS read-state slot, where `<slot>` is exactly
/// 32 lowercase hex digits.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ReadStateCoordinate {
    /// 32 lowercase hex digits identifying the client's slot.
    pub slot: String,
}

impl ReadStateCoordinate {
    /// Literal prefix every read-state coordinate starts with.
    pub const PREFIX: &'static str = "read-state:";
    /// Exact `<slot>` length in characters.
    pub const SLOT_LEN: usize = 32;

    /// Parse `raw`, or return `None` when it is not a read-state coordinate.
    pub fn parse(raw: &str) -> Option<Self> {
        let slot = raw.strip_prefix(Self::PREFIX)?;
        is_lower_hex(slot, Self::SLOT_LEN).then(|| Self {
            slot: slot.to_owned(),
        })
    }

    /// Render the coordinate for `slot` without owning it.
    pub fn render_slot(slot: &str) -> String {
        format!("{}{slot}", Self::PREFIX)
    }

    /// Render the coordinate exactly as it is stored.
    pub fn render(&self) -> String {
        Self::render_slot(&self.slot)
    }
}

/// `buzz-mesh-member-status:<member>` — a Buzz mesh member heartbeat.
///
/// The relay recognizes this shape by its prefix alone
/// (`LIKE 'buzz-mesh-member-status:%'`), so the remainder is free-form and may
/// be empty.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MeshMemberStatusCoordinate {
    /// Everything after the prefix, exactly as written.
    pub member: String,
}

impl MeshMemberStatusCoordinate {
    /// Literal prefix every mesh member status coordinate starts with.
    pub const PREFIX: &'static str = "buzz-mesh-member-status:";

    /// Parse `raw`, or return `None` when it carries another prefix.
    pub fn parse(raw: &str) -> Option<Self> {
        raw.strip_prefix(Self::PREFIX).map(|member| Self {
            member: member.to_owned(),
        })
    }

    /// Render the coordinate exactly as it is stored.
    pub fn render(&self) -> String {
        format!("{}{}", Self::PREFIX, self.member)
    }
}

/// Verb of a dispatch control coordinate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DispatchVerb {
    /// Owner approval of one signed intent.
    Approve,
    /// Owner withdrawal of execution.
    Stop,
    /// Owner withdrawal of result access.
    Hide,
    /// The gateway's single-use take.
    Take,
}

impl DispatchVerb {
    /// Wire form of the verb.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Stop => "stop",
            Self::Hide => "hide",
            Self::Take => "take",
        }
    }

    /// Parse the verb segment of a dispatch coordinate.
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "approve" => Some(Self::Approve),
            "stop" => Some(Self::Stop),
            "hide" => Some(Self::Hide),
            "take" => Some(Self::Take),
            _ => None,
        }
    }
}

/// A dispatch control coordinate: `<verb>:<handoff>`, the approval watermark
/// `approve:<handoff>:<root>`, or the withdrawal watermark
/// `<scope>:<verb>:<handoff>:<root>`.
///
/// A withdrawal carries its own scope digest so it stays terminal and
/// independent of the approval it retires.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DispatchCoordinate {
    /// Hex digest of the withdrawing owner's dispatch scope, when scoped.
    pub scope: Option<String>,
    /// Verb this coordinate records.
    pub verb: DispatchVerb,
    /// 64 lowercase hex digits naming the signed intent.
    pub handoff_id: String,
    /// 64 lowercase hex digits naming the signed thread root, when bound.
    pub root: Option<String>,
}

impl DispatchCoordinate {
    /// Exact scope digest length in characters.
    pub const SCOPE_LEN: usize = HEX32_LEN;
    /// Exact event ID length in characters.
    pub const ID_LEN: usize = HEX32_LEN;
    /// Length of `approve:<handoff>:<root>` in characters.
    ///
    /// The dispatch watermark queries slice the approval coordinate by byte
    /// offset (`substr(d_tag,9,64)` and `substr(d_tag,74)`) and gate on
    /// `length(d_tag)=137`, so this is a storage contract, not a detail.
    pub const APPROVAL_LEN: usize = 137;

    /// The coordinate a signed control event carries: `<verb>:<handoff>`.
    pub fn request(verb: DispatchVerb, handoff_id: &EventId) -> Self {
        Self {
            scope: None,
            verb,
            handoff_id: handoff_id.to_hex(),
            root: None,
        }
    }

    /// The watermark an approval marks: `approve:<handoff>:<root>`.
    pub fn approval(handoff_id: &EventId, root: &EventId) -> Self {
        Self::approval_from_parts(handoff_id.to_hex(), root.to_hex())
    }

    /// Reassemble an approval watermark from its stored parts, preserving their spelling.
    pub fn approval_from_parts(handoff_id: String, root: String) -> Self {
        Self {
            scope: None,
            verb: DispatchVerb::Approve,
            handoff_id,
            root: Some(root),
        }
    }

    /// A withdrawal watermark: `<scope>:<verb>:<handoff>:<root>`.
    pub fn withdrawal(
        scope: &str,
        verb: DispatchVerb,
        handoff_id: &EventId,
        root: &EventId,
    ) -> Self {
        Self {
            scope: Some(scope.to_owned()),
            verb,
            handoff_id: handoff_id.to_hex(),
            root: Some(root.to_hex()),
        }
    }

    /// Parse `raw`, or return `None` when it is not a dispatch coordinate.
    pub fn parse(raw: &str) -> Option<Self> {
        let mut parts = raw.split(':');
        let first = parts.next()?;
        let (scope, verb) = match DispatchVerb::parse(first) {
            Some(verb) => (None, verb),
            None if is_lower_hex(first, Self::SCOPE_LEN) => {
                (Some(first.to_owned()), DispatchVerb::parse(parts.next()?)?)
            }
            None => return None,
        };
        let handoff_id = parts.next()?;
        if !is_lower_hex(handoff_id, Self::ID_LEN) {
            return None;
        }
        let root = match parts.next() {
            Some(root) if is_lower_hex(root, Self::ID_LEN) => Some(root.to_owned()),
            Some(_) => return None,
            None => None,
        };
        let valid_shape = matches!(
            (scope.is_some(), root.is_some(), verb),
            (false, false, _)
                | (false, true, DispatchVerb::Approve)
                | (true, true, DispatchVerb::Stop | DispatchVerb::Hide)
        );
        if !valid_shape || parts.next().is_some() {
            return None;
        }
        Some(Self {
            scope,
            verb,
            handoff_id: handoff_id.to_owned(),
            root,
        })
    }

    /// Render the coordinate exactly as it is stored.
    pub fn render(&self) -> String {
        let mut out = String::new();
        if let Some(scope) = &self.scope {
            out.push_str(scope);
            out.push(':');
        }
        out.push_str(self.verb.as_str());
        out.push(':');
        out.push_str(&self.handoff_id);
        if let Some(root) = &self.root {
            out.push(':');
            out.push_str(root);
        }
        out
    }
}

/// `check:<nonce>` — a dispatch action that only reads state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CheckCoordinate {
    /// Nonce the controller mints for one decision.
    pub nonce: Uuid,
}

impl CheckCoordinate {
    /// Literal prefix every check coordinate starts with.
    pub const PREFIX: &'static str = "check:";

    /// Build the coordinate for `nonce`.
    pub const fn new(nonce: Uuid) -> Self {
        Self { nonce }
    }

    /// Parse `raw`, or return `None` when it is not a check coordinate.
    pub fn parse(raw: &str) -> Option<Self> {
        let nonce = raw.strip_prefix(Self::PREFIX)?;
        let parsed = Uuid::parse_str(nonce).ok()?;
        (nonce == parsed.to_string()).then_some(Self { nonce: parsed })
    }

    /// Render the coordinate exactly as it is stored.
    pub fn render(&self) -> String {
        format!("{}{}", Self::PREFIX, self.nonce)
    }
}

/// One NIP-33 `d` tag, parsed into the coordinate shape it names.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DTagCoordinate {
    /// A NIP-IG versioned route record.
    Route(RouteCoordinate),
    /// A workspace-scoped NIP-SM shared memory document.
    Workspace(WorkspaceCoordinate),
    /// A channel-scoped NIP-SM shared memory document.
    Channel(ChannelCoordinate),
    /// A NIP-RS read-state slot.
    ReadState(ReadStateCoordinate),
    /// A Buzz mesh member heartbeat.
    MeshMemberStatus(MeshMemberStatusCoordinate),
    /// A dispatch control coordinate or watermark.
    Dispatch(DispatchCoordinate),
    /// A dispatch state check.
    Check(CheckCoordinate),
    /// Any other `d` tag, kept verbatim. Ordinary addressable replacement
    /// applies, which is what the `route:linear:issue:<id>` plans of earlier
    /// releases and every application-defined coordinate want.
    Unknown(String),
}

impl DTagCoordinate {
    /// Parse `d` into its coordinate shape. Total: every input parses, and
    /// anything that matches no shape strictly becomes [`Self::Unknown`].
    pub fn parse(d: &str) -> Self {
        if let Some(inner) = RouteCoordinate::parse(d) {
            return Self::Route(inner);
        }
        if let Some(inner) = WorkspaceCoordinate::parse(d) {
            return Self::Workspace(inner);
        }
        if let Some(inner) = ChannelCoordinate::parse(d) {
            return Self::Channel(inner);
        }
        if let Some(inner) = ReadStateCoordinate::parse(d) {
            return Self::ReadState(inner);
        }
        if let Some(inner) = MeshMemberStatusCoordinate::parse(d) {
            return Self::MeshMemberStatus(inner);
        }
        if let Some(inner) = DispatchCoordinate::parse(d) {
            return Self::Dispatch(inner);
        }
        if let Some(inner) = CheckCoordinate::parse(d) {
            return Self::Check(inner);
        }
        Self::Unknown(d.to_owned())
    }

    /// Render the coordinate exactly as it is stored.
    pub fn render(&self) -> String {
        match self {
            Self::Route(inner) => inner.render(),
            Self::Workspace(inner) => inner.render(),
            Self::Channel(inner) => inner.render(),
            Self::ReadState(inner) => inner.render(),
            Self::MeshMemberStatus(inner) => inner.render(),
            Self::Dispatch(inner) => inner.render(),
            Self::Check(inner) => inner.render(),
            Self::Unknown(raw) => raw.clone(),
        }
    }

    /// True when a superseded event at this coordinate is deleted physically
    /// instead of retained as history.
    ///
    /// NIP-RS read state and Buzz mesh member heartbeats carry no historical
    /// value, so the relay purges their superseded versions. The shape is only
    /// the candidate: a caller holding the event still confirms its kind and
    /// the tags that shape requires before it drops history.
    pub const fn is_hard_delete_superseded(&self) -> bool {
        matches!(self, Self::ReadState(_) | Self::MeshMemberStatus(_))
    }
}

impl fmt::Display for DTagCoordinate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.render())
    }
}

/// What an event's kind and tags say the `events.d_tag` column must hold.
///
/// NIP-33 addresses a parameterized replaceable event by `(kind, pubkey, d)`
/// and treats a missing `d` tag as `""`, which the column cannot distinguish
/// from an explicit empty `d` tag. This enum keeps the two apart for callers
/// that branch on them while [`Self::to_column`] still renders the one stored
/// value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DTagSlot {
    /// The kind is not NIP-33 parameterized replaceable, so the column stays
    /// NULL and the event has no coordinate.
    NotParameterized,
    /// A parameterized kind carrying no usable `d` tag. NIP-33 addresses it
    /// at the empty coordinate.
    Missing,
    /// The value of the event's first `d` tag.
    Present(String),
}

impl DTagSlot {
    /// Read the slot from `event`'s kind and tags. The first `d` tag wins; a
    /// `d` tag with no value does not count as one.
    pub fn from_event(event: &Event) -> Self {
        if !is_parameterized_replaceable(u32::from(event.kind.as_u16())) {
            return Self::NotParameterized;
        }
        event
            .tags
            .iter()
            .find_map(|tag| {
                let parts = tag.as_slice();
                (parts.len() >= 2 && parts[0] == "d").then(|| Self::Present(parts[1].clone()))
            })
            .unwrap_or(Self::Missing)
    }

    /// Exactly the value the `events.d_tag` column stores: `None` for a
    /// non-parameterized kind, `Some("")` for a parameterized kind without a
    /// usable `d` tag, and `Some(value)` otherwise.
    pub fn to_column(&self) -> Option<String> {
        match self {
            Self::NotParameterized => None,
            Self::Missing => Some(String::new()),
            Self::Present(value) => Some(value.clone()),
        }
    }

    /// The `d` tag value NIP-33 addresses the event by, or `None` when the
    /// kind is not parameterized replaceable.
    pub fn value(&self) -> Option<&str> {
        match self {
            Self::NotParameterized => None,
            Self::Missing => Some(""),
            Self::Present(value) => Some(value.as_str()),
        }
    }

    /// Parse the addressed coordinate, or `None` for a non-parameterized kind.
    pub fn coordinate(&self) -> Option<DTagCoordinate> {
        self.value().map(DTagCoordinate::parse)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    /// Canonical lowercase hyphenated UUID used by the scoped fixtures.
    const CHANNEL_UUID: &str = "aaaaaaaa-2222-4333-8444-555555555555";

    /// 64 characters built by repeating a two-character pair.
    fn hex64(pair: &str) -> String {
        pair.repeat(32)
    }

    fn event(kind: u16, tags: Vec<Tag>) -> Event {
        EventBuilder::new(Kind::Custom(kind), "")
            .tags(tags)
            .sign_with_keys(&Keys::generate())
            .expect("sign test event")
    }

    #[track_caller]
    fn round_trips(d: &str) -> DTagCoordinate {
        let parsed = DTagCoordinate::parse(d);
        assert_eq!(parsed.render(), d, "{d} must round-trip");
        assert_eq!(parsed.to_string(), d, "Display must match render for {d}");
        parsed
    }

    #[test]
    fn route_coordinates_accept_only_the_strict_shape() {
        let key = hex64("ab");
        let parsed = round_trips(&format!("route:linear:{key}"));
        assert_eq!(
            parsed,
            DTagCoordinate::Route(RouteCoordinate {
                source: "linear".to_owned(),
                key: key.clone(),
            })
        );
        let rendered = RouteCoordinate::render_parts("linear", &key);
        assert_eq!(rendered, format!("route:linear:{key}"));

        for other in [
            format!("route:linear:issue:{key}"),
            "route:linear:issue:ENG-1".to_owned(),
            format!("route:Linear:{key}"),
            format!("route::{key}"),
            format!("route:linear:{}", hex64("AB")),
            format!("route:linear:{}", &key[1..]),
            format!("route:linear:{key}0"),
            format!("route:{}:{key}", "a".repeat(33)),
            format!("route:liné:{key}"),
            format!("thread:{key}"),
            "route:linear".to_owned(),
            String::new(),
        ] {
            assert_eq!(RouteCoordinate::parse(&other), None, "{other}");
            assert!(
                matches!(round_trips(&other), DTagCoordinate::Unknown(_)),
                "{other} must fall through to Unknown"
            );
        }

        let longest = "a".repeat(RouteCoordinate::SOURCE_MAX_LEN);
        let widest = format!("route:{longest}:{key}");
        assert!(RouteCoordinate::parse(&widest).is_some());
    }

    #[test]
    fn shared_memory_coordinates_round_trip_both_scopes() {
        let pubkey = hex64("cd");
        let slug = SharedMemorySlug::parse(&format!("profile/{pubkey}")).expect("slug");
        let channel: Uuid = CHANNEL_UUID.parse().expect("uuid");

        let workspace = round_trips(&format!("ws:profile/{pubkey}"));
        assert_eq!(
            workspace,
            DTagCoordinate::Workspace(WorkspaceCoordinate { slug: slug.clone() }),
        );
        assert_eq!(
            WorkspaceCoordinate::render_slug(&slug),
            format!("ws:profile/{pubkey}")
        );

        let scoped = round_trips(&format!("ch:{channel}:profile/{pubkey}"));
        assert_eq!(
            scoped,
            DTagCoordinate::Channel(ChannelCoordinate {
                channel_id: channel,
                slug: slug.clone(),
            }),
        );
        assert_eq!(
            ChannelCoordinate::render_parts(channel, &slug),
            format!("ch:{channel}:profile/{pubkey}"),
        );

        let nested = SharedMemorySlug::parse("skill/deploy/rollback").expect("nested slug");
        assert_eq!(
            WorkspaceCoordinate::render_slug(&nested),
            "ws:skill/deploy/rollback"
        );
    }

    #[test]
    fn shared_memory_coordinates_reject_and_explain() {
        let pubkey = hex64("cd");
        let envelope = |message: &str| SharedMemoryError::InvalidEnvelope(message.to_owned());

        let unscoped = WorkspaceCoordinate::parse_checked("profile/x").unwrap_err();
        assert_eq!(
            unscoped,
            envelope("`d` tag must start with `ws:` or `ch:<channel-uuid>:`")
        );
        assert_eq!(
            ChannelCoordinate::parse_checked("profile/x").unwrap_err(),
            unscoped,
            "either scope reports the same envelope error",
        );

        let no_slug = format!("ch:{CHANNEL_UUID}");
        assert_eq!(
            ChannelCoordinate::parse_checked(&no_slug).unwrap_err(),
            envelope("channel-scoped `d` tag must be `ch:<channel-uuid>:<slug>`"),
        );

        let bad_uuid = format!("ch:not-a-uuid:profile/{pubkey}");
        assert_eq!(
            ChannelCoordinate::parse_checked(&bad_uuid).unwrap_err(),
            envelope("channel-scoped `d` tag has invalid channel UUID"),
        );

        let upper = format!("ch:{}:profile/{pubkey}", CHANNEL_UUID.to_uppercase());
        assert_eq!(
            ChannelCoordinate::parse_checked(&upper).unwrap_err(),
            envelope("channel-scoped `d` tag UUID must be canonical lowercase hyphenated"),
        );

        for bad in [
            "",
            "ws:",
            "WS:skill/deploy",
            "ws:profile/é",
            "ws:skill/deploy:extra",
        ] {
            assert!(WorkspaceCoordinate::parse(bad).is_none(), "{bad}");
        }
        for bad in [
            String::new(),
            format!("CH:{CHANNEL_UUID}:skill/deploy"),
            format!("ch:{CHANNEL_UUID}:"),
            format!("ch:{CHANNEL_UUID}:skill/é"),
            format!("ch:{CHANNEL_UUID}:skill/deploy:extra"),
        ] {
            assert!(ChannelCoordinate::parse(&bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn read_state_coordinates_require_32_lowercase_hex() {
        let slot = "a".repeat(ReadStateCoordinate::SLOT_LEN);
        let parsed = round_trips(&format!("read-state:{slot}"));
        assert_eq!(
            parsed,
            DTagCoordinate::ReadState(ReadStateCoordinate { slot: slot.clone() })
        );
        assert!(parsed.is_hard_delete_superseded());
        assert_eq!(
            ReadStateCoordinate::render_slot(&slot),
            format!("read-state:{slot}")
        );

        for other in [
            String::new(),
            format!("read-state:{}", "A".repeat(32)),
            format!("read-state:{}", "a".repeat(31)),
            format!("read-state:{}", "a".repeat(33)),
            format!("read-state:{slot}:extra"),
            "read-state:".to_owned(),
            format!("read-state:{}é", "a".repeat(31)),
        ] {
            assert_eq!(ReadStateCoordinate::parse(&other), None, "{other}");
            assert!(!round_trips(&other).is_hard_delete_superseded(), "{other}");
        }
    }

    #[test]
    fn mesh_member_status_matches_its_prefix_alone() {
        let parsed = round_trips("buzz-mesh-member-status:owner-test");
        assert_eq!(
            parsed,
            DTagCoordinate::MeshMemberStatus(MeshMemberStatusCoordinate {
                member: "owner-test".to_owned(),
            }),
        );
        assert!(parsed.is_hard_delete_superseded());
        for member in ["buzz-mesh-member-status:", "buzz-mesh-member-status:é/1"] {
            assert!(round_trips(member).is_hard_delete_superseded(), "{member}");
        }
        for bad in [
            "",
            "buzz-mesh-member-status",
            "Buzz-mesh-member-status:member",
        ] {
            assert!(MeshMemberStatusCoordinate::parse(bad).is_none(), "{bad}");
            assert_eq!(round_trips(bad), DTagCoordinate::Unknown(bad.to_owned()));
        }
    }

    #[test]
    fn dispatch_coordinates_render_the_shapes_the_sql_slices() {
        let handoff = EventId::from_hex(&hex64("1a")).expect("handoff id");
        let root = EventId::from_hex(&hex64("2b")).expect("root id");
        let scope = hex64("3c");

        let approval = DispatchCoordinate::approval(&handoff, &root);
        let rendered = approval.render();
        assert_eq!(
            rendered,
            format!("approve:{}:{}", handoff.to_hex(), root.to_hex())
        );
        assert_eq!(
            rendered.len(),
            DispatchCoordinate::APPROVAL_LEN,
            "the watermark queries gate on length(d_tag)=137",
        );
        // `substr(d_tag,9,64)` is the handoff ID and `substr(d_tag,74)` the root.
        assert_eq!(&rendered[8..72], handoff.to_hex());
        assert_eq!(&rendered[73..], root.to_hex());
        assert_eq!(
            DTagCoordinate::parse(&rendered),
            DTagCoordinate::Dispatch(approval)
        );
        assert_eq!(
            DispatchCoordinate::approval_from_parts(hex64("1A"), hex64("2B")).render(),
            format!("approve:{}:{}", hex64("1A"), hex64("2B")),
        );

        assert_eq!(
            DispatchCoordinate::request(DispatchVerb::Take, &handoff).render(),
            format!("take:{}", handoff.to_hex()),
        );
        assert_eq!(
            DispatchCoordinate::request(DispatchVerb::Stop, &handoff).render(),
            format!("stop:{}", handoff.to_hex()),
        );
        assert_eq!(
            DispatchCoordinate::withdrawal(&scope, DispatchVerb::Stop, &handoff, &root).render(),
            format!("{scope}:stop:{}:{}", handoff.to_hex(), root.to_hex()),
        );
        assert_eq!(
            DispatchCoordinate::withdrawal(&scope, DispatchVerb::Hide, &handoff, &root).render(),
            format!("{scope}:hide:{}:{}", handoff.to_hex(), root.to_hex()),
        );
    }

    #[test]
    fn dispatch_coordinates_round_trip_and_reject_junk() {
        let id = hex64("1a");
        let root = hex64("2b");
        let scope = hex64("3c");
        for good in [
            format!("approve:{id}"),
            format!("approve:{id}:{root}"),
            format!("take:{id}"),
            format!("hide:{id}"),
            format!("{scope}:stop:{id}:{root}"),
            format!("{scope}:hide:{id}:{root}"),
        ] {
            assert!(
                matches!(round_trips(&good), DTagCoordinate::Dispatch(_)),
                "{good}"
            );
        }
        for bad in [
            String::new(),
            format!("Approve:{id}"),
            format!("approve:{}", hex64("1A")),
            format!("approve:{}", &id[1..]),
            format!("approve:{id}:{root}:{root}"),
            format!("approve:{id}:nope"),
            format!("approve:é{}", &id[2..]),
            format!("take:{id}:{root}"),
            format!("{scope}:stop:{id}"),
            format!("{scope}:approve:{id}:{root}"),
            format!("{}:stop:{id}:{root}", &scope[1..]),
            format!("{scope}:nope:{id}:{root}"),
            format!("{scope}:{id}:{root}"),
            "approve:".to_owned(),
            "approve".to_owned(),
        ] {
            assert_eq!(DispatchCoordinate::parse(&bad), None, "{bad}");
            assert!(
                matches!(round_trips(&bad), DTagCoordinate::Unknown(_)),
                "{bad}"
            );
        }
    }

    #[test]
    fn check_coordinates_require_a_canonical_uuid() {
        let nonce: Uuid = CHANNEL_UUID.parse().expect("uuid");
        let parsed = round_trips(&format!("check:{nonce}"));
        assert_eq!(parsed, DTagCoordinate::Check(CheckCoordinate::new(nonce)));
        assert_eq!(
            CheckCoordinate::new(nonce).render(),
            format!("check:{nonce}")
        );

        for bad in [
            String::new(),
            "check:".to_owned(),
            "check:nope".to_owned(),
            "check:é".to_owned(),
            format!("check:{}", nonce.to_string().to_uppercase()),
            format!("check:{}", nonce.simple()),
            format!("check:{nonce}:extra"),
        ] {
            assert_eq!(CheckCoordinate::parse(&bad), None, "{bad}");
            assert!(
                matches!(round_trips(&bad), DTagCoordinate::Unknown(_)),
                "{bad}"
            );
        }
    }

    #[test]
    fn unknown_keeps_legacy_and_application_coordinates_verbatim() {
        for raw in [
            "route:linear:issue:ENG-1",
            "lific:v1:ENG-1",
            "my-article-slug",
            "group-id",
            "",
            "  ",
            "ünïcödé:coordinate",
            "ws:",
        ] {
            assert_eq!(round_trips(raw), DTagCoordinate::Unknown(raw.to_owned()));
            assert!(!round_trips(raw).is_hard_delete_superseded(), "{raw}");
        }
    }

    #[test]
    fn slot_reports_what_the_column_stores() {
        let present = DTagSlot::from_event(&event(30023, vec![Tag::parse(["d", "a"]).unwrap()]));
        assert_eq!(present, DTagSlot::Present("a".to_owned()));
        assert_eq!(present.to_column(), Some("a".to_owned()));
        assert_eq!(present.value(), Some("a"));
        assert_eq!(
            present.coordinate(),
            Some(DTagCoordinate::Unknown("a".to_owned()))
        );

        let missing = DTagSlot::from_event(&event(30023, vec![Tag::parse(["p", "x"]).unwrap()]));
        assert_eq!(missing, DTagSlot::Missing);
        assert_eq!(missing.to_column(), Some(String::new()));
        assert_eq!(missing.value(), Some(""));

        let empty = DTagSlot::from_event(&event(30023, vec![Tag::parse(["d", ""]).unwrap()]));
        assert_eq!(empty, DTagSlot::Present(String::new()));
        assert_eq!(empty.to_column(), Some(String::new()));

        let plain = DTagSlot::from_event(&event(1, vec![Tag::parse(["d", "a"]).unwrap()]));
        assert_eq!(plain, DTagSlot::NotParameterized);
        assert_eq!(plain.to_column(), None);
        assert_eq!(plain.value(), None);
        assert_eq!(plain.coordinate(), None);
    }

    #[test]
    fn slot_takes_the_first_d_tag() {
        let with_two = event(
            30023,
            vec![
                Tag::parse(["d", "first"]).unwrap(),
                Tag::parse(["d", "second"]).unwrap(),
            ],
        );
        assert_eq!(
            DTagSlot::from_event(&with_two),
            DTagSlot::Present("first".to_owned())
        );
    }
}
