//! Public workspace marker: who may see an owner's agent activity in a channel.
//!
//! An owner makes a Paseo workspace public by adding one
//! `["buzz-activity", "channel"]` tag to their own kind `30621` workspace
//! record. An owner is a *public owner in channel C* only when every valid
//! workspace of theirs bound to C carries the tag. Everything else is private:
//! a missing tag, another value, two tags, a gateway-signed record, or no
//! record at all. Two records that disagree make the owner private.
//!
//! Every reader (the harness, the CLI, the Paseo panels) calls
//! [`is_public_owner`], so they all apply one rule. See
//! `voltage/paseo-public-workspaces.md`, Decision 1.

use std::collections::BTreeMap;

use buzz_core::kind::KIND_PROJECT;
use nostr::{Event, PublicKey, Tag};
use uuid::Uuid;

/// Tag name of the public marker.
pub const ACTIVITY_TAG: &str = "buzz-activity";
/// The only accepted marker value.
pub const ACTIVITY_CHANNEL: &str = "channel";
/// Tag that names the owner on a workspace a gateway created (#379).
const OWNER_TAG: &str = "buzz-owner";

fn name(tag: &Tag) -> Option<&str> {
    tag.as_slice().first().map(String::as_str)
}

fn values<'a>(tags: &'a [Tag], key: &'a str) -> impl Iterator<Item = &'a Tag> + 'a {
    tags.iter().filter(move |t| name(t) == Some(key))
}

/// Whether `tags` carry exactly one `["buzz-activity", "channel"]` tag and no
/// other `buzz-activity` tag.
pub fn activity_marked(tags: &[Tag]) -> bool {
    let marks: Vec<_> = values(tags, ACTIVITY_TAG).collect();
    matches!(marks.as_slice(), [tag] if tag.as_slice() == [ACTIVITY_TAG, ACTIVITY_CHANNEL])
}

/// Whether `event` is a valid Paseo workspace record: kind `30621`, a valid
/// signature and project envelope, exactly one workspace marker, and no NIP-OA
/// `auth` tag.
fn valid_workspace(event: &Event) -> bool {
    let tags: Vec<Tag> = event.tags.iter().cloned().collect();
    u32::from(event.kind.as_u16()) == KIND_PROJECT
        && event.verify().is_ok()
        && crate::validate_project_envelope(&tags, &event.content).is_ok()
        && matches!(
            values(&tags, "buzz-paseo").collect::<Vec<_>>().as_slice(),
            [tag] if tag.as_slice() == ["buzz-paseo", "workspace"]
        )
        && values(&tags, "auth").next().is_none()
}

/// The channel a workspace record is bound to, when it names exactly one.
fn bound_channel(event: &Event) -> Option<Uuid> {
    let tags: Vec<Tag> = event.tags.iter().cloned().collect();
    match values(&tags, "buzz-channel").collect::<Vec<_>>().as_slice() {
        [tag] => tag.as_slice().get(1).and_then(|v| Uuid::parse_str(v).ok()),
        _ => None,
    }
}

/// Whether `event` names `owner` as the owner it was written for: signed by
/// the owner with no `buzz-owner` tag, or signed by another key with a
/// `buzz-owner` tag naming the owner (a gateway-signed workspace).
fn written_for(event: &Event, owner: &PublicKey) -> bool {
    let tags: Vec<Tag> = event.tags.iter().cloned().collect();
    let owners: Vec<_> = values(&tags, OWNER_TAG).collect();
    if event.pubkey == *owner {
        owners.is_empty()
    } else {
        owners
            .iter()
            .any(|t| t.as_slice().get(1).map(String::as_str) == Some(owner.to_hex().as_str()))
    }
}

/// Record-level marker: whether this one record is owner-signed (no
/// `buzz-owner` tag) and carries exactly one `["buzz-activity", "channel"]`.
/// Whether its owner is public in a channel also depends on their other
/// records there; use [`is_public_owner`] for that.
pub fn record_activity(event: &Event) -> bool {
    let tags: Vec<Tag> = event.tags.iter().cloned().collect();
    values(&tags, OWNER_TAG).next().is_none() && activity_marked(&tags)
}

/// The gateways whose `30621` records can bind `owner`'s activity: every
/// gateway named by one of the owner's own kind `30181` delegation heads.
/// Pass these, plus the owner, as the authors of the strong workspace read.
pub fn granted_gateways(owner: PublicKey, heads: &[Event]) -> Vec<PublicKey> {
    let mut gateways: Vec<PublicKey> = heads
        .iter()
        .filter(|head| head.pubkey == owner)
        .filter_map(|head| crate::gateway::Delegation::parse(head).ok())
        .map(|(delegation, _)| delegation.gateway)
        .collect();
    gateways.sort_by_key(PublicKey::to_hex);
    gateways.dedup();
    gateways
}

/// Decide whether `owner` is a public owner in `channel`.
///
/// `events` are kind `30621` records read with strong consistency: the
/// owner's own records, plus the records of every gateway the owner has
/// granted (its kind `30181` heads). This function does not check gateway
/// trust; a caller that passes other keys' records can only make the owner
/// private, never public. Events of
/// other kinds or for other owners are ignored. The newest head of each
/// (signer, `d`) coordinate is chosen before validation, as the CLI reader
/// does, so an invalid replacement never revives an older public record.
///
/// Returns `true` only when at least one valid workspace bound to `channel`
/// exists and every such workspace is owner-signed and carries
/// [`activity_marked`] tags. Callers must treat a failed read as private.
pub fn is_public_owner(owner: &PublicKey, channel: Uuid, events: &[Event]) -> bool {
    let mut heads: BTreeMap<(String, String), &Event> = BTreeMap::new();
    for event in events {
        if u32::from(event.kind.as_u16()) != KIND_PROJECT || !written_for(event, owner) {
            continue;
        }
        let tags: Vec<Tag> = event.tags.iter().cloned().collect();
        let slug = values(&tags, "d")
            .next()
            .and_then(|t| t.as_slice().get(1).cloned())
            .unwrap_or_default();
        let coordinate = (event.pubkey.to_hex(), slug);
        if heads.get(&coordinate).is_none_or(|head| {
            (event.created_at, std::cmp::Reverse(event.id))
                > (head.created_at, std::cmp::Reverse(head.id))
        }) {
            heads.insert(coordinate, event);
        }
    }
    let bound: Vec<&Event> = heads
        .into_values()
        .filter(|e| valid_workspace(e) && bound_channel(e) == Some(channel))
        .collect();
    !bound.is_empty()
        && bound
            .iter()
            .all(|e| e.pubkey == *owner && record_activity(e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Timestamp};

    fn record(keys: &Keys, slug: &str, channel: Uuid, extra: &[&[&str]], at: u64) -> Event {
        let mut tags = vec![
            Tag::parse(["d", slug]).unwrap(),
            Tag::parse(["buzz-paseo", "workspace"]).unwrap(),
            Tag::parse(["buzz-channel", &channel.to_string()]).unwrap(),
            Tag::parse(["buzz-visibility", "unlisted"]).unwrap(),
        ];
        for tag in extra {
            tags.push(Tag::parse(tag.iter().copied()).unwrap());
        }
        EventBuilder::new(Kind::Custom(KIND_PROJECT as u16), "")
            .tags(tags)
            .custom_created_at(Timestamp::from(at))
            .sign_with_keys(keys)
            .unwrap()
    }

    const PUBLIC: &[&str] = &["buzz-activity", "channel"];

    #[test]
    fn one_marked_owner_record_is_public() {
        let owner = Keys::generate();
        let c = Uuid::new_v4();
        let events = [record(&owner, "a", c, &[PUBLIC], 10)];
        assert!(is_public_owner(&owner.public_key(), c, &events));
        // Bound to another channel: no record in this one, so private.
        assert!(!is_public_owner(
            &owner.public_key(),
            Uuid::new_v4(),
            &events
        ));
    }

    #[test]
    fn no_record_or_unmarked_record_is_private() {
        let owner = Keys::generate();
        let c = Uuid::new_v4();
        assert!(!is_public_owner(&owner.public_key(), c, &[]));
        let events = [record(&owner, "a", c, &[], 10)];
        assert!(!is_public_owner(&owner.public_key(), c, &events));
    }

    #[test]
    fn conflicting_records_make_the_owner_private() {
        let owner = Keys::generate();
        let c = Uuid::new_v4();
        let events = [
            record(&owner, "a", c, &[PUBLIC], 10),
            record(&owner, "b", c, &[], 10),
        ];
        assert!(!is_public_owner(&owner.public_key(), c, &events));
    }

    #[test]
    fn other_values_and_two_tags_are_private() {
        let owner = Keys::generate();
        let c = Uuid::new_v4();
        for extra in [
            vec![&["buzz-activity", "public"][..]],
            vec![&["buzz-activity"][..]],
            vec![PUBLIC, PUBLIC],
            vec![PUBLIC, &["buzz-activity", "private"][..]],
            vec![&["buzz-activity", "channel", "extra"][..]],
        ] {
            let events = [record(&owner, "a", c, &extra, 10)];
            assert!(
                !is_public_owner(&owner.public_key(), c, &events),
                "{extra:?} must be private"
            );
        }
    }

    #[test]
    fn gateway_signed_record_makes_the_owner_private() {
        let owner = Keys::generate();
        let gateway = Keys::generate();
        let c = Uuid::new_v4();
        let owner_hex = owner.public_key().to_hex();
        let gateway_record = record(
            &gateway,
            "g",
            c,
            &[PUBLIC, &["buzz-owner", owner_hex.as_str()]],
            10,
        );
        // Alone, a gateway-signed record is never public.
        assert!(!is_public_owner(
            &owner.public_key(),
            c,
            std::slice::from_ref(&gateway_record)
        ));
        // Next to a public owner record, it keeps the owner private.
        let events = [record(&owner, "a", c, &[PUBLIC], 10), gateway_record];
        assert!(!is_public_owner(&owner.public_key(), c, &events));
    }

    #[test]
    fn newest_head_wins_before_validation() {
        let owner = Keys::generate();
        let c = Uuid::new_v4();
        // A newer head without the tag replaces an older public one.
        let events = [
            record(&owner, "a", c, &[PUBLIC], 10),
            record(&owner, "a", c, &[], 11),
        ];
        assert!(!is_public_owner(&owner.public_key(), c, &events));
        // A newer public head replaces an older private one.
        let events = [
            record(&owner, "a", c, &[], 10),
            record(&owner, "a", c, &[PUBLIC], 11),
        ];
        assert!(is_public_owner(&owner.public_key(), c, &events));
        // A newer, invalid head (agent record) does not revive the old one.
        let events = [
            record(&owner, "a", c, &[PUBLIC], 10),
            record(&owner, "a", c, &[PUBLIC, &["auth", "x"]], 11),
        ];
        assert!(!is_public_owner(&owner.public_key(), c, &events));
    }

    #[test]
    fn another_signer_without_owner_tag_is_ignored() {
        let owner = Keys::generate();
        let stranger = Keys::generate();
        let c = Uuid::new_v4();
        let events = [
            record(&owner, "a", c, &[PUBLIC], 10),
            record(&stranger, "b", c, &[], 10),
        ];
        assert!(is_public_owner(&owner.public_key(), c, &events));
    }

    #[test]
    fn owner_record_with_an_owner_tag_is_not_an_owner_record() {
        let owner = Keys::generate();
        let c = Uuid::new_v4();
        let other = Keys::generate().public_key().to_hex();
        let events = [record(
            &owner,
            "a",
            c,
            &[PUBLIC, &["buzz-owner", other.as_str()]],
            10,
        )];
        assert!(!is_public_owner(&owner.public_key(), c, &events));
    }
}
