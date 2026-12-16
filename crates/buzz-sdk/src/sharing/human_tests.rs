//! The human test for thread controls. Every daemon and harness calls the
//! same function with only relay reads, so a hosted gateway counts as its
//! owner for every reader, and a gateway whose delegation is not live counts
//! as nobody, even when it is a NIP-43 member with a person profile.
use super::*;
use crate::gateway::Delegation;
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
use std::{
    future::{ready, Future},
    task::{Context, Poll, Waker},
};

const NOW: u64 = 1_000;

fn signed(keys: &Keys, kind: u16, tags: Vec<Vec<String>>, content: &str, time: u64) -> Event {
    EventBuilder::new(Kind::Custom(kind), content)
        .tags(tags.into_iter().map(|t| Tag::parse(t).unwrap()))
        .custom_created_at(Timestamp::from(time))
        .sign_with_keys(keys)
        .unwrap()
}

fn grant(owner: &Keys, gateway: PublicKey, created: u64) -> Event {
    Delegation::grant(gateway, created + 86_400, created)
        .unwrap()
        .sign_with_keys(owner)
        .unwrap()
}

fn revoke(owner: &Keys, gateway: PublicKey, created: u64) -> Event {
    Delegation::revoke(gateway, created)
        .unwrap()
        .sign_with_keys(owner)
        .unwrap()
}

/// Avery owns the workspace; Sam is a member; `gateway` is Avery's hosted
/// Paseo daemon key, delegated live, a channel member and (like a real hosted
/// gateway) also a NIP-43 member with a person-shaped profile; `agent` is
/// Avery's attested agent.
struct Fixture {
    relay: Keys,
    avery: Keys,
    sam: Keys,
    gateway: Keys,
    agent: Keys,
    channel: Uuid,
    events: Vec<Event>,
}

impl Fixture {
    fn new() -> Self {
        let (relay, avery, sam, gateway, agent) = (
            Keys::generate(),
            Keys::generate(),
            Keys::generate(),
            Keys::generate(),
            Keys::generate(),
        );
        let channel = Uuid::new_v4();
        let mut events = vec![
            signed(&avery, 0, vec![], r#"{"display_name":"Avery"}"#, 100),
            signed(&sam, 0, vec![], r#"{"name":"Sam"}"#, 100),
            signed(
                &gateway,
                0,
                vec![vec!["buzz-gateway".into(), avery.public_key().to_hex()]],
                r#"{"name":"Avery's Paseo"}"#,
                100,
            ),
            grant(&avery, gateway.public_key(), 500),
        ];
        let auth = crate::nip_oa::compute_auth_tag(&avery, &agent.public_key(), "").unwrap();
        events.push(
            EventBuilder::new(Kind::Metadata, "{}")
                .tag(crate::nip_oa::parse_auth_tag(&auth).unwrap())
                .custom_created_at(Timestamp::from(100))
                .sign_with_keys(&agent)
                .unwrap(),
        );
        let member =
            |k: &Keys, role: &str| vec!["member".into(), k.public_key().to_hex(), role.into()];
        events.push(signed(
            &relay,
            13534,
            vec![
                member(&avery, "owner"),
                member(&sam, "member"),
                member(&gateway, "member"),
            ],
            "",
            100,
        ));
        let mut roster = vec![vec!["d".into(), channel.to_string()]];
        for (k, role) in [
            (&avery, "member"),
            (&sam, "member"),
            (&gateway, "member"),
            (&agent, "bot"),
        ] {
            roster.push(vec![
                "p".into(),
                k.public_key().to_hex(),
                "".into(),
                role.into(),
            ]);
        }
        events.push(signed(&relay, 39002, roster, "", 100));
        Self {
            relay,
            avery,
            sam,
            gateway,
            agent,
            channel,
            events,
        }
    }

    fn read(&self, filter: &Value) -> Vec<Event> {
        let mut found: Vec<Event> = self
            .events
            .iter()
            .filter(|e| {
                filter["kinds"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(e.kind.as_u16()))
                    && filter
                        .get("authors")
                        .is_none_or(|a| a.as_array().unwrap().contains(&json!(e.pubkey)))
                    && ["d", "p"].iter().all(|tag| {
                        filter.get(format!("#{tag}")).is_none_or(|values| {
                            e.tags.iter().any(|t| {
                                t.as_slice().first().map(String::as_str) == Some(tag)
                                    && values.as_array().unwrap().contains(&json!(t.as_slice()[1]))
                            })
                        })
                    })
            })
            .cloned()
            .collect();
        // Replaceable reads return the newest event per author and kind.
        if matches!(filter["kinds"][0].as_u64(), Some(0 | 13534 | 39002)) {
            found.sort_by_key(|e| std::cmp::Reverse(e.created_at));
            let mut seen = Vec::new();
            found.retain(|e| {
                let fresh = !seen.contains(&e.pubkey);
                seen.push(e.pubkey);
                fresh
            });
        }
        found
    }

    fn judge(&self, author: &Keys) -> Result<Human, Error> {
        complete(human_principal(
            |f| ready(Ok(self.read(&f))),
            self.relay.public_key(),
            self.channel,
            author.public_key(),
            NOW,
        ))
    }
}

fn complete<F: Future>(future: F) -> F::Output {
    match std::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(result) => result,
        Poll::Pending => panic!("fixture futures must complete immediately"),
    }
}

#[test]
fn a_member_with_a_person_profile_is_human() {
    let f = Fixture::new();
    let sam = f.judge(&f.sam).unwrap();
    assert_eq!(sam.key, f.sam.public_key());
    assert_eq!(sam.gateway, None);
    assert_eq!(sam.name.as_deref(), Some("Sam"));
}

/// Decision 5: a gateway counts as its owner. The verdict reads only the
/// relay, so Avery's daemon and Sam's daemon get the same answer.
#[test]
fn a_live_gateway_counts_as_its_owner() {
    let f = Fixture::new();
    let human = f.judge(&f.gateway).unwrap();
    assert_eq!(human.key, f.avery.public_key());
    assert_eq!(human.gateway, Some(f.gateway.public_key()));
    assert_eq!(human.name.as_deref(), Some("Avery"));
}

/// A revoked or expired gateway speaks for nobody. It does not fall back to
/// itself, although it is a NIP-43 member with a person-shaped profile.
#[test]
fn a_stale_or_revoked_gateway_counts_as_nobody() {
    let mut revoked = Fixture::new();
    revoked
        .events
        .push(revoke(&revoked.avery, revoked.gateway.public_key(), 600));
    assert!(matches!(
        revoked.judge(&revoked.gateway),
        Err(Error::Denied(_))
    ));

    let mut lapsed = Fixture::new();
    lapsed
        .events
        .retain(|e| e.kind.as_u16() as u32 != crate::kind::KIND_AGENT_GATEWAY_DELEGATION);
    lapsed.events.push(
        Delegation::grant(lapsed.gateway.public_key(), NOW - 1, NOW - 100)
            .unwrap()
            .sign_with_keys(&lapsed.avery)
            .unwrap(),
    );
    assert!(matches!(
        lapsed.judge(&lapsed.gateway),
        Err(Error::Denied(_))
    ));
}

/// Two owners naming the same key live is ambiguous: nobody.
#[test]
fn another_members_head_cannot_move_a_gateway() {
    let mut f = Fixture::new();
    let second = grant(&f.sam, f.gateway.public_key(), 500);
    f.events.push(second);
    assert_eq!(f.judge(&f.gateway).unwrap().key, f.avery.public_key());
}

/// Review B1 on #412: a member who signs heads naming people's own keys
/// changes nothing. Each person still counts as themselves, because a
/// person's profile names no owner. Fails if one-sided heads bind again.
#[test]
fn heads_naming_people_cannot_take_their_stops_away() {
    let mut f = Fixture::new();
    let mallory = Keys::generate();
    f.events.push(signed(&mallory, 0, vec![], "{}", 100));
    let carol = Keys::generate();
    f.events
        .push(signed(&carol, 0, vec![], r#"{"name":"Carol"}"#, 100));
    let lists: Vec<usize> = f
        .events
        .iter()
        .enumerate()
        .filter(|(_, e)| matches!(e.kind.as_u16(), 13534 | 39002))
        .map(|(i, _)| i)
        .collect();
    for i in lists {
        let kind = f.events[i].kind.as_u16();
        let mut tags: Vec<Vec<String>> = f.events[i]
            .tags
            .iter()
            .map(|t| t.as_slice().to_vec())
            .collect();
        tags.push(if kind == 13534 {
            vec![
                "member".into(),
                mallory.public_key().to_hex(),
                "member".into(),
            ]
        } else {
            vec![
                "p".into(),
                carol.public_key().to_hex(),
                "".into(),
                "member".into(),
            ]
        });
        if kind == 13534 {
            tags.push(vec![
                "member".into(),
                carol.public_key().to_hex(),
                "member".into(),
            ]);
        }
        f.events[i] = signed(&f.relay, kind, tags, "", 150);
    }
    for person in [&f.sam, &f.avery, &carol] {
        f.events.push(grant(&mallory, person.public_key(), 500));
    }
    for (person, name) in [(&f.sam, "Sam"), (&f.avery, "Avery"), (&carol, "Carol")] {
        let human = f.judge(person).unwrap();
        assert_eq!(
            (human.key, human.gateway, human.name.as_deref()),
            (person.public_key(), None, Some(name))
        );
    }
}

/// A key whose profile names an owner who never delegated it is nobody.
#[test]
fn a_profile_claim_without_the_owners_head_counts_as_nobody() {
    let mut f = Fixture::new();
    let impostor = Keys::generate();
    f.events.push(signed(
        &impostor,
        0,
        vec![vec!["buzz-gateway".into(), f.avery.public_key().to_hex()]],
        "{}",
        100,
    ));
    assert!(matches!(f.judge(&impostor), Err(Error::Denied(_))));
}

/// A live gateway counts only while its owner is a member: the owner's
/// community membership and channel role are checked, not the gateway's.
#[test]
fn a_live_gateway_of_a_non_member_owner_is_not_human() {
    let mut f = Fixture::new();
    let outsider = Keys::generate();
    f.events.push(signed(&outsider, 0, vec![], "{}", 100));
    let gateway = Keys::generate();
    f.events.push(signed(
        &gateway,
        0,
        vec![vec!["buzz-gateway".into(), outsider.public_key().to_hex()]],
        "{}",
        100,
    ));
    f.events.push(grant(&outsider, gateway.public_key(), 500));
    assert!(matches!(f.judge(&gateway), Err(Error::Denied(_))));
}

/// Design guard "Human test, NIP-43 step": an agent posting without `auth`
/// does not pass. With its attested profile it is an agent; with a profile
/// that lacks `auth` and a non-`bot` role it is still not a direct member.
#[test]
fn agents_are_never_human() {
    let f = Fixture::new();
    assert!(matches!(f.judge(&f.agent), Err(Error::Denied(_))));

    let mut stripped = Fixture::new();
    stripped.events.push(signed(
        &stripped.agent,
        0,
        vec![],
        r#"{"name":"Atlas"}"#,
        200,
    ));
    let index = stripped
        .events
        .iter()
        .position(|e| e.kind.as_u16() == 39002)
        .unwrap();
    let mut tags: Vec<Vec<String>> = stripped.events[index]
        .tags
        .iter()
        .map(|t| t.as_slice().to_vec())
        .collect();
    for tag in &mut tags {
        if tag.get(1) == Some(&stripped.agent.public_key().to_hex()) {
            tag[3] = "member".into();
        }
    }
    stripped.events[index] = signed(&stripped.relay, 39002, tags, "", 200);
    assert!(matches!(
        stripped.judge(&stripped.agent),
        Err(Error::Denied(_))
    ));
}

#[test]
fn a_missing_membership_list_is_unavailable() {
    let mut f = Fixture::new();
    f.events.retain(|e| e.kind.as_u16() != 13534);
    assert_eq!(f.judge(&f.sam), Err(Error::Unavailable));
}
