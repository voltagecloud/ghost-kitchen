use super::*;
use nostr::{Keys, Timestamp};

#[test]
fn signed_grants_round_trip_and_revocations_keep_the_coordinate() {
    let owner = Keys::generate();
    let agent = Keys::generate().public_key();
    let channel = Uuid::new_v4();
    let make = |enabled| {
        Grant::builder(agent, channel, enabled)
            .unwrap()
            .sign_with_keys(&owner)
            .unwrap()
    };
    for enabled in [true, false] {
        let event = make(enabled);
        let grant = Grant::parse(&event).unwrap();
        assert_eq!(
            grant,
            Grant {
                version: 1,
                agent,
                channel,
                enabled,
                people: None
            }
        );
        assert!(event
            .tags
            .iter()
            .any(|t| t.as_slice() == ["d", &Grant::coordinate(agent, channel)]));
    }
    assert_ne!(
        Grant::coordinate(agent, channel),
        Grant::coordinate(agent, Uuid::new_v4())
    );
}

#[test]
fn altered_signed_content_and_ambiguous_tags_are_rejected() {
    let owner = Keys::generate();
    let agent = Keys::generate().public_key();
    let channel = Uuid::new_v4();
    let builder = || Grant::builder(agent, channel, true).unwrap();
    let mut event = builder().sign_with_keys(&owner).unwrap();
    event.content = event.content.replace("true", "false");
    assert!(Grant::parse(&event).is_err());
    for tag in [vec!["h", "wrong"], vec!["p", "wrong"], vec!["d", "wrong"]] {
        let event = builder()
            .tag(Tag::parse(tag).unwrap())
            .sign_with_keys(&owner)
            .unwrap();
        assert!(Grant::parse(&event).is_err());
    }
    let own = Grant::builder(owner.public_key(), channel, true)
        .unwrap()
        .sign_with_keys(&owner)
        .unwrap();
    assert!(Grant::parse(&own).is_err());
    for body in ["{}", "{\"version\":2}", "null"] {
        let event = EventBuilder::new(Kind::Custom(KIND_AGENT_CHANNEL_GRANT as u16), body)
            .sign_with_keys(&owner)
            .unwrap();
        assert!(Grant::parse(&event).is_err());
    }
}

#[test]
fn only_a_valid_current_owner_attestation_proves_ownership() {
    let owner = Keys::generate();
    let agent = Keys::generate();
    let now = Timestamp::now().as_secs();
    let auth = nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap();
    let tag = nip_oa::parse_auth_tag(&auth).unwrap();
    let event = EventBuilder::new(Kind::Metadata, "{}")
        .tag(tag.clone())
        .sign_with_keys(&agent)
        .unwrap();
    assert_eq!(profile_owner(&event, now).unwrap(), owner.public_key());
    let other = Keys::generate();
    let forged = EventBuilder::new(Kind::Metadata, "{}")
        .tag(tag.clone())
        .sign_with_keys(&other)
        .unwrap();
    assert!(profile_owner(&forged, now).is_err());
    let expired =
        nip_oa::compute_auth_tag(&owner, &agent.public_key(), &format!("created_at<{now}"))
            .unwrap();
    let expired = EventBuilder::new(Kind::Metadata, "{}")
        .tag(nip_oa::parse_auth_tag(&expired).unwrap())
        .sign_with_keys(&agent)
        .unwrap();
    assert!(profile_owner(&expired, now).is_err());
    let human = EventBuilder::new(Kind::Metadata, "{}")
        .sign_with_keys(&owner)
        .unwrap();
    assert!(profile_owner(&human, now).is_err());
}

fn raw_grant(owner: &Keys, agent: PublicKey, channel: Uuid, body: serde_json::Value) -> Event {
    let event = EventBuilder::new(
        Kind::Custom(KIND_AGENT_CHANNEL_GRANT as u16),
        body.to_string(),
    )
    .tags(
        [
            vec!["d".to_string(), Grant::coordinate(agent, channel)],
            vec!["h".into(), channel.to_string()],
            vec!["p".into(), agent.to_hex()],
        ]
        .into_iter()
        .map(|t| Tag::parse(t).unwrap()),
    );
    event.sign_with_keys(owner).unwrap()
}

fn hexes(n: usize) -> Vec<String> {
    let mut keys: Vec<String> = (0..n)
        .map(|_| Keys::generate().public_key().to_hex())
        .collect();
    keys.sort();
    keys
}

#[test]
fn version_two_grants_parse_with_and_without_people() {
    let owner = Keys::generate();
    let agent = Keys::generate().public_key();
    let channel = Uuid::new_v4();
    let parse = |people: Option<Vec<String>>| {
        let mut body =
            serde_json::json!({"version":2,"agent":agent,"channel":channel,"enabled":true});
        if let Some(people) = people {
            body["people"] = people.into();
        }
        Grant::parse(&raw_grant(&owner, agent, channel, body))
    };
    assert_eq!(parse(None).unwrap().people, None);
    assert_eq!(parse(Some(vec![])).unwrap().people, Some(vec![]));
    let listed = hexes(MAX_PEOPLE);
    assert_eq!(
        parse(Some(listed.clone())).unwrap().people.unwrap().len(),
        MAX_PEOPLE
    );
    // Rejections.
    let mut unsorted = hexes(2);
    unsorted.reverse();
    let one = hexes(1);
    let upper = vec![one[0].to_uppercase()];
    let mut dup = hexes(1);
    dup.push(dup[0].clone());
    for bad in [
        unsorted,
        dup,
        upper,
        vec!["not-hex".into()],
        vec![owner.public_key().to_hex()],
        vec![agent.to_hex()],
        hexes(MAX_PEOPLE + 1),
    ] {
        assert!(parse(Some(bad.clone())).is_err(), "{bad:?}");
    }
    // Version 1 never carries people; unknown fields and versions reject.
    for body in [
        serde_json::json!({"version":1,"agent":agent,"channel":channel,"enabled":true,"people":[]}),
        serde_json::json!({"version":2,"agent":agent,"channel":channel,"enabled":true,"extra":1}),
        serde_json::json!({"version":3,"agent":agent,"channel":channel,"enabled":true}),
        serde_json::json!({"version":2,"agent":agent,"channel":channel,"enabled":true,"people":null,"x":1}),
    ] {
        assert!(
            Grant::parse(&raw_grant(&owner, agent, channel, body.clone())).is_err(),
            "{body}"
        );
    }
    let v1 = serde_json::json!({"version":1,"agent":agent,"channel":channel,"enabled":true});
    assert_eq!(
        Grant::parse(&raw_grant(&owner, agent, channel, v1))
            .unwrap()
            .version,
        1
    );
}

#[test]
fn admits_follows_the_allowlist() {
    let (owner, listed, other) = (
        Keys::generate().public_key(),
        Keys::generate().public_key(),
        Keys::generate().public_key(),
    );
    let mut grant = Grant {
        version: 2,
        agent: Keys::generate().public_key(),
        channel: Uuid::new_v4(),
        enabled: true,
        people: None,
    };
    assert!(grant.admits(&owner, &other));
    grant.people = Some(vec![listed]);
    assert!(grant.admits(&owner, &listed) && grant.admits(&owner, &owner));
    assert!(!grant.admits(&owner, &other));
    grant.people = Some(vec![]);
    assert!(!grant.admits(&owner, &listed) && grant.admits(&owner, &owner));
}
