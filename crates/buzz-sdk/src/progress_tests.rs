use super::*;
use nostr::{JsonUtil, Keys, Timestamp};

struct Agent {
    keys: Keys,
    owner: Keys,
}

impl Agent {
    fn new() -> Self {
        Self {
            keys: Keys::generate(),
            owner: Keys::generate(),
        }
    }

    fn auth(&self) -> Tag {
        let json =
            crate::nip_oa::compute_auth_tag(&self.owner, &self.keys.public_key(), "").unwrap();
        crate::nip_oa::parse_auth_tag(&json).unwrap()
    }

    fn summary(&self, c: Uuid, root: EventId, state: State, text: &str, at: u64) -> Event {
        build(c, root, state, None, text)
            .unwrap()
            .tag(self.auth())
            .custom_created_at(Timestamp::from(at))
            .sign_with_keys(&self.keys)
            .unwrap()
    }
}

fn root() -> EventId {
    EventId::all_zeros()
}

#[test]
fn state_round_trips_and_rejects_unknown_values() {
    for state in State::ALL {
        assert_eq!(State::parse(state.as_str()), Some(state));
    }
    for bad in ["", "Working", "done", "needs_you"] {
        assert_eq!(State::parse(bad), None, "{bad}");
    }
}

#[test]
fn content_rules_refuse_with_the_broken_rule() {
    let ok = "Reproduced the flaky test; bisecting 12 commits.";
    assert!(validate_text(ok).is_ok());
    assert!(validate_text(&"x".repeat(MAX_TEXT_CHARS)).is_ok());
    for (text, why) in [
        ("", "empty"),
        ("   ", "empty"),
        (&*"x".repeat(MAX_TEXT_CHARS + 1), "281 characters"),
        ("ask @alice", "'@'"),
        ("see nostr:npub1xyz", "nostr:"),
        ("see NOSTR:note1", "nostr:"),
        ("```rm -rf```", "code fence"),
        ("~~~\ncode\n~~~", "code fence"),
    ] {
        let err = validate_text(text).unwrap_err().to_string();
        assert!(err.contains(why), "{text:?}: {err}");
        assert!(err.contains("at most 280 characters"), "{err}");
    }
}

#[test]
fn build_and_parse_round_trip() {
    let agent = Agent::new();
    let c = Uuid::new_v4();
    let event = build(
        c,
        root(),
        State::NeedsYou,
        Some("item-7"),
        "Pick a branch name",
    )
    .unwrap()
    .tag(agent.auth())
    .sign_with_keys(&agent.keys)
    .unwrap();
    let tags: Vec<_> = event.tags.iter().map(|t| t.as_slice().to_vec()).collect();
    assert!(tags.contains(&vec!["h".into(), c.to_string()]));
    // A direct reply by Buzz's NIP-10 rule: exactly one `reply`-marked `e`.
    let e_tags: Vec<_> = tags.iter().filter(|t| t[0] == "e").collect();
    assert_eq!(
        e_tags,
        vec![&vec![
            "e".to_string(),
            root().to_hex(),
            String::new(),
            "reply".into()
        ]]
    );
    assert!(tags.contains(&vec![
        PROGRESS_TAG.into(),
        "1".into(),
        "needs-you".into(),
        "item-7".into()
    ]));
    let summary = parse(&event).unwrap().unwrap();
    assert_eq!(summary.owner, agent.owner.public_key());
    assert_eq!(summary.agent, agent.keys.public_key());
    assert_eq!(summary.state, State::NeedsYou);
    assert_eq!(summary.work_item.as_deref(), Some("item-7"));
    assert_eq!((summary.channel, summary.root), (c, root()));
    assert!(is_marked(&event));
}

#[test]
fn summary_must_be_one_direct_reply_to_the_root() {
    let agent = Agent::new();
    let c = Uuid::new_v4();
    let other = EventId::from_hex(&"c".repeat(64)).unwrap();
    let summary = |e_tags: &[[&str; 4]]| {
        let mut tags = vec![
            Tag::parse(["h", &c.to_string()]).unwrap(),
            Tag::parse([PROGRESS_TAG, "1", "working", ""]).unwrap(),
            agent.auth(),
        ];
        tags.extend(
            e_tags
                .iter()
                .map(|t| Tag::parse(t.iter().copied()).unwrap()),
        );
        EventBuilder::new(Kind::Custom(9), "ok")
            .tags(tags)
            .sign_with_keys(&agent.keys)
            .unwrap()
    };
    let root_hex = root().to_hex();
    for marker in ["reply", "root"] {
        let parsed = parse(&summary(&[["e", &root_hex, "", marker]]))
            .unwrap()
            .unwrap();
        assert_eq!(parsed.root, root(), "{marker}");
    }
    // A nested reply, or an unmarked `e`, is not a summary of this thread.
    let nested = summary(&[
        ["e", &root_hex, "", "root"],
        ["e", &other.to_hex(), "", "reply"],
    ]);
    assert_eq!(parse(&nested), Err(Invalid::Malformed("root")));
    assert_eq!(
        parse(&summary(&[["e", &root_hex, "", ""]])),
        Err(Invalid::Malformed("root"))
    );
}

#[test]
fn build_refuses_bad_text_and_work_item() {
    let c = Uuid::new_v4();
    assert!(build(c, root(), State::Working, None, "hi @bob").is_err());
    assert!(build(c, root(), State::Working, Some("a b"), "ok").is_err());
    assert!(build(c, root(), State::Working, Some(&"w".repeat(129)), "ok").is_err());
}

#[test]
fn parse_ignores_untagged_and_rejects_malformed_or_unverified() {
    let agent = Agent::new();
    let c = Uuid::new_v4();
    let plain = EventBuilder::new(Kind::Custom(9), "hello")
        .sign_with_keys(&agent.keys)
        .unwrap();
    assert_eq!(parse(&plain), Ok(None));
    assert!(!is_marked(&plain));

    let with = |extra: &[&[&str]], auth: bool, content: &str| {
        let mut tags = vec![
            Tag::parse(["h", &c.to_string()]).unwrap(),
            Tag::parse(["e", &root().to_hex(), "", "root"]).unwrap(),
        ];
        for t in extra {
            tags.push(Tag::parse(t.iter().copied()).unwrap());
        }
        if auth {
            tags.push(agent.auth());
        }
        EventBuilder::new(Kind::Custom(9), content)
            .tags(tags)
            .sign_with_keys(&agent.keys)
            .unwrap()
    };
    let good: &[&str] = &[PROGRESS_TAG, "1", "working", ""];
    assert!(parse(&with(&[good], true, "ok")).unwrap().is_some());
    for (extra, why) in [
        (vec![&[PROGRESS_TAG, "2", "working", ""][..]], "version"),
        (vec![&[PROGRESS_TAG, "1", "busy", ""][..]], "state"),
        (vec![&[PROGRESS_TAG, "1", "working"][..]], "progress tag"),
        (vec![good, good], "progress tag"),
    ] {
        assert_eq!(
            parse(&with(&extra, true, "ok")),
            Err(Invalid::Malformed(why))
        );
    }
    assert_eq!(
        parse(&with(&[good], true, "hi @bob")),
        Err(Invalid::Malformed("content"))
    );
    assert_eq!(parse(&with(&[good], false, "ok")), Err(Invalid::Unverified));
    // An attestation for another agent key does not verify.
    let other = Agent::new();
    let forged = build(c, root(), State::Working, None, "ok")
        .unwrap()
        .tag(other.auth())
        .sign_with_keys(&agent.keys)
        .unwrap();
    assert_eq!(parse(&forged), Err(Invalid::Unverified));
    // A signed summary whose text was changed afterwards does not verify.
    let signed = agent.summary(c, root(), State::Working, "tests pass", 100);
    let mut json: serde_json::Value = serde_json::from_str(&signed.as_json()).unwrap();
    json["content"] = "tests fail".into();
    let tampered = Event::from_json(json.to_string()).unwrap();
    assert_eq!(parse(&tampered), Err(Invalid::Unverified));
}

#[test]
fn reader_rule_freshness_table() {
    let agent = Agent::new();
    let c = Uuid::new_v4();
    let now = 10_000;
    for (state, age, expected) in [
        (State::Working, 0i64, Status::Reported(State::Working)),
        (
            State::Working,
            FRESH_SECS as i64,
            Status::Reported(State::Working),
        ),
        (
            State::Working,
            FRESH_SECS as i64 + 1,
            Status::Unknown(Unknown::NoFreshProgress),
        ),
        (
            State::Working,
            -(FUTURE_SKEW_SECS as i64) - 1,
            Status::Unknown(Unknown::NoFreshProgress),
        ),
        (State::Stopped, 5_000, Status::Reported(State::Stopped)),
        (State::NeedsYou, 5_000, Status::Reported(State::NeedsYou)),
        (State::Waiting, 0, Status::Reported(State::Waiting)),
        (State::Blocked, 0, Status::Reported(State::Blocked)),
    ] {
        let at = (now as i64 - age) as u64;
        let event = agent.summary(c, root(), state, "text", at);
        let read = read_thread(&[event], c, root(), now, |_| true);
        assert_eq!(
            read[&agent.keys.public_key()].status,
            expected,
            "{state} age {age}"
        );
    }
}

#[test]
fn reader_takes_newest_per_agent_and_counts() {
    let (a, b) = (Agent::new(), Agent::new());
    let c = Uuid::new_v4();
    let events = vec![
        a.summary(c, root(), State::Working, "one", 100),
        a.summary(c, root(), State::Stopped, "two", 200),
        a.summary(c, root(), State::Working, "older", 150),
        b.summary(c, root(), State::Working, "b", 190),
        // Another thread and another channel are ignored.
        a.summary(
            c,
            EventId::from_byte_array([1; 32]),
            State::Working,
            "x",
            300,
        ),
        a.summary(Uuid::new_v4(), root(), State::Working, "y", 300),
    ];
    let read = read_thread(&events, c, root(), 200, |_| true);
    let ra = &read[&a.keys.public_key()];
    assert_eq!(ra.count, 3);
    assert_eq!(ra.newest.as_ref().unwrap().text, "two");
    assert_eq!(ra.status, Status::Reported(State::Stopped));
    assert_eq!(
        read[&b.keys.public_key()].status,
        Status::Reported(State::Working)
    );
}

/// Guard "Reader public check": a private owner's summary and an unverified
/// key's summary never show their reported state.
#[test]
fn reader_ignores_private_owner_and_unverified_agent() {
    let (public, private) = (Agent::new(), Agent::new());
    let c = Uuid::new_v4();
    let unverified_keys = Keys::generate();
    let unverified = build(c, root(), State::Working, None, "trust me")
        .unwrap()
        .sign_with_keys(&unverified_keys)
        .unwrap();
    let events = vec![
        public.summary(c, root(), State::Working, "p", 100),
        private.summary(c, root(), State::Working, "q", 100),
        unverified,
    ];
    let public_owner = public.owner.public_key();
    let read = read_thread(&events, c, root(), 100, |owner| *owner == public_owner);
    assert_eq!(
        read[&public.keys.public_key()].status,
        Status::Reported(State::Working)
    );
    assert_eq!(
        read[&private.keys.public_key()].status,
        Status::Unknown(Unknown::OwnerPrivate)
    );
    let u = &read[&unverified_keys.public_key()];
    assert_eq!(u.status, Status::Unknown(Unknown::UnverifiedAgent));
    assert_eq!(u.newest, None);
}

#[test]
fn needs_you_reads_the_first_line_only() {
    for (text, expected) in [
        ("Needs you: pick A or B\nmore", Some("pick A or B")),
        ("  needs YOU:   merge?", Some("merge?")),
        ("Needs you:", None),
        ("Done.\nNeeds you: later line", None),
        ("Needs", None),
        ("", None),
        // A multi-byte character across the prefix's end must not panic.
        ("Status: \u{1F7E2} all green", None),
        ("Summary: \u{2705} fixed", None),
        ("日本語のテキストです", None),
        ("Я закончил работу", None),
        ("Needs you: Я выбираю", Some("Я выбираю")),
        ("NEEDS YOU:\u{1F7E2}", Some("\u{1F7E2}")),
    ] {
        assert_eq!(needs_you(text), expected, "{text:?}");
    }
}

#[test]
fn rate_rule_table() {
    use State::*;
    for (last, state, now, expected) in [
        (None, Working, 0, None),
        (Some((Working, 100)), Working, 100, Some(RATE_SECS)),
        (Some((Working, 100)), Working, 219, Some(1)),
        (Some((Working, 100)), Working, 220, None),
        (Some((Working, 100)), Stopped, 101, None),
        (Some((Stopped, 100)), Working, 100, None),
        // A previous summary dated in the future counts as just posted.
        (Some((Working, 500)), Working, 100, Some(RATE_SECS)),
    ] {
        assert_eq!(
            wait_secs(last, state, now),
            expected,
            "{last:?} {state} {now}"
        );
    }
}
