//! Typed Nostr tag reads shared by the relay, ingest, and workflow crates.
//!
//! A Nostr tag is a bare array of strings, so every consumer used to re-spell
//! the same test — `tag.as_slice().first() == Some("h")`, or the equivalent
//! `tag.kind().to_string() == "h"` — and then reach for `get(1)` by hand. That
//! shape was copied about sixty times across the relay, and each copy was free
//! to disagree with the others on whether a second `h` tag wins, whether a tag
//! with no value counts, or how long an event id has to be.
//!
//! [`GkTag`] parses one tag into a wrapped-struct enum: each variant owns its
//! own accessors ([`ETag::event_id_hex`] is the only 64-hex check), and the
//! outer enum owns the shared reads ([`GkTag::name`], [`GkTag::value`]).
//! [`GkTags`] puts the iteration rules on an event's [`nostr::Tags`]:
//! `event.tags.gk_first(TagName::H)`, `gk_singleton`, `gk_values`, `gk_last`.
//!
//! Parsing never rejects a tag: an unmodelled name becomes [`GkTag::Other`],
//! and a malformed value of a modelled name makes that variant's typed
//! accessor return `None` while [`GkTag::value`] still reports it verbatim.
//! Nothing here validates on the way in, so swapping a hand-rolled scan for a
//! `GkTag` read cannot change which events the relay accepts.

use nostr::{PublicKey, Tag, Tags};
use uuid::Uuid;

/// The element of `parts` at `index`, as a string slice.
fn part(parts: &[String], index: usize) -> Option<&str> {
    parts.get(index).map(String::as_str)
}

/// A tag name — the first element of a tag array.
///
/// Names are matched byte-for-byte, so `TagName::Other("H")` never matches an
/// `h` tag. Equality compares the wire name, so `TagName::Other("h")` and
/// [`TagName::H`] are the same name.
#[derive(Debug, Clone, Copy)]
pub enum TagName<'a> {
    /// NIP-29 `h` — the channel an event belongs to.
    H,
    /// NIP-01 `e` — a reference to another event.
    E,
    /// NIP-01 `p` — a reference to a pubkey.
    P,
    /// NIP-01 `a` — an addressable-event coordinate.
    A,
    /// NIP-33 `d` — a replaceable event's identifier.
    D,
    /// Buzz `actor` — the real author of a relay-signed event.
    Actor,
    /// Any other name, kept verbatim.
    Other(&'a str),
}

impl<'a> TagName<'a> {
    /// The name as it appears on the wire.
    pub const fn as_str(&self) -> &'a str {
        match *self {
            Self::H => "h",
            Self::E => "e",
            Self::P => "p",
            Self::A => "a",
            Self::D => "d",
            Self::Actor => "actor",
            Self::Other(name) => name,
        }
    }
}

impl<'a> From<&'a str> for TagName<'a> {
    fn from(name: &'a str) -> Self {
        match name {
            "h" => Self::H,
            "e" => Self::E,
            "p" => Self::P,
            "a" => Self::A,
            "d" => Self::D,
            "actor" => Self::Actor,
            other => Self::Other(other),
        }
    }
}

impl PartialEq for TagName<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for TagName<'_> {}

/// The NIP-10 marker an `e` tag carries in its fourth element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventMarker<'a> {
    /// `root` — the thread root.
    Root,
    /// `reply` — the direct parent.
    Reply,
    /// `mention` — a quoted event.
    Mention,
    /// Any other marker, kept verbatim.
    Other(&'a str),
}

impl<'a> EventMarker<'a> {
    /// The marker as it appears on the wire.
    pub const fn as_str(&self) -> &'a str {
        match *self {
            Self::Root => "root",
            Self::Reply => "reply",
            Self::Mention => "mention",
            Self::Other(marker) => marker,
        }
    }
}

impl<'a> From<&'a str> for EventMarker<'a> {
    fn from(marker: &'a str) -> Self {
        match marker {
            "root" => Self::Root,
            "reply" => Self::Reply,
            "mention" => Self::Mention,
            other => Self::Other(other),
        }
    }
}

/// The `kind:pubkey:identifier` coordinate an `a` tag's value spells.
///
/// Fields are kept verbatim: the kind is not parsed as a number and the pubkey
/// is not validated as hex, because consumers disagree on what a malformed
/// field means (some reject, some record it as malformed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Coordinate<'a> {
    /// The kind field, verbatim.
    pub kind: &'a str,
    /// The author pubkey field, verbatim.
    pub pubkey_hex: &'a str,
    /// The `d` identifier field, absent when the value names only two fields.
    pub identifier: Option<&'a str>,
}

/// A NIP-29 `h` tag — the channel an event belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HTag<'a> {
    parts: &'a [String],
}

impl<'a> HTag<'a> {
    /// The tag's value, verbatim.
    pub fn value(self) -> Option<&'a str> {
        part(self.parts, 1)
    }

    /// The channel id, when the value parses as a UUID in any form `uuid`
    /// accepts (braced, unhyphenated, `urn:uuid:`, mixed case).
    pub fn channel_id(self) -> Option<Uuid> {
        self.value()?.parse::<Uuid>().ok()
    }

    /// The channel id, only when the value is the canonical lowercase
    /// hyphenated form that a `#h` subscription filter would match.
    pub fn canonical_channel_id(self) -> Option<Uuid> {
        let value = self.value()?;
        let id = value.parse::<Uuid>().ok()?;
        (value == id.to_string()).then_some(id)
    }
}

/// A NIP-01 `e` tag — a reference to another event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ETag<'a> {
    parts: &'a [String],
}

impl<'a> ETag<'a> {
    /// The tag's value, verbatim, however malformed.
    pub fn value(self) -> Option<&'a str> {
        part(self.parts, 1)
    }

    /// The referenced event id, only when the value is exactly 64 ASCII-hex
    /// characters. This is the single home of that check: an `e` tag whose
    /// value is a channel UUID, or truncated, or has trailing junk, is not an
    /// event link and reads as `None` here.
    pub fn event_id_hex(self) -> Option<&'a str> {
        let value = self.value()?;
        (value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(value)
    }

    /// The relay hint in the third element, when present and non-empty.
    pub fn relay_hint(self) -> Option<&'a str> {
        let hint = part(self.parts, 2)?;
        (!hint.is_empty()).then_some(hint)
    }

    /// The NIP-10 marker in the fourth element, when present.
    pub fn marker(self) -> Option<EventMarker<'a>> {
        part(self.parts, 3).map(EventMarker::from)
    }
}

/// A NIP-01 `p` tag — a reference to a pubkey.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PTag<'a> {
    parts: &'a [String],
}

impl<'a> PTag<'a> {
    /// The tag's value, verbatim.
    pub fn value(self) -> Option<&'a str> {
        part(self.parts, 1)
    }

    /// The referenced pubkey hex, verbatim and unvalidated — callers that
    /// decode it themselves keep their own error for a bad one.
    pub fn pubkey_hex(self) -> Option<&'a str> {
        self.value()
    }

    /// The referenced pubkey, only when the value is a valid hex public key.
    pub fn public_key(self) -> Option<PublicKey> {
        PublicKey::from_hex(self.value()?).ok()
    }

    /// The relay hint in the third element, when present and non-empty.
    pub fn relay_hint(self) -> Option<&'a str> {
        let hint = part(self.parts, 2)?;
        (!hint.is_empty()).then_some(hint)
    }

    /// The petname or marker in the fourth element, verbatim.
    pub fn marker(self) -> Option<&'a str> {
        part(self.parts, 3)
    }
}

/// A NIP-01 `a` tag — an addressable-event coordinate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ATag<'a> {
    parts: &'a [String],
}

impl<'a> ATag<'a> {
    /// The tag's value, verbatim.
    pub fn value(self) -> Option<&'a str> {
        part(self.parts, 1)
    }

    /// Whether the tag has the two or three elements NIP-01's `a` grammar
    /// allows: a one-element tag names no coordinate, and a fourth element has
    /// no defined meaning.
    pub fn has_coordinate_arity(self) -> bool {
        (2..=3).contains(&self.parts.len())
    }

    /// The coordinate fields, when the value names at least `kind:pubkey`.
    pub fn coordinate(self) -> Option<Coordinate<'a>> {
        let mut fields = self.value()?.splitn(3, ':');
        let kind = fields.next()?;
        let pubkey_hex = fields.next()?;
        Some(Coordinate {
            kind,
            pubkey_hex,
            identifier: fields.next(),
        })
    }
}

/// A NIP-33 `d` tag — a replaceable event's identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DTag<'a> {
    parts: &'a [String],
}

impl<'a> DTag<'a> {
    /// The tag's value, verbatim.
    pub fn value(self) -> Option<&'a str> {
        part(self.parts, 1)
    }

    /// The identifier, verbatim. Its grammar belongs to the consumer that
    /// defined it, not to this module.
    pub fn identifier(self) -> Option<&'a str> {
        self.value()
    }
}

/// A Buzz `actor` tag — the real author of a relay-signed event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActorTag<'a> {
    parts: &'a [String],
}

impl<'a> ActorTag<'a> {
    /// The tag's value, verbatim.
    pub fn value(self) -> Option<&'a str> {
        part(self.parts, 1)
    }

    /// The actor's pubkey hex, verbatim and unvalidated.
    pub fn pubkey_hex(self) -> Option<&'a str> {
        self.value()
    }

    /// The actor's pubkey, only when the value is a valid hex public key.
    pub fn public_key(self) -> Option<PublicKey> {
        PublicKey::from_hex(self.value()?).ok()
    }
}

/// A tag this module does not model, kept verbatim so an unknown name never
/// fails to parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OtherTag<'a> {
    parts: &'a [String],
}

impl<'a> OtherTag<'a> {
    /// The tag's name, or `""` for an empty tag array.
    pub fn name(self) -> &'a str {
        part(self.parts, 0).unwrap_or_default()
    }

    /// The tag's value, verbatim.
    pub fn value(self) -> Option<&'a str> {
        part(self.parts, 1)
    }
}

/// One parsed tag, borrowed from the event that carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GkTag<'a> {
    /// A NIP-29 `h` tag.
    H(HTag<'a>),
    /// A NIP-01 `e` tag.
    E(ETag<'a>),
    /// A NIP-01 `p` tag.
    P(PTag<'a>),
    /// A NIP-01 `a` tag.
    A(ATag<'a>),
    /// A NIP-33 `d` tag.
    D(DTag<'a>),
    /// A Buzz `actor` tag.
    Actor(ActorTag<'a>),
    /// Any other tag.
    Other(OtherTag<'a>),
}

impl<'a> GkTag<'a> {
    /// Parse one tag. Never fails: an unmodelled name becomes
    /// [`GkTag::Other`].
    pub fn parse(tag: &'a Tag) -> Self {
        Self::from_parts(tag.as_slice())
    }

    /// Parse one tag held as raw string parts, for consumers that decoded the
    /// `tags` array themselves rather than holding a [`nostr::Tag`].
    pub fn from_parts(parts: &'a [String]) -> Self {
        match part(parts, 0) {
            Some("h") => Self::H(HTag { parts }),
            Some("e") => Self::E(ETag { parts }),
            Some("p") => Self::P(PTag { parts }),
            Some("a") => Self::A(ATag { parts }),
            Some("d") => Self::D(DTag { parts }),
            Some("actor") => Self::Actor(ActorTag { parts }),
            _ => Self::Other(OtherTag { parts }),
        }
    }

    /// The tag's raw elements, name first.
    pub fn parts(self) -> &'a [String] {
        match self {
            Self::H(tag) => tag.parts,
            Self::E(tag) => tag.parts,
            Self::P(tag) => tag.parts,
            Self::A(tag) => tag.parts,
            Self::D(tag) => tag.parts,
            Self::Actor(tag) => tag.parts,
            Self::Other(tag) => tag.parts,
        }
    }

    /// The tag's name, or `""` for an empty tag array.
    pub fn name(self) -> &'a str {
        part(self.parts(), 0).unwrap_or_default()
    }

    /// The tag's name as a [`TagName`].
    pub fn tag_name(self) -> TagName<'a> {
        TagName::from(self.name())
    }

    /// The tag's value — its second element — verbatim, whatever its name.
    pub fn value(self) -> Option<&'a str> {
        part(self.parts(), 1)
    }

    /// The tag's value, only when the tag is exactly `[name, value]`.
    ///
    /// A tag with extra elements reads as `None`: callers that fix a tag's
    /// shape must not let a writer park unread data after the value.
    pub fn exact_value(self) -> Option<&'a str> {
        match self.parts() {
            [_, value] => Some(value),
            _ => None,
        }
    }

    /// The referenced event id, for an `e` tag with a valid 64-hex value.
    pub fn event_id_hex(self) -> Option<&'a str> {
        match self {
            Self::E(tag) => tag.event_id_hex(),
            _ => None,
        }
    }

    /// The channel id, for an `h` tag whose value parses as a UUID.
    pub fn channel_id(self) -> Option<Uuid> {
        match self {
            Self::H(tag) => tag.channel_id(),
            _ => None,
        }
    }

    /// The identifier, for a `d` tag.
    pub fn identifier(self) -> Option<&'a str> {
        match self {
            Self::D(tag) => tag.identifier(),
            _ => None,
        }
    }

    /// The pubkey hex, for a `p` or `actor` tag, verbatim and unvalidated.
    pub fn pubkey_hex(self) -> Option<&'a str> {
        match self {
            Self::P(tag) => tag.pubkey_hex(),
            Self::Actor(tag) => tag.pubkey_hex(),
            _ => None,
        }
    }

    /// The parsed public key of a `p` or `actor` tag.
    pub fn public_key(self) -> Option<PublicKey> {
        match self {
            Self::P(tag) => tag.public_key(),
            Self::Actor(tag) => tag.public_key(),
            _ => None,
        }
    }

    /// The coordinate, for an `a` tag whose value names at least
    /// `kind:pubkey`.
    pub fn coordinate(self) -> Option<Coordinate<'a>> {
        match self {
            Self::A(tag) => tag.coordinate(),
            _ => None,
        }
    }
}

/// Typed reads over an event's tags.
///
/// One definition of "the first `h` tag", "the only `d` tag", and "every `p`
/// value", so consumers cannot drift on first-match versus last-match or on
/// whether a tag with no value counts.
pub trait GkTags {
    /// Every tag named `name`, parsed, in wire order.
    fn gk_all<'a>(&'a self, name: TagName<'a>) -> impl DoubleEndedIterator<Item = GkTag<'a>>;

    /// The first tag named `name`, whatever it carries.
    fn gk_first<'a>(&'a self, name: TagName<'a>) -> Option<GkTag<'a>> {
        self.gk_all(name).next()
    }

    /// The last tag named `name`, whatever it carries.
    fn gk_last<'a>(&'a self, name: TagName<'a>) -> Option<GkTag<'a>> {
        self.gk_all(name).next_back()
    }

    /// The value of the only tag named `name`, if it has exactly two elements.
    fn gk_singleton<'a>(&'a self, name: TagName<'a>) -> Option<&'a str> {
        let mut found = self.gk_all(name);
        let tag = found.next()?;
        if found.next().is_some() {
            return None;
        }
        tag.exact_value()
    }

    /// The value of every tag named `name` that carries one, in wire order.
    fn gk_values<'a>(&'a self, name: TagName<'a>) -> impl DoubleEndedIterator<Item = &'a str> {
        self.gk_all(name).filter_map(GkTag::value)
    }

    /// The first value carried by a tag named `name`.
    ///
    /// A tag named `name` with no value is skipped rather than answering
    /// `None`, matching the `find_map(|t| t.content())` scans this replaces.
    fn gk_first_value<'a>(&'a self, name: TagName<'a>) -> Option<&'a str> {
        self.gk_values(name).next()
    }

    /// How many tags are named `name`, whatever they carry.
    fn gk_count<'a>(&'a self, name: TagName<'a>) -> usize {
        self.gk_all(name).count()
    }

    /// Whether any tag is named `name`.
    fn gk_has<'a>(&'a self, name: TagName<'a>) -> bool {
        self.gk_all(name).next().is_some()
    }

    /// The first `e` tag carrying a valid 64-hex event id, skipping `e` tags
    /// whose value is not one.
    fn gk_first_event_id(&self) -> Option<&str> {
        self.gk_all(TagName::E).find_map(GkTag::event_id_hex)
    }

    /// The last `e` tag carrying a valid 64-hex event id — NIP-25's direct
    /// target, where earlier `e` tags may name thread roots.
    fn gk_last_event_id(&self) -> Option<&str> {
        self.gk_all(TagName::E).rev().find_map(GkTag::event_id_hex)
    }
}

impl GkTags for Tags {
    fn gk_all<'a>(&'a self, name: TagName<'a>) -> impl DoubleEndedIterator<Item = GkTag<'a>> {
        self.iter()
            .map(GkTag::parse)
            .filter(move |tag| tag.name() == name.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(raw: &[&[&str]]) -> Tags {
        Tags::from_list(
            raw.iter()
                .map(|parts| Tag::parse(parts.iter().copied()).expect("tag parses"))
                .collect(),
        )
    }

    fn parts(raw: &[&str]) -> Vec<String> {
        raw.iter().map(|part| (*part).to_string()).collect()
    }

    fn event_id() -> String {
        "a".repeat(64)
    }

    #[test]
    fn parsed_tags_keep_their_wire_arrays() {
        let wire = concat!(
            r#"[["h","H"],["e","E","","reply"],["p","P"],["a","1:P:d"],"#,
            r#"["d",""],["actor","P"],["H"],["é","値"]]"#,
        );
        let tags: Vec<Tag> = serde_json::from_str(wire).expect("wire tags");
        let parts: Vec<_> = tags.iter().map(GkTag::parse).map(GkTag::parts).collect();
        assert_eq!(serde_json::to_string(&parts).expect("serialize tags"), wire);
    }

    // --- GkTag::parse / from_parts -----------------------------------------

    #[test]
    fn known_names_parse_to_their_variants() {
        let raw = [
            (parts(&["h", "x"]), "h"),
            (parts(&["e", "x"]), "e"),
            (parts(&["p", "x"]), "p"),
            (parts(&["a", "x"]), "a"),
            (parts(&["d", "x"]), "d"),
            (parts(&["actor", "x"]), "actor"),
        ];
        for (tag, name) in &raw {
            let parsed = GkTag::from_parts(tag);
            assert_eq!(parsed.name(), *name);
            assert_eq!(parsed.tag_name(), TagName::from(*name));
            assert!(!matches!(parsed, GkTag::Other(_)), "{name} must be typed");
        }
    }

    #[test]
    fn unknown_name_parses_as_other_and_never_fails() {
        let tag = parts(&["buzz:workflow", "1"]);
        let parsed = GkTag::from_parts(&tag);
        assert!(matches!(parsed, GkTag::Other(_)));
        assert_eq!(parsed.name(), "buzz:workflow");
        assert_eq!(parsed.value(), Some("1"));
        assert_eq!(parsed.tag_name(), TagName::Other("buzz:workflow"));
    }

    #[test]
    fn upper_case_name_is_a_different_name() {
        // Tag names are matched byte-for-byte: an `H` tag is not an `h` tag,
        // exactly as `first() == Some("h")` behaved.
        let tag = parts(&["H", "x"]);
        let parsed = GkTag::from_parts(&tag);
        assert!(matches!(parsed, GkTag::Other(_)));
        assert_ne!(parsed.tag_name(), TagName::H);
        assert_eq!(parsed.channel_id(), None);
    }

    #[test]
    fn unicode_name_parses_as_other() {
        let tag = parts(&["é", "x"]);
        let parsed = GkTag::from_parts(&tag);
        assert_eq!(parsed.name(), "é");
        assert_eq!(parsed.value(), Some("x"));
    }

    #[test]
    fn empty_tag_array_has_no_name_and_no_value() {
        let parsed = GkTag::from_parts(&[]);
        assert!(matches!(parsed, GkTag::Other(_)));
        assert_eq!(parsed.name(), "");
        assert_eq!(parsed.value(), None);
        assert_eq!(parsed.exact_value(), None);
    }

    #[test]
    fn name_only_tag_has_no_value() {
        let tag = parts(&["p"]);
        let parsed = GkTag::from_parts(&tag);
        assert!(matches!(parsed, GkTag::P(_)));
        assert_eq!(parsed.value(), None);
        assert_eq!(parsed.exact_value(), None);
        assert_eq!(parsed.pubkey_hex(), None);
    }

    #[test]
    fn empty_value_is_a_value() {
        let tag = parts(&["d", ""]);
        let parsed = GkTag::from_parts(&tag);
        assert_eq!(parsed.value(), Some(""));
        assert_eq!(parsed.exact_value(), Some(""));
        assert_eq!(parsed.identifier(), Some(""));
    }

    #[test]
    fn exact_value_rejects_extra_elements() {
        let tag = parts(&["h", "x", "extra"]);
        let parsed = GkTag::from_parts(&tag);
        assert_eq!(parsed.value(), Some("x"));
        assert_eq!(parsed.exact_value(), None);
    }

    #[test]
    fn typed_accessors_are_variant_scoped() {
        // A `p` tag never answers an `e` tag's question, and vice versa, so a
        // mis-typed read fails closed instead of borrowing another tag's value.
        let p = parts(&["p", &event_id()]);
        let e = parts(&["e", &event_id()]);
        assert_eq!(GkTag::from_parts(&p).event_id_hex(), None);
        assert_eq!(GkTag::from_parts(&e).pubkey_hex(), None);
        assert_eq!(GkTag::from_parts(&e).identifier(), None);
        assert_eq!(GkTag::from_parts(&e).channel_id(), None);
        assert_eq!(GkTag::from_parts(&e).coordinate(), None);
    }

    // --- TagName -----------------------------------------------------------

    #[test]
    fn tag_name_round_trips_through_its_wire_form() {
        for name in ["h", "e", "p", "a", "d", "actor", "auth", "nonce", ""] {
            assert_eq!(TagName::from(name).as_str(), name);
        }
    }

    #[test]
    fn tag_name_equality_compares_the_wire_name() {
        assert_eq!(TagName::Other("h"), TagName::H);
        assert_eq!(TagName::H, TagName::from("h"));
        assert_ne!(TagName::Other("H"), TagName::H);
        assert_ne!(TagName::H, TagName::E);
    }

    // --- ETag --------------------------------------------------------------

    #[test]
    fn event_id_hex_accepts_exactly_sixty_four_hex_characters() {
        let tag = parts(&["e", &event_id()]);
        assert_eq!(GkTag::from_parts(&tag).event_id_hex(), Some(&*event_id()));
        let upper = parts(&["e", &"A".repeat(64)]);
        // Uppercase hex is still hex: `is_ascii_hexdigit` accepted it before.
        assert_eq!(
            GkTag::from_parts(&upper).event_id_hex(),
            Some("A".repeat(64).as_str())
        );
    }

    #[test]
    fn event_id_hex_rejects_every_other_shape() {
        for value in [
            String::new(),
            "a".repeat(63),
            "a".repeat(65),
            format!("{} ", "a".repeat(63)),
            "g".repeat(64),
            "é".repeat(64),
            "2f6a1b3c-0000-4000-8000-000000000000".to_string(),
        ] {
            let tag = parts(&["e", &value]);
            assert_eq!(
                GkTag::from_parts(&tag).event_id_hex(),
                None,
                "must reject {value:?}"
            );
        }
    }

    #[test]
    fn e_tag_relay_hint_and_marker_read_their_own_slots() {
        let tag = parts(&["e", &event_id(), "wss://relay", "reply"]);
        let GkTag::E(parsed) = GkTag::from_parts(&tag) else {
            panic!("e tag");
        };
        assert_eq!(parsed.relay_hint(), Some("wss://relay"));
        assert_eq!(parsed.marker(), Some(EventMarker::Reply));

        let blank = parts(&["e", &event_id(), "", "mention"]);
        let GkTag::E(parsed) = GkTag::from_parts(&blank) else {
            panic!("e tag");
        };
        assert_eq!(parsed.relay_hint(), None);
        assert_eq!(parsed.marker(), Some(EventMarker::Mention));

        let bare = parts(&["e", &event_id()]);
        let GkTag::E(parsed) = GkTag::from_parts(&bare) else {
            panic!("e tag");
        };
        assert_eq!(parsed.relay_hint(), None);
        assert_eq!(parsed.marker(), None);
    }

    #[test]
    fn event_marker_round_trips_and_keeps_unknown_markers() {
        for marker in ["root", "reply", "mention", "quote", ""] {
            assert_eq!(EventMarker::from(marker).as_str(), marker);
        }
        assert_eq!(EventMarker::from("quote"), EventMarker::Other("quote"));
    }

    // --- HTag --------------------------------------------------------------

    #[test]
    fn h_tag_channel_id_parses_and_canonical_form_is_stricter() {
        let canonical = "2f6a1b3c-0000-4000-8000-000000000000";
        let tag = parts(&["h", canonical]);
        let GkTag::H(parsed) = GkTag::from_parts(&tag) else {
            panic!("h tag");
        };
        assert_eq!(parsed.channel_id(), Uuid::parse_str(canonical).ok());
        assert_eq!(
            parsed.canonical_channel_id(),
            Uuid::parse_str(canonical).ok()
        );

        for non_canonical in [
            "2F6A1B3C-0000-4000-8000-000000000000",
            "{2f6a1b3c-0000-4000-8000-000000000000}",
            "urn:uuid:2f6a1b3c-0000-4000-8000-000000000000",
            "2f6a1b3c000040008000000000000000",
        ] {
            let tag = parts(&["h", non_canonical]);
            let GkTag::H(parsed) = GkTag::from_parts(&tag) else {
                panic!("h tag");
            };
            assert!(parsed.channel_id().is_some(), "{non_canonical} parses");
            assert_eq!(parsed.canonical_channel_id(), None, "{non_canonical}");
        }
    }

    #[test]
    fn h_tag_rejects_a_value_that_is_not_a_uuid() {
        for value in ["", "not-a-uuid", "2f6a1b3c-0000-4000-8000-000000000000x"] {
            let tag = parts(&["h", value]);
            assert_eq!(GkTag::from_parts(&tag).channel_id(), None, "{value:?}");
        }
    }

    // --- ATag --------------------------------------------------------------

    #[test]
    fn a_tag_coordinate_splits_into_at_most_three_fields() {
        let key = "b".repeat(64);
        let tag = parts(&["a", &format!("30180:{key}:agent:chan")]);
        let coordinate = GkTag::from_parts(&tag).coordinate().expect("coordinate");
        assert_eq!(coordinate.kind, "30180");
        assert_eq!(coordinate.pubkey_hex, key.as_str());
        // The identifier keeps its own colons: only the first two split.
        assert_eq!(coordinate.identifier, Some("agent:chan"));
    }

    #[test]
    fn a_tag_coordinate_allows_a_missing_identifier_but_not_a_missing_pubkey() {
        let two = parts(&["a", "30180:abc"]);
        let coordinate = GkTag::from_parts(&two).coordinate().expect("coordinate");
        assert_eq!(coordinate.identifier, None);

        for value in ["", "30180"] {
            let tag = parts(&["a", value]);
            assert_eq!(GkTag::from_parts(&tag).coordinate(), None, "{value:?}");
        }
        assert_eq!(GkTag::from_parts(&parts(&["a"])).coordinate(), None);
    }

    #[test]
    fn a_tag_arity_matches_nip01_grammar() {
        let arity = |raw: &[&str]| {
            let tag = parts(raw);
            let GkTag::A(parsed) = GkTag::from_parts(&tag) else {
                panic!("a tag");
            };
            parsed.has_coordinate_arity()
        };
        assert!(!arity(&["a"]));
        assert!(arity(&["a", "30180:abc"]));
        assert!(arity(&["a", "30180:abc", "wss://relay"]));
        assert!(!arity(&["a", "30180:abc", "wss://relay", "extra"]));
    }

    // --- PTag / ActorTag ---------------------------------------------------

    #[test]
    fn pubkey_accessors_keep_the_raw_hex_and_validate_separately() {
        let keys = nostr::Keys::generate();
        let hex = keys.public_key().to_hex();
        for name in ["p", "actor"] {
            let tag = parts(&[name, &hex]);
            let parsed = GkTag::from_parts(&tag);
            assert_eq!(parsed.pubkey_hex(), Some(hex.as_str()));
            assert_eq!(parsed.public_key(), Some(keys.public_key()));
            for value in ["", "abc", "not-hex", "値", &format!("{hex}x")] {
                let tag = parts(&[name, value]);
                assert_eq!(GkTag::from_parts(&tag).public_key(), None, "{value:?}");
            }
        }

        let bad = parts(&["p", "not-hex"]);
        let GkTag::P(parsed) = GkTag::from_parts(&bad) else {
            panic!("p tag");
        };
        assert_eq!(parsed.pubkey_hex(), Some("not-hex"));
        assert_eq!(parsed.public_key(), None);
    }

    // --- GkTags ------------------------------------------------------------

    #[test]
    fn gk_first_and_gk_last_pick_opposite_ends() {
        let t = tags(&[&["e", &event_id()], &["h", "chan"], &["e", &"b".repeat(64)]]);
        assert_eq!(
            t.gk_first(TagName::E).and_then(GkTag::value),
            Some(&*event_id())
        );
        assert_eq!(
            t.gk_last(TagName::E).and_then(GkTag::value),
            Some("b".repeat(64).as_str())
        );
        assert_eq!(t.gk_count(TagName::E), 2);
        assert!(t.gk_has(TagName::H));
        assert!(!t.gk_has(TagName::P));
    }

    #[test]
    fn missing_tag_reads_as_none_everywhere() {
        let t = tags(&[&["h", "chan"]]);
        assert_eq!(t.gk_first(TagName::P), None);
        assert_eq!(t.gk_last(TagName::P), None);
        assert_eq!(t.gk_singleton(TagName::P), None);
        assert_eq!(t.gk_first_value(TagName::P), None);
        assert_eq!(t.gk_count(TagName::P), 0);
        assert_eq!(t.gk_first_event_id(), None);
        assert_eq!(t.gk_last_event_id(), None);
    }

    #[test]
    fn gk_singleton_rejects_a_duplicate_tag() {
        let one = tags(&[&["d", "only"], &["h", "chan"]]);
        assert_eq!(one.gk_singleton(TagName::D), Some("only"));

        let two = tags(&[&["d", "first"], &["d", "second"]]);
        assert_eq!(two.gk_singleton(TagName::D), None);
    }

    #[test]
    fn gk_singleton_exact_value_rejects_extra_elements() {
        let padded = tags(&[&["d", "value", "extra"]]);
        assert_eq!(padded.gk_singleton(TagName::D), None);
    }

    #[test]
    fn gk_first_value_skips_a_tag_that_carries_none() {
        let t = tags(&[
            &["actor"],
            &["actor", "real"],
            &["nonce", ""],
            &["nonce", "second"],
        ]);
        assert_eq!(t.gk_first_value(TagName::Actor), Some("real"));
        assert_eq!(t.gk_first_value(TagName::Other("nonce")), Some(""));
    }

    #[test]
    fn gk_values_lists_every_value_in_wire_order() {
        let t = tags(&[&["p", "one"], &["h", "chan"], &["p", "two"]]);
        assert_eq!(t.gk_values(TagName::P).collect::<Vec<_>>(), ["one", "two"]);
    }

    #[test]
    fn event_id_reads_skip_malformed_e_tags_at_both_ends() {
        let t = tags(&[
            &["e", "not-an-id"],
            &["e", &event_id()],
            &["e", &"b".repeat(64)],
            &["e", "also-not-an-id"],
        ]);
        assert_eq!(t.gk_first_event_id(), Some(&*event_id()));
        assert_eq!(t.gk_last_event_id(), Some("b".repeat(64).as_str()));
    }

    // --- parity with the scans this module replaces -------------------------

    #[test]
    fn gk_reads_match_the_hand_rolled_scans_they_replace() {
        let t = tags(&[
            &["h", "chan"],
            &["H", "upper"],
            &["actor"],
            &["actor", "real"],
            &["d", ""],
            &["e", "short"],
            &["e", &event_id()],
            &["p", "one"],
            &["p", "two"],
            &["auth", "{}"],
            &["padded", "value", "extra"],
        ]);

        // first tag named X, then its value
        let old_first_tag_value = |name: &str| {
            t.iter()
                .find(|tag| tag.as_slice().first().map(String::as_str) == Some(name))
                .and_then(|tag| tag.content())
        };
        for name in ["h", "H", "actor", "d", "e", "p", "auth", "missing"] {
            assert_eq!(
                t.gk_first(TagName::from(name)).and_then(GkTag::value),
                old_first_tag_value(name),
                "first {name} tag"
            );
        }

        // first value carried by a tag named X
        let old_first_value = |name: &str| {
            t.iter().find_map(|tag| {
                if tag.as_slice().first().map(String::as_str) == Some(name) {
                    tag.content()
                } else {
                    None
                }
            })
        };
        for name in ["h", "H", "actor", "d", "e", "p", "auth", "missing"] {
            assert_eq!(
                t.gk_first_value(TagName::from(name)),
                old_first_value(name),
                "first {name} value"
            );
        }

        // every value of a tag named X
        let old_values = |name: &str| {
            t.iter()
                .filter_map(|tag| {
                    if tag.kind().to_string() == name {
                        tag.content().map(str::to_string)
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
        };
        for name in ["p", "e", "actor", "missing"] {
            assert_eq!(
                t.gk_values(TagName::from(name))
                    .map(str::to_string)
                    .collect::<Vec<_>>(),
                old_values(name),
                "{name} values"
            );
        }

        // count of tags named X
        let old_count = |name: &str| {
            t.iter()
                .filter(|tag| tag.as_slice().first().map(String::as_str) == Some(name))
                .count()
        };
        for name in ["e", "p", "h", "missing"] {
            assert_eq!(t.gk_count(TagName::from(name)), old_count(name), "{name}");
        }

        // the only tag named X, exactly two elements long
        let old_singleton = |name: &str| {
            let mut values = t
                .iter()
                .filter(|tag| tag.as_slice().first().is_some_and(|key| key == name));
            let value = values.next()?.as_slice();
            match value {
                [_, value] if values.next().is_none() => Some(value.as_str()),
                _ => None,
            }
        };
        for name in ["h", "H", "d", "actor", "p", "auth", "padded", "missing"] {
            assert_eq!(
                t.gk_singleton(TagName::from(name)),
                old_singleton(name),
                "singleton {name}"
            );
        }

        // last `e` tag whose value is a 64-hex event id
        let old_last_event_id = t.iter().rev().find_map(|tag| {
            if tag.kind().to_string() == "e" {
                tag.content()
                    .filter(|v| v.len() == 64 && v.chars().all(|c| c.is_ascii_hexdigit()))
            } else {
                None
            }
        });
        assert_eq!(t.gk_last_event_id(), old_last_event_id);

        // any tag named X
        let old_has = |name: &str| {
            t.iter()
                .any(|tag| tag.as_slice().first().is_some_and(|first| first == name))
        };
        for name in ["auth", "h", "missing"] {
            assert_eq!(t.gk_has(TagName::from(name)), old_has(name), "{name}");
        }
    }
}
