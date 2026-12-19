use super::*;
use nostr::{Keys, Timestamp};

const NOW: u64 = 1000;
const CHANNEL: &str = "e74c1334-f58c-4aa1-ba14-24e2d76e101e";

fn mention(recipient: PublicKey) -> EventBuilder {
    EventBuilder::new(Kind::Custom(9), "review")
        .tags([
            Tag::parse(["h", CHANNEL]).unwrap(),
            Tag::public_key(recipient),
        ])
        .custom_created_at(Timestamp::from(NOW))
}

#[test]
fn signed_scope_rejects_ambiguous_addresses_and_threads() {
    let human = Keys::generate();
    let worker = Keys::generate();
    let recipient = worker.public_key();
    let root = EventId::from_byte_array([0xab; 32]).to_hex();
    let thread = Tag::parse(["e", &root, "", "root"]).unwrap();
    let base = mention(recipient).tag(thread.clone());
    let sign = |builder: EventBuilder| builder.sign_with_keys(&human).unwrap();
    let valid = sign(base.clone().custom_created_at(Timestamp::from(NOW + 60)));
    assert_eq!(scope(&valid, recipient, NOW).unwrap().root.to_hex(), root);
    assert!(scope(&valid, recipient, NOW - 1).is_err());
    let mut tampered = valid;
    tampered.content.push('!');
    assert!(scope(&tampered, recipient, NOW).is_err());

    let self_signed = base
        .clone()
        .allow_self_tagging()
        .sign_with_keys(&worker)
        .unwrap();
    assert!(scope(&self_signed, recipient, NOW).is_err());
    for invalid in [
        EventBuilder::new(Kind::TextNote, "review")
            .tags([
                Tag::parse(["h", CHANNEL]).unwrap(),
                Tag::public_key(recipient),
            ])
            .custom_created_at(NOW.into()),
        base.clone().tag(thread),
        base.clone().tag(Tag::public_key(recipient)),
        base.clone().tag(Tag::parse(["h", CHANNEL]).unwrap()),
        mention(recipient).tag(Tag::parse(["e", &root.to_uppercase(), "", "reply"]).unwrap()),
        mention(Keys::generate().public_key()),
    ] {
        assert!(scope(&sign(invalid), recipient, NOW).is_err());
    }
}

#[test]
fn handoffs_and_returns_obey_the_same_utf8_byte_limit() {
    let coordinator = Keys::generate();
    let worker = Keys::generate().public_key();
    let sender = coordinator.public_key();
    let request = mention(sender).sign_with_keys(&Keys::generate()).unwrap();
    assert!(handoff(&request, sender, sender, "work", NOW).is_err());
    assert!(IncomingHandoff::parse(&request, sender, NOW).is_err());
    let limit = "é".repeat(30_000);
    let sent = handoff(&request, sender, worker, &limit, NOW)
        .unwrap()
        .custom_created_at(Timestamp::from(NOW))
        .sign_with_keys(&coordinator)
        .unwrap();
    let work = IncomingHandoff::parse(&sent, worker, NOW).unwrap();
    assert_eq!(work.trigger(), sent.id);
    assert_eq!(work.scope(), scope(&request, sender, NOW).unwrap());
    assert!(work.complete(&limit, Completion::Reported, false).is_ok());
    for invalid in ["\t \n", &format!("{limit}x")] {
        assert!(handoff(&request, sender, worker, invalid, NOW).is_err());
        assert!(work.complete(invalid, Completion::Failed, false).is_err());
    }
}

#[test]
fn malformed_or_replayed_results_cannot_become_new_returns() {
    let sender = Keys::generate();
    let worker = Keys::generate();
    let recipient = worker.public_key();
    let request = mention(sender.public_key())
        .sign_with_keys(&Keys::generate())
        .unwrap();
    let delegate = handoff(&request, sender.public_key(), recipient, "work", NOW).unwrap();
    let sign = |builder: EventBuilder| {
        builder
            .custom_created_at(NOW.into())
            .sign_with_keys(&sender)
            .unwrap()
    };
    let marker = Tag::parse(["buzz-completion", "1", "reported", "urgent"]).unwrap();
    assert!(completion(&sign(mention(recipient).tag(marker))).is_err());
    for tag in [
        Tag::parse(["buzz-completion", "2", "reported", "routine"]).unwrap(),
        Tag::parse(["buzz-completion", "1", "unknown", "urgent"]).unwrap(),
        Tag::parse(["buzz-completion", "1", "failed", "later"]).unwrap(),
        Tag::parse(["buzz-completion", "1", "failed"]).unwrap(),
    ] {
        let malformed = sign(delegate.clone().tag(tag));
        assert!(completion(&malformed).is_err());
        assert!(IncomingHandoff::parse(&malformed, recipient, NOW).is_err());
    }
    let outcome = complete(
        &sign(delegate),
        recipient,
        "done",
        Completion::Reported,
        true,
        NOW,
    )
    .unwrap()
    .custom_created_at(NOW.into())
    .sign_with_keys(&worker)
    .unwrap();
    assert!(complete(
        &outcome,
        sender.public_key(),
        "again",
        Completion::Reported,
        false,
        NOW
    )
    .is_err());
    assert!(handoff(&outcome, sender.public_key(), recipient, "follow up", NOW).is_ok());
}
