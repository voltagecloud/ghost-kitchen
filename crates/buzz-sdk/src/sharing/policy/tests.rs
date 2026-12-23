use super::*;
use nostr::{EventBuilder, Keys, Tag, Timestamp};
use std::{
    future::{ready, Future},
    task::{Context, Poll, Waker},
};
use uuid::Uuid;

#[path = "workflow_tests.rs"]
mod workflows;

#[path = "people_tests.rs"]
mod people;

#[path = "gateway_tests.rs"]
mod gateways;

struct Fixture {
    relay: Keys,
    owner: Keys,
    other: Keys,
    agent: Keys,
    peer: Keys,
    channel: Uuid,
    events: Vec<Event>,
    request: Event,
    /// The caller's gateway bindings, as a session manager passes them.
    managed: Vec<ManagedGateway>,
}
fn signed(keys: &Keys, kind: u16, tags: Vec<Vec<String>>, content: &str, time: u64) -> Event {
    EventBuilder::new(Kind::Custom(kind), content)
        .tags(tags.into_iter().map(|t| Tag::parse(t).unwrap()))
        .custom_created_at(Timestamp::from(time))
        .sign_with_keys(keys)
        .unwrap()
}
impl Fixture {
    fn new() -> Self {
        let (relay, owner, other, agent, peer) = (
            Keys::generate(),
            Keys::generate(),
            Keys::generate(),
            Keys::generate(),
            Keys::generate(),
        );
        let channel = Uuid::new_v4();
        let mut events = Vec::new();
        for human in [&owner, &other] {
            events.push(signed(human, 0, vec![], "{}", 100));
        }
        for (human, bot) in [(&owner, &agent), (&other, &peer)] {
            let auth = crate::nip_oa::compute_auth_tag(human, &bot.public_key(), "").unwrap();
            events.push(
                EventBuilder::new(Kind::Metadata, "{}")
                    .tag(crate::nip_oa::parse_auth_tag(&auth).unwrap())
                    .custom_created_at(Timestamp::from(100))
                    .sign_with_keys(bot)
                    .unwrap(),
            );
            events.push(
                Grant::builder(bot.public_key(), channel, true)
                    .unwrap()
                    .custom_created_at(Timestamp::from(100))
                    .sign_with_keys(human)
                    .unwrap(),
            );
        }
        let mut members = vec![vec!["d".into(), channel.to_string()]];
        events.push(signed(
            &relay,
            13534,
            vec![
                vec!["member".into(), owner.public_key().to_hex(), "owner".into()],
                vec![
                    "member".into(),
                    other.public_key().to_hex(),
                    "member".into(),
                ],
            ],
            "",
            100,
        ));
        for (key, role) in [
            (&owner, "member"),
            (&other, "member"),
            (&agent, "bot"),
            (&peer, "bot"),
        ] {
            members.push(vec![
                "p".into(),
                key.public_key().to_hex(),
                "".into(),
                role.into(),
            ]);
        }
        events.push(signed(&relay, 39002, members, "", 100));
        events.push(signed(
            &relay,
            39000,
            vec![
                vec!["d".into(), channel.to_string()],
                vec!["t".into(), "stream".into()],
            ],
            "",
            100,
        ));
        let request = signed(
            &other,
            9,
            vec![
                vec!["h".into(), channel.to_string()],
                vec!["p".into(), agent.public_key().to_hex()],
            ],
            "please work with the team",
            101,
        );
        events.push(request.clone());
        Self {
            relay,
            owner,
            other,
            agent,
            peer,
            channel,
            events,
            request,
            managed: Vec::new(),
        }
    }
    fn read(&self, filter: Value) -> Vec<Event> {
        self.events
            .iter()
            .filter(|e| {
                filter["kinds"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(e.kind.as_u16()))
                    && filter
                        .get("authors")
                        .is_none_or(|a| a.as_array().unwrap().contains(&json!(e.pubkey)))
                    && filter
                        .get("ids")
                        .is_none_or(|a| a.as_array().unwrap().contains(&json!(e.id)))
                    && ["h", "d"].iter().all(|tag| {
                        filter.get(format!("#{tag}")).is_none_or(|values| {
                            e.tags.iter().any(|t| {
                                t.as_slice().first().map(String::as_str) == Some(tag)
                                    && values.as_array().unwrap().contains(&json!(t.as_slice()[1]))
                            })
                        })
                    })
            })
            .cloned()
            .collect()
    }
    fn check(&self, event: &Event, owner: PublicKey, agent: PublicKey) -> Result<Task, Error> {
        complete(authorize(
            |f| ready(Ok(self.read(f))),
            self.relay.public_key(),
            owner,
            agent,
            event,
            &self.managed,
            103,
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
fn teammate_tasks_and_cross_owner_handoffs_preserve_actual_requester() {
    let mut f = Fixture::new();
    let initial = f
        .check(&f.request, f.owner.public_key(), f.agent.public_key())
        .unwrap();
    assert!(!initial.handoff);
    assert_eq!(initial.requester, f.other.public_key());
    assert_eq!(initial.human, f.other.public_key());
    let handoff = task::handoff(
        &f.request,
        f.agent.public_key(),
        f.peer.public_key(),
        "please review",
        103,
    )
    .unwrap()
    .custom_created_at(Timestamp::from(102))
    .sign_with_keys(&f.agent)
    .unwrap();
    f.events.push(handoff.clone());
    let next = f
        .check(&handoff, f.other.public_key(), f.peer.public_key())
        .unwrap();
    assert!(next.handoff);
    assert_eq!(next.origin.request, f.request.id);
    assert_eq!(next.origin.agent, f.agent.public_key());
    assert_eq!(next.origin.parent, f.request.id);
    assert_eq!(next.origin_owner, f.owner.public_key());
    assert_eq!(next.requester, f.agent.public_key());
    assert_eq!(next.human, f.other.public_key());
    assert_eq!(next.scope, initial.scope);
    let returned = task::handoff(
        &handoff,
        f.peer.public_key(),
        f.agent.public_key(),
        "review result",
        103,
    )
    .unwrap()
    .custom_created_at(Timestamp::from(103))
    .sign_with_keys(&f.peer)
    .unwrap();
    f.events.push(returned.clone());
    let back = f
        .check(&returned, f.owner.public_key(), f.agent.public_key())
        .unwrap();
    assert_eq!(back.origin.request, f.request.id);
    assert_eq!(back.origin.parent, handoff.id);
    assert_eq!(back.requester, f.peer.public_key());
    // Two more round trips: each handoff and its return is a link, so the
    // chain reaches six links within the budget's bound.
    let mut source = returned;
    for _ in 0..2 {
        let (out, back) = (
            (f.agent.clone(), f.peer.clone()),
            (f.peer.clone(), f.agent.clone()),
        );
        for (from, to) in [out, back] {
            let link = task::handoff(&source, from.public_key(), to.public_key(), "more", 103)
                .unwrap()
                .custom_created_at(Timestamp::from(103))
                .sign_with_keys(&from)
                .unwrap();
            f.events.push(link.clone());
            let owner = if to.public_key() == f.agent.public_key() {
                f.owner.public_key()
            } else {
                f.other.public_key()
            };
            let admitted = f.check(&link, owner, to.public_key()).unwrap();
            assert_eq!(admitted.origin.parent, source.id);
            source = link;
        }
    }
    // Even when the target belongs to the original human, a different
    // owner's agent still needs the target grant on retry.
    f.events
        .retain(|e| !(e.kind.as_u16() == 30180 && e.pubkey == f.other.public_key()));
    assert_eq!(
        f.check(&handoff, f.other.public_key(), f.peer.public_key())
            .unwrap_err(),
        Error::Denied("agent is private in this channel")
    );
}

#[test]
fn every_admission_reads_current_grant_and_membership() {
    let mut f = Fixture::new();
    assert!(f
        .check(&f.request, f.owner.public_key(), f.agent.public_key())
        .is_ok());
    let old = f
        .events
        .iter()
        .position(|e| e.kind.as_u16() == 30180 && e.pubkey == f.owner.public_key())
        .unwrap();
    let saved = f.events[old].clone();
    f.events[old] = Grant::builder(f.agent.public_key(), f.channel, false)
        .unwrap()
        .custom_created_at(Timestamp::from(102))
        .sign_with_keys(&f.owner)
        .unwrap();
    assert!(matches!(
        f.check(&f.request, f.owner.public_key(), f.agent.public_key()),
        Err(Error::Denied(_))
    ));
    f.events[old] = saved;
    for removed in [
        f.other.public_key(),
        f.agent.public_key(),
        f.owner.public_key(),
    ] {
        let index = f
            .events
            .iter()
            .position(|e| e.kind.as_u16() == 39002)
            .unwrap();
        let prior = f.events[index].clone();
        let tags = prior
            .tags
            .iter()
            .filter(|t| t.as_slice().get(1) != Some(&removed.to_hex()))
            .map(|t| t.as_slice().to_vec())
            .collect();
        f.events[index] = signed(&f.relay, 39002, tags, "", 102);
        assert!(matches!(
            f.check(&f.request, f.owner.public_key(), f.agent.public_key()),
            Err(Error::Denied(_))
        ));
        f.events[index] = prior;
    }
}

#[test]
fn handoff_cannot_claim_an_unrelated_parent_or_mismatched_reply() {
    let mut f = Fixture::new();
    let unrelated = signed(
        &f.other,
        9,
        vec![
            vec!["h".into(), f.channel.to_string()],
            vec!["p".into(), f.agent.public_key().to_hex()],
            vec!["e".into(), f.request.id.to_hex(), "".into(), "root".into()],
        ],
        "unrelated request in the same thread",
        102,
    );
    f.events.push(unrelated.clone());
    let valid = task::handoff(
        &f.request,
        f.agent.public_key(),
        f.peer.public_key(),
        "review",
        103,
    )
    .unwrap()
    .custom_created_at(Timestamp::from(103))
    .sign_with_keys(&f.agent)
    .unwrap();
    for change_reply in [false, true] {
        let tags = valid
            .tags
            .iter()
            .map(|tag| {
                let mut t = tag.as_slice().to_vec();
                if t[0] == "buzz-parent"
                    || (change_reply
                        && t[0] == "e"
                        && t.get(3).map(String::as_str) == Some("reply"))
                {
                    t[1] = unrelated.id.to_hex();
                }
                t
            })
            .collect();
        let forged = signed(&f.agent, 9, tags, "forged ancestry", 103);
        f.events.push(forged.clone());
        assert!(matches!(
            f.check(&forged, f.other.public_key(), f.peer.public_key()),
            Err(Error::Denied(_))
        ));
    }
}

#[test]
fn absent_foreign_forged_and_unavailable_authorization_never_broaden_access() {
    let mut f = Fixture::new();
    let grant = f
        .events
        .iter()
        .position(|e| e.kind.as_u16() == 30180 && e.pubkey == f.owner.public_key())
        .unwrap();
    f.events.remove(grant);
    assert!(matches!(
        f.check(&f.request, f.owner.public_key(), f.agent.public_key()),
        Err(Error::Denied(_))
    ));
    f.events.push(
        Grant::builder(f.agent.public_key(), f.channel, true)
            .unwrap()
            .sign_with_keys(&f.other)
            .unwrap(),
    );
    assert!(matches!(
        f.check(&f.request, f.owner.public_key(), f.agent.public_key()),
        Err(Error::Denied(_))
    ));
    let unavailable = complete(authorize(
        |_| ready(Err(())),
        f.relay.public_key(),
        f.owner.public_key(),
        f.agent.public_key(),
        &f.request,
        &[],
        103,
    ));
    assert!(matches!(unavailable, Err(Error::Unavailable)));
    let other_relay = Keys::generate();
    assert!(matches!(
        complete(authorize(
            |q| ready(Ok(f.read(q))),
            other_relay.public_key(),
            f.owner.public_key(),
            f.agent.public_key(),
            &f.request,
            &[],
            103
        )),
        Err(Error::Unavailable)
    ));
}

#[test]
fn agent_cannot_reset_budget_as_human_or_handoff_without_ancestry() {
    let mut f = Fixture::new();
    let ordinary = signed(
        &f.peer,
        9,
        vec![
            vec!["h".into(), f.channel.to_string()],
            vec!["p".into(), f.agent.public_key().to_hex()],
        ],
        "pretend human",
        102,
    );
    f.events.push(ordinary.clone());
    let Err(Error::Denied(reason)) = f.check(&ordinary, f.owner.public_key(), f.agent.public_key())
    else {
        panic!("an ordinary agent mention must be refused");
    };
    assert!(reason.contains("ordinary @mention"));
    assert!(
        reason.contains("buzz agents handoff <agent-pubkey> --from <incoming-task-id> --message")
    );
    assert!(reason.contains("buzz agents return --from <incoming-handoff-id> --message"));
    // Stripping the self-authored profile tag does not remove the relay's bot designation.
    let index = f
        .events
        .iter()
        .position(|e| e.kind == Kind::Metadata && e.pubkey == f.peer.public_key())
        .unwrap();
    f.events[index] = signed(&f.peer, 0, vec![], "{}", 102);
    assert!(matches!(
        f.check(&ordinary, f.owner.public_key(), f.agent.public_key()),
        Err(Error::Denied("bot cannot claim human identity"))
    ));
    let index = f
        .events
        .iter()
        .position(|e| e.kind.as_u16() == 39002)
        .unwrap();
    let tags = f.events[index]
        .tags
        .iter()
        .map(|t| {
            let mut tag = t.as_slice().to_vec();
            if tag.first().map(String::as_str) == Some("p")
                && tag.get(1) == Some(&f.peer.public_key().to_hex())
            {
                tag[3] = "member".into();
            }
            tag
        })
        .collect();
    f.events[index] = signed(&f.relay, 39002, tags, "", 102);
    assert!(matches!(
        f.check(&ordinary, f.owner.public_key(), f.agent.public_key()),
        Err(Error::Denied(
            "human task requires a direct workspace member"
        ))
    ));
}

#[test]
fn malformed_scope_dm_and_different_threads_are_denied() {
    let f = Fixture::new();
    for tags in [
        vec![vec!["h".into(), f.channel.to_string()]],
        vec![
            vec!["h".into(), f.channel.to_string()],
            vec!["p".into(), f.agent.public_key().to_hex()],
            vec!["e".into(), f.request.id.to_hex()],
        ],
        vec![
            vec!["h".into(), f.channel.to_string().to_uppercase()],
            vec!["p".into(), f.agent.public_key().to_hex()],
        ],
    ] {
        let event = signed(&f.other, 9, tags, "bad scope", 102);
        assert!(matches!(
            f.check(&event, f.owner.public_key(), f.agent.public_key()),
            Err(Error::Denied(_))
        ));
    }
    let mut f = Fixture::new();
    let index = f
        .events
        .iter()
        .position(|e| e.kind.as_u16() == 39000)
        .unwrap();
    f.events[index] = signed(
        &f.relay,
        39000,
        vec![
            vec!["d".into(), f.channel.to_string()],
            vec!["t".into(), "dm".into()],
        ],
        "",
        102,
    );
    assert!(matches!(
        f.check(&f.request, f.owner.public_key(), f.agent.public_key()),
        Err(Error::Denied(_))
    ));
}

#[test]
fn sibling_exemption_follows_the_human_in_a_team_channel() {
    let mut f = Fixture::new();
    let owner = f.owner.public_key();
    let target = f.peer.public_key();
    f.events
        .retain(|e| e.pubkey != target && !(e.kind.as_u16() == 30180 && e.pubkey != owner));
    let auth = crate::nip_oa::compute_auth_tag(&f.owner, &target, "").unwrap();
    f.events.push(
        EventBuilder::new(Kind::Metadata, "{}")
            .tag(crate::nip_oa::parse_auth_tag(&auth).unwrap())
            .custom_created_at(Timestamp::from(100))
            .sign_with_keys(&f.peer)
            .unwrap(),
    );
    let own = signed(
        &f.owner,
        9,
        vec![
            vec!["h".into(), f.channel.to_string()],
            vec!["p".into(), f.agent.public_key().to_hex()],
        ],
        "plan",
        101,
    );
    f.events.push(own.clone());
    for root in [own, f.request.clone()] {
        let link = task::handoff(&root, f.agent.public_key(), target, "review", 103)
            .unwrap()
            .custom_created_at(Timestamp::from(102))
            .sign_with_keys(&f.agent)
            .unwrap();
        f.events.push(link.clone());
        if root.pubkey == owner {
            assert_eq!(f.check(&link, owner, target).unwrap().human, owner);
        } else {
            assert_eq!(
                f.check(&link, owner, target).unwrap_err(),
                Error::Denied("agent is private in this channel")
            );
        }
    }
}

#[test]
fn private_siblings_round_trip_without_grants() {
    // A channel whose only person is the owner, with two of the owner's agents.
    let relay = Keys::generate();
    let owner = Keys::generate();
    let (first, second) = (Keys::generate(), Keys::generate());
    let channel = Uuid::new_v4();
    let mut events = vec![signed(&owner, 0, vec![], "{}", 100)];
    for bot in [&first, &second] {
        let auth = crate::nip_oa::compute_auth_tag(&owner, &bot.public_key(), "").unwrap();
        events.push(
            EventBuilder::new(Kind::Metadata, "{}")
                .tag(crate::nip_oa::parse_auth_tag(&auth).unwrap())
                .custom_created_at(Timestamp::from(100))
                .sign_with_keys(bot)
                .unwrap(),
        );
    }
    events.push(signed(
        &relay,
        13534,
        vec![vec![
            "member".into(),
            owner.public_key().to_hex(),
            "owner".into(),
        ]],
        "",
        100,
    ));
    let mut members = vec![vec!["d".into(), channel.to_string()]];
    for (key, role) in [(&owner, "owner"), (&first, "bot"), (&second, "bot")] {
        members.push(vec![
            "p".into(),
            key.public_key().to_hex(),
            "".into(),
            role.into(),
        ]);
    }
    events.push(signed(&relay, 39002, members, "", 100));
    events.push(signed(
        &relay,
        39000,
        vec![vec!["d".into(), channel.to_string()]],
        "",
        100,
    ));
    let request = signed(
        &owner,
        9,
        vec![
            vec!["h".into(), channel.to_string()],
            vec!["p".into(), first.public_key().to_hex()],
        ],
        "plan this",
        101,
    );
    events.push(request.clone());
    let mut f = Fixture::new();
    f.relay = relay;
    f.events = events;
    // The owner may always invoke their own private agent.
    assert!(f
        .check(&request, owner.public_key(), first.public_key())
        .is_ok());
    let handoff = task::handoff(
        &request,
        first.public_key(),
        second.public_key(),
        "build it",
        103,
    )
    .unwrap()
    .custom_created_at(Timestamp::from(102))
    .sign_with_keys(&first)
    .unwrap();
    f.events.push(handoff.clone());
    let delegated = f
        .check(&handoff, owner.public_key(), second.public_key())
        .unwrap();
    let mut budget = crate::sharing::budget::Budget::new(&delegated, 103).unwrap();
    assert!(budget.admit(&delegated, 103).unwrap());
    assert!(!budget.admit(&delegated, 103).unwrap());
    let result = task::complete(
        &handoff,
        second.public_key(),
        "done",
        task::Completion::Reported,
        false,
        103,
    )
    .unwrap()
    .custom_created_at(Timestamp::from(103))
    .sign_with_keys(&second)
    .unwrap();
    f.events.push(result.clone());
    let back = f
        .check(&result, owner.public_key(), first.public_key())
        .unwrap();
    assert_eq!(back.human, owner.public_key());
    assert_eq!(back.origin.request, request.id);
    assert!(budget.admit(&back, 103).unwrap());
    assert!(budget.is_return(&back));
    assert!(!budget.admit(&back, 103).unwrap());
    f.events.push(
        Grant::builder(second.public_key(), channel, true)
            .unwrap()
            .custom_created_at(Timestamp::from(101))
            .sign_with_keys(&owner)
            .unwrap(),
    );
    let admitted = f
        .check(&handoff, owner.public_key(), second.public_key())
        .unwrap();
    assert!(admitted.handoff);
    assert_eq!(admitted.human, owner.public_key());
}

#[test]
fn a_long_exchange_between_an_owners_agents_stays_authorized() {
    let mut f = Fixture::new();
    let owner = f.owner.public_key();
    let (first, second) = (f.agent.clone(), f.peer.clone());
    f.events.retain(|e| e.pubkey != second.public_key());
    let auth = crate::nip_oa::compute_auth_tag(&f.owner, &second.public_key(), "").unwrap();
    f.events.push(
        EventBuilder::new(Kind::Metadata, "{}")
            .tag(crate::nip_oa::parse_auth_tag(&auth).unwrap())
            .custom_created_at(Timestamp::from(100))
            .sign_with_keys(&second)
            .unwrap(),
    );
    let request = signed(
        &f.owner,
        9,
        vec![
            vec!["h".into(), f.channel.to_string()],
            vec!["p".into(), first.public_key().to_hex()],
        ],
        "plan",
        101,
    );
    f.events.push(request.clone());
    let start = f.check(&request, owner, first.public_key()).unwrap();
    let mut budget = crate::sharing::budget::Budget::new(&start, 103).unwrap();
    let mut last = request;
    for round in 0..12 {
        let work = task::handoff(
            &last,
            first.public_key(),
            second.public_key(),
            &format!("round {round}"),
            103,
        )
        .unwrap()
        .custom_created_at(Timestamp::from(102))
        .sign_with_keys(&first)
        .unwrap();
        f.events.push(work.clone());
        let admitted = f.check(&work, owner, second.public_key()).unwrap();
        assert_eq!(budget.admit(&admitted, 103), Ok(true), "handoff {round}");
        let result = task::complete(
            &work,
            second.public_key(),
            &format!("done {round}"),
            task::Completion::Reported,
            false,
            103,
        )
        .unwrap()
        .custom_created_at(Timestamp::from(103))
        .sign_with_keys(&second)
        .unwrap();
        f.events.push(result.clone());
        let admitted = f.check(&result, owner, first.public_key()).unwrap();
        assert_eq!(budget.admit(&admitted, 103), Ok(true), "return {round}");
        last = result;
    }
}

#[test]
fn a_teammate_reply_in_a_running_thread_is_admitted_and_rechecked_for_role_grant_and_membership() {
    let mut f = Fixture::new();
    let reply = signed(
        &f.other,
        9,
        vec![
            vec!["h".into(), f.channel.to_string()],
            vec!["p".into(), f.agent.public_key().to_hex()],
            vec!["e".into(), f.request.id.to_hex(), "".into(), "root".into()],
            vec!["e".into(), f.request.id.to_hex(), "".into(), "reply".into()],
        ],
        "also check the tests",
        102,
    );
    f.events.push(reply.clone());
    let task = f
        .check(&reply, f.owner.public_key(), f.agent.public_key())
        .unwrap();
    assert_eq!(task.trigger, reply.id);
    assert_eq!(task.scope.root, f.request.id);
    assert_eq!(task.human, f.other.public_key(), "the actual requester");
    assert!(!task.handoff);

    let roster = f
        .events
        .iter()
        .position(|e| e.kind.as_u16() == 39002)
        .unwrap();
    let prior = f.events[roster].clone();
    let other = f.other.public_key().to_hex();
    let with_role = |role: Option<&str>| -> Event {
        let tags = prior
            .tags
            .iter()
            .map(|t| t.as_slice().to_vec())
            .filter(|t| t.get(1) != Some(&other) || role.is_some())
            .map(|mut t| {
                if t.get(1) == Some(&other) {
                    t[3] = role.unwrap().into();
                }
                t
            })
            .collect();
        signed(&f.relay, 39002, tags, "", 102)
    };
    // A guest, and a member removed while the reply waited, are refused.
    for roster_event in [with_role(Some("guest")), with_role(None)] {
        f.events[roster] = roster_event;
        assert!(
            matches!(
                f.check(&reply, f.owner.public_key(), f.agent.public_key()),
                Err(Error::Denied(_))
            ),
            "a non-posting or removed requester is denied"
        );
    }
    f.events[roster] = prior;
    // The owner revokes the sharing grant.
    let grant = f
        .events
        .iter()
        .position(|e| e.kind.as_u16() == 30180 && e.pubkey == f.owner.public_key())
        .unwrap();
    f.events[grant] = Grant::builder(f.agent.public_key(), f.channel, false)
        .unwrap()
        .custom_created_at(Timestamp::from(102))
        .sign_with_keys(&f.owner)
        .unwrap();
    assert!(matches!(
        f.check(&reply, f.owner.public_key(), f.agent.public_key()),
        Err(Error::Denied(_))
    ));
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(48))]
    #[test]
    fn one_return_wins_across_retries_and_journal_reopens(
        actions in proptest::collection::vec(0u8..4, 1..32),
        urgent in proptest::bool::ANY,
    ) {
        use crate::sharing::budget::{Budget, Error as BudgetError};
        let mut f = Fixture::new();
        let coordinator = f.agent.public_key();
        let worker = f.peer.public_key();
        let event = task::handoff(&f.request, coordinator, worker, "review", 103).unwrap()
            .custom_created_at(Timestamp::from(102))
            .sign_with_keys(&f.agent).unwrap();
        f.events.push(event.clone());
        let work = f.check(&event, f.other.public_key(), worker).unwrap();
        let incoming = task::IncomingHandoff::parse(&event, worker, 103).unwrap();
        let replies = [task::Completion::Reported, task::Completion::Failed].map(|outcome| {
            let result = incoming.complete("outcome", outcome, urgent).unwrap()
                .custom_created_at(Timestamp::from(103))
                .sign_with_keys(&f.peer).unwrap();
            assert!(task::IncomingHandoff::parse(&result, coordinator, 103).is_err());
            assert_eq!(task::completion(&result).unwrap(), Some((outcome, urgent)));
            f.events.push(result.clone());
            f.check(&result, f.owner.public_key(), coordinator).unwrap()
        });
        let mut budget = Budget::new(&work, 103).unwrap();
        let mut admitted = false;
        let mut winner = None;
        for action in actions.into_iter().chain([0, 1, 3, 2, 1]) {
            match action {
                0 => {
                    proptest::prop_assert_eq!(budget.admit(&work, 103), Ok(!admitted));
                    admitted = true;
                }
                1 | 2 => {
                    let reply = &replies[usize::from(action - 1)];
                    let expected = match winner {
                        _ if !admitted => Err(BudgetError::Parent),
                        Some(id) if id == reply.trigger => Ok(false),
                        Some(_) => Err(BudgetError::Returned),
                        None => {
                            winner = Some(reply.trigger);
                            Ok(true)
                        }
                    };
                    proptest::prop_assert_eq!(budget.admit(reply, 103), expected);
                }
                _ => budget = serde_json::from_slice(&serde_json::to_vec(&budget).unwrap()).unwrap(),
            }
            for reply in &replies {
                proptest::prop_assert_eq!(budget.is_return(reply), winner == Some(reply.trigger));
            }
        }
    }
}
