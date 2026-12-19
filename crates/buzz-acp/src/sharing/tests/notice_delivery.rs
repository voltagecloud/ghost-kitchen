use super::*;

#[tokio::test]
async fn refusal_retries_keep_their_budget_across_restart_and_reject_another_thread() {
    let directory = tempfile::tempdir().unwrap();
    let (mut client, trigger) = fixture(
        "ws://127.0.0.1:1".into(),
        Keys::generate().public_key(),
        directory.path().into(),
    );
    let root = client.scope.root;
    let event = EventBuilder::new(Kind::Custom(9), "refusal")
        .tags([
            Tag::parse(["h", &client.scope.channel.to_string()]).unwrap(),
            Tag::parse(["e", &root.to_hex(), "", "root"]).unwrap(),
        ])
        .sign_with_keys(&client.keys)
        .unwrap();
    let mut outbox = notices::Outbox::new(directory.path().into());
    outbox.reserve(trigger.id, event.clone()).unwrap();
    client.scope.root = event.id;
    assert!(outbox
        .next(0)
        .unwrap()
        .unwrap()
        .prepare(&client)
        .await
        .is_err());
    client.scope.root = root;
    let mut now = 0;
    for (attempt, delay) in [10, 20, 40, 60, 60, 60, 60, 60].into_iter().enumerate() {
        let mut reopened = notices::Outbox::new(directory.path().into());
        let due = reopened.next(now).unwrap().unwrap();
        assert_eq!(due.record().attempts as usize, attempt);
        assert_eq!(due.record().event, event);
        assert!(due.prepare(&client).await.unwrap().is_some());
        now += delay;
        assert!(reopened.next(now - 1).unwrap().is_none());
    }
    assert!(outbox.next(u64::MAX).unwrap().is_none());
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn outbox_replays_exact_signatures_and_bounds_storage() {
    let directory = tempfile::tempdir().unwrap();
    let (client, trigger) = fixture(
        "ws://127.0.0.1:1".into(),
        Keys::generate().public_key(),
        directory.path().into(),
    );
    let owner = &client.keys;
    let event = EventBuilder::new(Kind::Custom(9), "refusal")
        .tags([
            Tag::parse(["h", &client.scope.channel.to_string()]).unwrap(),
            Tag::parse(["e", &client.scope.root.to_hex(), "", "root"]).unwrap(),
        ])
        .sign_with_keys(owner)
        .unwrap();
    let mut outbox = notices::Outbox::new(directory.path().into());
    outbox.reserve(trigger.id, event.clone()).unwrap();
    // Simulate a crash before rename, with both an incomplete write and
    // a complete but uncommitted copy of the original, immediately due notice.
    let committed = directory.path().join(format!("{}.json", trigger.id));
    std::fs::write(directory.path().join(".tmpABC123"), b"{").unwrap();
    std::fs::copy(&committed, directory.path().join(".tmpXYZ789")).unwrap();
    // Crash after persisting the attempt, before the relay can acknowledge it.
    let due = outbox.next(0).unwrap().unwrap();
    assert!(due.prepare(&client).await.unwrap().is_some());
    let mut recovered = notices::Outbox::new(directory.path().into());
    assert!(recovered.next(9).unwrap().is_none());
    let retry = recovered.next(10).unwrap().unwrap();
    assert_eq!(retry.record().event, event);
    retry.retire().unwrap();
    assert!(recovered.next(10).unwrap().is_none());
    assert!(!committed.exists());
    let huge = EventBuilder::new(Kind::Custom(9), "x".repeat(5000))
        .sign_with_keys(owner)
        .unwrap();
    assert!(outbox.reserve(huge.id, huge).is_err());
    for i in 0..32 {
        outbox
            .reserve(nostr::EventId::from_byte_array([i; 32]), event.clone())
            .unwrap();
    }
    assert!(outbox
        .reserve(nostr::EventId::from_byte_array([33; 32]), event)
        .is_err());
}

#[tokio::test]
async fn damaged_or_misdirected_notices_never_reach_publication() {
    let directory = tempfile::tempdir().unwrap();
    let (client, trigger) = fixture(
        "ws://127.0.0.1:1".into(),
        Keys::generate().public_key(),
        directory.path().into(),
    );
    let channel = client.scope.channel;
    let refusal = |channel: uuid::Uuid| {
        EventBuilder::new(Kind::Custom(9), "refused").tags([
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::parse(["e", &trigger.id.to_hex(), "", "root"]).unwrap(),
        ])
    };
    let peer = Keys::generate();
    let wrong_author = refusal(channel).sign_with_keys(&peer).unwrap();
    let other_channel = refusal(uuid::Uuid::new_v4())
        .sign_with_keys(&client.keys)
        .unwrap();
    let addressed = refusal(channel)
        .tag(Tag::public_key(peer.public_key()))
        .sign_with_keys(&client.keys)
        .unwrap();
    let mut tampered = refusal(channel).sign_with_keys(&client.keys).unwrap();
    tampered.content.push('!');
    for (label, event) in [
        ("wrong author", wrong_author),
        ("wrong channel", other_channel),
        ("addressed refusal", addressed),
        ("invalid signature", tampered),
    ] {
        let mut outbox = notices::Outbox::new(directory.path().into());
        outbox.reserve(trigger.id, event).unwrap();
        let due = outbox.next(0).unwrap().unwrap();
        assert!(due.prepare(&client).await.is_err(), "{label}");
        let unchanged = outbox.next(0).unwrap().unwrap();
        assert_eq!(unchanged.record().attempts, 0, "{label}");
        unchanged.retire().unwrap();
    }
}

#[tokio::test]
async fn restored_fallback_must_answer_the_recorded_handoff() {
    use buzz_sdk::sharing::task::{self, Completion};
    let directory = tempfile::tempdir().unwrap();
    let (mut client, _) = fixture(
        "ws://127.0.0.1:1".into(),
        Keys::generate().public_key(),
        directory.path().into(),
    );
    let peer = Keys::generate();
    let worker = client.keys.public_key();
    let request = EventBuilder::new(Kind::Custom(9), "task")
        .tags([
            Tag::parse(["h", &client.scope.channel.to_string()]).unwrap(),
            Tag::public_key(peer.public_key()),
        ])
        .sign_with_keys(&Keys::generate())
        .unwrap();
    client.scope.root = request.id;
    let now = Timestamp::now().as_secs();
    let source = task::handoff(&request, peer.public_key(), worker, "review", now)
        .unwrap()
        .sign_with_keys(&peer)
        .unwrap();
    let work = task::IncomingHandoff::parse(&source, worker, now).unwrap();
    let signed = |outcome| {
        work.complete("terminal", outcome, false)
            .unwrap()
            .sign_with_keys(&client.keys)
            .unwrap()
    };
    let fallback = signed(Completion::Failed);
    assert!(client.valid_completion(source.id, &fallback));
    assert!(!client.valid_completion(source.id, &signed(Completion::Reported)));
    assert!(!client.valid_completion(request.id, &fallback));

    let mut outbox = notices::Outbox::new(directory.path().into());
    outbox.reserve_completion(request.id, fallback).unwrap();
    let mut reopened = notices::Outbox::new(directory.path().into());
    let due = reopened.next(0).unwrap().unwrap();
    assert!(due.prepare(&client).await.is_err());
    let unchanged = reopened.next(0).unwrap().unwrap();
    assert_eq!(unchanged.record().attempts, 0);
    assert_eq!(unchanged.record().lookup_failures, 0);
}
