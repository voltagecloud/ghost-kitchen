#![no_main]

use buzz_sdk::sharing::task::{self, Completion, IncomingHandoff};
use libfuzzer_sys::fuzz_target;
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

const NOW: u64 = 1_800_000_000;

fuzz_target!(|input: (u8, u8, &[u8])| {
    let (flags, ahead, bytes) = input;
    let human = Keys::parse(&"01".repeat(32)).unwrap();
    let sender = Keys::parse(&"02".repeat(32)).unwrap();
    let worker = Keys::parse(&"03".repeat(32)).unwrap();
    let request = EventBuilder::new(Kind::Custom(9), "request")
        .tags([
            Tag::parse(["h", "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10"]).unwrap(),
            Tag::public_key(sender.public_key()),
        ])
        .custom_created_at(Timestamp::from(NOW))
        .sign_with_keys(&human)
        .unwrap();
    let mut builder = task::handoff(
        &request,
        sender.public_key(),
        worker.public_key(),
        "delegate",
        NOW,
    )
    .unwrap();
    if flags & 1 != 0 {
        builder = builder.tag(Tag::parse(["buzz-completion", "1", "failed", "routine"]).unwrap());
    }
    if flags & 2 != 0 {
        builder = builder.tag(Tag::parse(["buzz-parent", &request.id.to_hex()]).unwrap());
    }
    if flags & 4 != 0 {
        builder = builder.tag(Tag::parse(["buzz-completion", "1", "unknown", "urgent"]).unwrap());
    }
    let incoming = builder
        .custom_created_at(Timestamp::from(NOW + u64::from(ahead)))
        .sign_with_keys(&sender)
        .unwrap();
    let recipient = if flags & 8 != 0 {
        human.public_key()
    } else {
        worker.public_key()
    };
    let parsed = IncomingHandoff::parse(&incoming, recipient, NOW);
    if flags & 15 != 0 || ahead > 60 {
        assert!(parsed.is_err());
        return;
    }
    let work = parsed.unwrap();
    assert_eq!(work.trigger(), incoming.id);
    let text = String::from_utf8_lossy(bytes);
    let outcome = if flags & 16 != 0 {
        Completion::Reported
    } else {
        Completion::Failed
    };
    let urgent = flags & 32 != 0;
    let response = work.complete(&text, outcome, urgent);
    if text.trim().is_empty() || text.len() > 60_000 {
        assert!(response.is_err());
        return;
    }
    let result = response
        .unwrap()
        .custom_created_at(Timestamp::from(NOW + 60))
        .sign_with_keys(&worker)
        .unwrap();
    assert_eq!(
        task::scope(&result, sender.public_key(), NOW).unwrap(),
        work.scope()
    );
    assert_eq!(
        task::origin(&result).unwrap(),
        Some(task::Origin {
            request: request.id,
            agent: sender.public_key(),
            parent: incoming.id,
        })
    );
    assert_eq!(task::completion(&result).unwrap(), Some((outcome, urgent)));
    assert!(IncomingHandoff::parse(&result, sender.public_key(), NOW).is_err());
    assert!(
        task::handoff(
            &result,
            sender.public_key(),
            worker.public_key(),
            "new work",
            NOW
        )
        .is_ok()
    );
});
