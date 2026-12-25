use super::*;
use buzz_backend_kubernetes::lifecycle::{
    ENDED_AT, ENDED_REASON, INITIAL_POD, LIFECYCLE, SESSION, THREAD,
};

#[tokio::test]
async fn two_timeouts_follow_only_their_own_committed_abandonment_across_restart() {
    let relay = relay::Relay::start().await;
    let notices = || {
        relay
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.kind.as_u16() == 9)
            .cloned()
            .collect::<Vec<_>>()
    };
    let cluster = sandbox_fake::Shared::default();
    cluster.lock().unwrap().deny_pod_creation = true;
    let identity = register(&cluster, &relay.url).await;
    let manager = manager(&cluster);
    let acquire = || Journal::acquire(manager.cluster(), &identity, "test", 0);
    let mut journal = acquire().await.unwrap();
    // Saturated operator history cannot consume a live admission slot.
    journal.state.exhausted = vec![message("exhausted", None); 16];
    let mut interrupted = None;
    let root = message("start", None);
    let retry = message("retry", Some(&root.id.to_hex()));
    for prompt in [&root, &retry] {
        journal.enqueue(prompt.clone()).await.unwrap();
        journal.state.pending.as_mut().unwrap().attempts = 1;
        // Cancel while the real provider is waiting on the absent Pod.
        let mut recorder = abandonment::Recorder::new(&identity, &mut journal);
        assert!(tokio::time::timeout(
            Duration::from_secs(1),
            manager.start_observed(
                identity.owner,
                identity.keys.public_key(),
                &relay.url,
                prompt,
                None,
                Some(&mut recorder)
            )
        )
        .await
        .is_err());
        journal = acquire().await.unwrap();
        assert!(journal.state.launches.contains_key(&prompt.id.to_hex()));
        if prompt.id == retry.id {
            interrupted = Some(cluster.lock().unwrap().secrets.clone());
        }
        journal.state.pending.as_mut().unwrap().notice = Some(
            worker::failure_notice(
                &identity,
                prompt,
                &buzz_session_control::RefusalCode::LaunchTimeout,
                None,
            )
            .unwrap(),
        );
        journal.complete().await.unwrap();
    }
    abandonment::flush(&manager, &identity, &mut journal)
        .await
        .unwrap();
    assert!(notices().is_empty());
    let original = cluster
        .lock()
        .unwrap()
        .sandboxes
        .values()
        .next()
        .unwrap()
        .clone();
    let mut ended = original.clone();
    ended["spec"]["operatingMode"] = json!("Suspended");
    ended["metadata"]["annotations"][LIFECYCLE] = json!("ended");
    ended["metadata"]["annotations"][ENDED_REASON] = json!("bind-abandoned");
    ended["metadata"]["annotations"][ENDED_AT] = json!("2026-01-01T00:00:00Z");
    // Test stale and incomplete evidence against fresh copies of the persisted inbox.
    let saved = cluster.lock().unwrap().secrets.clone();
    for key in ["uid", SESSION, THREAD, INITIAL_POD, ENDED_AT] {
        let mut stale = ended.clone();
        if key == "uid" {
            stale["metadata"]["uid"] = json!("replacement")
        } else {
            stale["metadata"]["annotations"][key] = json!("different")
        }
        *cluster
            .lock()
            .unwrap()
            .sandboxes
            .values_mut()
            .next()
            .unwrap() = stale;
        let mut restored = acquire().await.unwrap();
        abandonment::flush(&manager, &identity, &mut restored)
            .await
            .unwrap();
        assert!(notices().is_empty(), "{key}");
        cluster.lock().unwrap().secrets = saved.clone();
    }
    *cluster
        .lock()
        .unwrap()
        .sandboxes
        .values_mut()
        .next()
        .unwrap() = ended;
    // Lose four acknowledgements across restarts and then let delivery
    // succeed. An early flush must respect the persisted retry deadline.
    for now in [0, 5, 15, 35] {
        relay
            .lose_next_ack
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut restored = acquire().await.unwrap();
        abandonment::flush_at(&manager, &identity, &mut restored, now)
            .await
            .unwrap();
        let mut early = acquire().await.unwrap();
        abandonment::flush_at(&manager, &identity, &mut early, now + 1)
            .await
            .unwrap();
        assert_eq!(acquire().await.unwrap().state.launches.len(), 1);
    }
    let mut restored = acquire().await.unwrap();
    abandonment::flush_at(&manager, &identity, &mut restored, 75)
        .await
        .unwrap();
    assert!(acquire().await.unwrap().state.launches.is_empty());
    let events = notices();
    assert_eq!(events.len(), 2);
    let mut launches = std::collections::BTreeSet::new();
    let mut replies = std::collections::BTreeSet::new();
    for event in events.iter() {
        event.verify().unwrap();
        for tag in event.tags.iter() {
            let fields = tag.as_slice();
            if fields[0] == "buzz-bind-abandoned" {
                launches.insert(fields[2].clone());
            }
            if fields[0] == "e" && fields[3] == "reply" {
                replies.insert(fields[1].clone());
            }
        }
    }
    assert_eq!(launches.len(), 1);
    // Replay the interruption between the second prompt's attempts against
    // the committed tombstone. No generic checkpoint advice for this prompt.
    cluster.lock().unwrap().secrets = interrupted.unwrap();
    relay
        .events
        .lock()
        .unwrap()
        .retain(|e| e.kind.as_u16() != 9);
    let mut restored = acquire().await.unwrap();
    // The reaper wins while the worker is blocked on its permit. Fail the
    // very next journal write to observe whether it tried another launch.
    let permits = Semaphore::new(0);
    let tombstone = {
        let mut state = cluster.lock().unwrap();
        std::mem::replace(state.sandboxes.values_mut().next().unwrap(), original)
    };
    let commit = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut state = cluster.lock().unwrap();
        *state.sandboxes.values_mut().next().unwrap() = tombstone;
        state.fail_secret_updates = 1;
        permits.add_permits(1);
    };
    let (result, ()) = tokio::join!(
        worker::drain(&manager, &identity, &mut restored, &permits),
        commit
    );
    assert!(result.is_err());
    assert!(
        restored.state.pending.is_none(),
        "first write must complete the prompt without a new attempt"
    );
    let mut restored = acquire().await.unwrap();
    worker::drain(&manager, &identity, &mut restored, &Semaphore::new(1))
        .await
        .unwrap();
    assert!(restored.state.pending.is_none() && restored.state.launches.is_empty());
    assert_eq!(
        notices()
            .iter()
            .filter(|event| event.content.starts_with("Sandbox startup failed"))
            .count(),
        2
    );
    assert!(!notices()
        .iter()
        .any(|event| event.content.contains("checkpoint")));
    assert_eq!(replies, [root.id.to_hex(), retry.id.to_hex()].into());
}
