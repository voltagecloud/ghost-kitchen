//! Admission under a version 2 grant's person allowlist.

use super::*;

/// Replace the owner's grant for the fixture agent with a version 2 head.
fn restrict(f: &mut Fixture, people: Vec<PublicKey>) {
    let old = f
        .events
        .iter()
        .position(|e| {
            e.kind.as_u16() == 30180
                && e.pubkey == f.owner.public_key()
                && e.tags
                    .iter()
                    .any(|t| t.as_slice() == ["p", &f.agent.public_key().to_hex()])
        })
        .unwrap();
    f.events[old] = Grant::builder_with_people(f.agent.public_key(), f.channel, true, people)
        .unwrap()
        .custom_created_at(Timestamp::from(100))
        .sign_with_keys(&f.owner)
        .unwrap();
}

/// Give `key` the role `role` in the fixture's roster, or remove it.
fn set_role(f: &mut Fixture, key: PublicKey, role: Option<&str>) {
    let at = f
        .events
        .iter()
        .position(|e| e.kind.as_u16() == 39002)
        .unwrap();
    let mut tags: Vec<Vec<String>> = f.events[at]
        .tags
        .iter()
        .map(|t| t.as_slice().to_vec())
        .filter(|t| !(t[0] == "p" && t[1] == key.to_hex()))
        .collect();
    if let Some(role) = role {
        tags.push(vec!["p".into(), key.to_hex(), "".into(), role.into()]);
    }
    f.events[at] = signed(&f.relay, 39002, tags, "", 100);
}

fn run(f: &Fixture) -> Result<Task, Error> {
    f.check(&f.request, f.owner.public_key(), f.agent.public_key())
}

fn sorted(mut keys: Vec<PublicKey>) -> Vec<PublicKey> {
    keys.sort_by_key(|k| k.to_hex());
    keys
}

#[test]
fn listed_member_is_admitted_and_unlisted_member_is_refused() {
    let mut f = Fixture::new();
    let other = f.other.public_key();
    restrict(&mut f, vec![other]);
    assert!(run(&f).is_ok());
    restrict(&mut f, vec![Keys::generate().public_key()]);
    assert!(matches!(run(&f), Err(Error::Denied(m)) if m.contains("not allowed")));
}

#[test]
fn an_empty_list_admits_only_the_owner() {
    let mut f = Fixture::new();
    restrict(&mut f, vec![]);
    assert!(matches!(run(&f), Err(Error::Denied(_))));
    let own = signed(
        &f.owner,
        9,
        vec![
            vec!["h".into(), f.channel.to_string()],
            vec!["p".into(), f.agent.public_key().to_hex()],
        ],
        "mine",
        101,
    );
    f.events.push(own.clone());
    assert!(f
        .check(&own, f.owner.public_key(), f.agent.public_key())
        .is_ok());
}

#[test]
fn an_absent_list_keeps_every_member_admitted() {
    let f = Fixture::new();
    assert!(run(&f).is_ok());
}

#[test]
fn a_listed_guest_or_removed_member_is_refused() {
    let mut f = Fixture::new();
    let other = f.other.public_key();
    restrict(&mut f, vec![other]);
    set_role(&mut f, other, Some("guest"));
    assert!(run(&f).is_err());
    set_role(&mut f, other, None);
    assert!(run(&f).is_err());
}

#[test]
fn a_return_is_judged_by_the_human_behind_the_work() {
    let mut f = Fixture::new();
    let (agent, peer, other) = (
        f.agent.public_key(),
        f.peer.public_key(),
        f.other.public_key(),
    );
    restrict(&mut f, vec![other]);
    let handoff = task::handoff(&f.request, agent, peer, "please review", 103)
        .unwrap()
        .custom_created_at(Timestamp::from(102))
        .sign_with_keys(&f.agent)
        .unwrap();
    f.events.push(handoff.clone());
    let returned = task::handoff(&handoff, peer, agent, "result", 103)
        .unwrap()
        .custom_created_at(Timestamp::from(103))
        .sign_with_keys(&f.peer)
        .unwrap();
    f.events.push(returned.clone());
    // The peer is not listed, but the person behind the work is.
    assert!(f.check(&returned, f.owner.public_key(), agent).is_ok());
    restrict(&mut f, vec![Keys::generate().public_key()]);
    assert!(matches!(
        f.check(&returned, f.owner.public_key(), agent),
        Err(Error::Denied(_))
    ));
}

#[test]
fn people_round_trip_through_the_builder() {
    let owner = Keys::generate();
    let agent = Keys::generate().public_key();
    let people = sorted(vec![
        Keys::generate().public_key(),
        Keys::generate().public_key(),
    ]);
    let event = Grant::builder_with_people(agent, Uuid::new_v4(), true, people.clone())
        .unwrap()
        .sign_with_keys(&owner)
        .unwrap();
    assert_eq!(Grant::parse(&event).unwrap().people, Some(people));
}
