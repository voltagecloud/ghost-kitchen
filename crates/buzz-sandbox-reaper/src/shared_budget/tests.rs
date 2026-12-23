use super::*;
use buzz_backend_kubernetes::sandbox_fake;
use buzz_sdk::sharing::task::{Origin, Scope};
use nostr::{EventId, Keys, PublicKey};

fn task() -> Task {
    let human = Keys::generate().public_key();
    let agent = Keys::generate().public_key();
    let id = EventId::from_byte_array([1; 32]);
    Task {
        scope: Scope {
            channel: uuid::Uuid::new_v4(),
            root: id,
        },
        requester: human,
        origin_requester: human,
        agent,
        owner: human,
        origin: Origin {
            request: id,
            agent,
            parent: id,
        },
        human,
        gateway: None,
        origin_owner: human,
        trigger: id,
        handoff: false,
        requester_owner: None,
        created_at: 100,
        requested_at: 100,
    }
}

#[tokio::test]
async fn journal_round_trip_replay_and_failed_write_preserve_budget() {
    let state = sandbox_fake::Shared::default();
    let client = sandbox_fake::client(&state);
    let base = task();
    state.lock().unwrap().fail_secret_create_responses = 1;
    assert!(matches!(
        admit(
            client.clone(),
            "agents",
            "ws://relay.test",
            (&base, "assignment"),
            101,
            false,
            false,
        )
        .await,
        Err(Error::Storage)
    ));
    admit(
        client.clone(),
        "agents",
        "ws://relay.test",
        (&base, "assignment"),
        101,
        false,
        false,
    )
    .await
    .unwrap();
    let first = Task {
        handoff: true,
        requester_owner: None,
        requester: base.agent,
        agent: Keys::generate().public_key(),
        trigger: EventId::from_byte_array([2; 32]),
        ..base
    };
    // The real kube request path must return an error when persistence failed.
    state.lock().unwrap().fail_secret_updates = 1;
    assert!(matches!(
        admit(
            client.clone(),
            "agents",
            "ws://relay.test",
            (&first, "assignment"),
            102,
            false,
            false,
        )
        .await,
        Err(Error::Storage)
    ));
    admit(
        client.clone(),
        "agents",
        "ws://relay.test",
        (&first, "assignment"),
        102,
        false,
        false,
    )
    .await
    .unwrap();
    admit(
        client.clone(),
        "agents",
        "ws://relay.test",
        (&first, "assignment"),
        103,
        false,
        false,
    )
    .await
    .unwrap();
    let secrets = state.lock().unwrap().secrets.clone();
    assert_eq!(secrets.len(), 1);
    let stored: Secret = serde_json::from_value(secrets.values().next().unwrap().clone()).unwrap();
    let journal: Budgets = serde_json::from_slice(&stored.data.unwrap()[DATA].0).unwrap();
    let encoded = serde_json::to_value(&journal).unwrap();
    assert_eq!(
        encoded["tasks"][Budget::key(&base)]["receipts"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let expired = base.requested_at + buzz_sdk::sharing::budget::LIFETIME_SECONDS;
    assert!(matches!(
        admit(
            client,
            "agents",
            "ws://relay.test",
            (&base, "assignment"),
            expired,
            false,
            false
        )
        .await,
        Err(Error::Refused(_))
    ));
}

#[tokio::test]
async fn concurrent_distinct_handoffs_cannot_lose_a_reserved_admission() {
    let state = sandbox_fake::Shared::default();
    let client = sandbox_fake::client(&state);
    let base = task();
    admit(
        client.clone(),
        "agents",
        "ws://relay.test",
        (&base, "assignment"),
        101,
        false,
        false,
    )
    .await
    .unwrap();
    let first = Task {
        handoff: true,
        requester_owner: None,
        requester: base.agent,
        agent: Keys::generate().public_key(),
        trigger: EventId::from_byte_array([2; 32]),
        ..base
    };
    let second = Task {
        agent: Keys::generate().public_key(),
        trigger: EventId::from_byte_array([3; 32]),
        ..first
    };
    let (a, b) = tokio::join!(
        admit(
            client.clone(),
            "agents",
            "ws://relay.test",
            (&first, "assignment"),
            102,
            false,
            false,
        ),
        admit(
            client.clone(),
            "agents",
            "ws://relay.test",
            (&second, "assignment"),
            102,
            false,
            false,
        )
    );
    a.unwrap();
    b.unwrap();
    let stored: Secret = serde_json::from_value(
        state
            .lock()
            .unwrap()
            .secrets
            .values()
            .next()
            .unwrap()
            .clone(),
    )
    .unwrap();
    let journal: Budgets = serde_json::from_slice(&stored.data.unwrap()[DATA].0).unwrap();
    assert_eq!(
        serde_json::to_value(journal).unwrap()["tasks"][Budget::key(&base)]["receipts"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

/// A return is what the journal says it is. Admission conditional on a
/// return refuses anything else before writing.
#[tokio::test]
async fn only_a_journal_return_is_a_return_and_a_conditional_admission_writes_nothing_else() {
    let state = sandbox_fake::Shared::default();
    let client = sandbox_fake::client(&state);
    let relay = "ws://relay.test";
    let base = task();
    admit(
        client.clone(),
        "agents",
        relay,
        (&base, "assignment"),
        101,
        false,
        false,
    )
    .await
    .unwrap();
    let worker = Keys::generate().public_key();
    let handoff = Task {
        handoff: true,
        requester: base.agent,
        agent: worker,
        trigger: EventId::from_byte_array([2; 32]),
        ..base
    };
    // Not in the journal yet: its return would not be one.
    let back = Task {
        handoff: true,
        requester: worker,
        agent: base.agent,
        trigger: EventId::from_byte_array([3; 32]),
        origin: Origin {
            parent: handoff.trigger,
            ..base.origin
        },
        ..base
    };
    assert!(!is_return(client.clone(), "agents", relay, &back, 102)
        .await
        .unwrap());
    admit(
        client.clone(),
        "agents",
        relay,
        (&handoff, "assignment"),
        102,
        false,
        false,
    )
    .await
    .unwrap();
    assert!(is_return(client.clone(), "agents", relay, &back, 103)
        .await
        .unwrap());
    // The worker's new handoff citing the human's task is not a return.
    let onward = Task {
        handoff: true,
        requester: worker,
        agent: Keys::generate().public_key(),
        trigger: EventId::from_byte_array([4; 32]),
        origin: Origin {
            parent: handoff.trigger,
            ..base.origin
        },
        ..base
    };
    assert!(!is_return(client.clone(), "agents", relay, &onward, 103)
        .await
        .unwrap());
    let before = state.lock().unwrap().secrets.clone();
    assert!(matches!(
        admit(
            client.clone(),
            "agents",
            relay,
            (&onward, "assignment"),
            103,
            true,
            false
        )
        .await,
        Err(Error::NotReturn)
    ));
    assert_eq!(
        state.lock().unwrap().secrets,
        before,
        "a refused task was written"
    );
    admit(
        client.clone(),
        "agents",
        relay,
        (&back, "assignment"),
        103,
        true,
        false,
    )
    .await
    .unwrap();
}

const RELAY: &str = "ws://relay.test";

fn stored(state: &sandbox_fake::Shared) -> serde_json::Value {
    let secrets = state.lock().unwrap().secrets.clone();
    assert_eq!(secrets.len(), 1);
    let secret: Secret = serde_json::from_value(secrets.values().next().unwrap().clone()).unwrap();
    serde_json::from_slice(&secret.data.unwrap()[DATA].0).unwrap()
}

fn stored_deliveries(state: &sandbox_fake::Shared) -> serde_json::Value {
    let secrets = state.lock().unwrap().secrets.clone();
    let secret: Secret = serde_json::from_value(secrets.values().next().unwrap().clone()).unwrap();
    serde_json::from_slice(&secret.data.unwrap()[DELIVERIES].0).unwrap()
}

/// A human reply `n` in the thread of `root`, addressed to `agent`.
fn reply(root: &Task, n: u8, agent: PublicKey) -> Task {
    let id = EventId::from_byte_array([n; 32]);
    Task {
        trigger: id,
        agent,
        origin: Origin {
            request: id,
            agent,
            parent: id,
        },
        origin_requester: root.human,
        created_at: 100,
        requested_at: 100,
        ..*root
    }
}

async fn run(
    client: &kube::Client,
    task: &Task,
    now: u64,
    running: bool,
) -> Result<Attribution, Error> {
    admit(
        client.clone(),
        "agents",
        RELAY,
        (task, "assignment"),
        now,
        false,
        running,
    )
    .await
}

#[tokio::test]
async fn attribution_records_start_request_and_correction() {
    let state = sandbox_fake::Shared::default();
    let client = sandbox_fake::client(&state);
    let start = task();
    let agent = start.agent;
    let requester = start.human;
    let got = run(&client, &start, 101, false).await.unwrap();
    assert_eq!(
        got,
        Attribution {
            requester,
            kind: Kind::Start
        }
    );
    let request = reply(&start, 2, agent);
    assert_eq!(
        run(&client, &request, 102, false).await.unwrap().kind,
        Kind::Request
    );
    let correction = reply(&start, 3, agent);
    let got = run(&client, &correction, 103, true).await.unwrap();
    assert_eq!(
        got,
        Attribution {
            requester,
            kind: Kind::Correction
        }
    );
    let journal = stored(&state);
    assert_eq!(journal["version"], 1);
    assert_eq!(
        stored_deliveries(&state)["deliveries"]
            .as_object()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        journal["tasks"].as_object().unwrap().len(),
        3,
        "each is charged"
    );
}

#[tokio::test]
async fn a_replay_after_a_restart_returns_the_first_attribution_and_charges_once() {
    let state = sandbox_fake::Shared::default();
    let client = sandbox_fake::client(&state);
    let start = task();
    let request = reply(&start, 2, start.agent);
    run(&client, &request, 102, false).await.unwrap();
    let before = stored(&state);
    // The harness retries after a crash, now reporting a running turn: the
    // committed record wins and nothing more is charged or stored.
    let again = run(&client, &request, 150, true).await.unwrap();
    assert_eq!(again.kind, Kind::Request);
    assert_eq!(stored(&state), before);
}

#[tokio::test]
async fn a_lost_write_acknowledgement_commits_the_pair_once() {
    let state = sandbox_fake::Shared::default();
    let client = sandbox_fake::client(&state);
    let start = task();
    // Crash with the write acknowledgement lost.
    state.lock().unwrap().fail_secret_create_responses = 1;
    assert!(matches!(
        run(&client, &start, 101, false).await,
        Err(Error::Storage)
    ));
    // The fake applies the write and loses the acknowledgement: the budget
    // and its delivery are both there or both absent, never one of them.
    let journal = stored(&state);
    assert_eq!(
        stored_deliveries(&state)["deliveries"]
            .as_object()
            .unwrap()
            .len(),
        journal["tasks"].as_object().unwrap().len()
    );
    // The retry converges on one budget and one delivery.
    run(&client, &start, 102, false).await.unwrap();
    run(&client, &start, 103, false).await.unwrap();
    let journal = stored(&state);
    assert_eq!(journal["tasks"].as_object().unwrap().len(), 1);
    assert_eq!(
        stored_deliveries(&state)["deliveries"]
            .as_object()
            .unwrap()
            .len(),
        1
    );
    let receipts = journal["tasks"][Budget::key(&start)]["receipts"]
        .as_array()
        .unwrap();
    assert_eq!(receipts.len(), 1, "charged once");
}

#[tokio::test]
async fn a_budget_refusal_commits_no_delivery() {
    let state = sandbox_fake::Shared::default();
    let client = sandbox_fake::client(&state);
    let start = task();
    run(&client, &start, 101, false).await.unwrap();
    let before = stored(&state);
    // A handoff whose parent was never admitted is refused by the budget.
    let orphan = Task {
        handoff: true,
        requester: Keys::generate().public_key(),
        trigger: EventId::from_byte_array([9; 32]),
        ..start
    };
    assert!(matches!(
        run(&client, &orphan, 102, false).await,
        Err(Error::Refused(_))
    ));
    assert_eq!(stored(&state), before, "a refusal writes nothing");
    // An expired request is refused before anything is created.
    let expired = start.requested_at + buzz_sdk::sharing::budget::LIFETIME_SECONDS;
    let late = reply(&start, 7, start.agent);
    assert!(run(&client, &late, expired, false).await.is_err());
    assert!(stored_deliveries(&state)["deliveries"]
        .as_object()
        .unwrap()
        .get(&delivery_key(&late))
        .is_none());
}

#[tokio::test]
async fn one_event_mentioning_two_agents_is_two_turns() {
    let state = sandbox_fake::Shared::default();
    let client = sandbox_fake::client(&state);
    let first = task();
    let second_agent = Keys::generate().public_key();
    let second = Task {
        agent: second_agent,
        origin: Origin {
            agent: second_agent,
            ..first.origin
        },
        ..first
    };
    run(&client, &first, 101, false).await.unwrap();
    run(&client, &second, 101, false).await.unwrap();
    let journal = stored(&state);
    assert_eq!(journal["tasks"].as_object().unwrap().len(), 2);
    assert_eq!(
        stored_deliveries(&state)["deliveries"]
            .as_object()
            .unwrap()
            .len(),
        2
    );
    assert_ne!(delivery_key(&first), delivery_key(&second));
}

#[tokio::test]
async fn a_version_one_journal_migrates_and_keeps_its_budgets() {
    let state = sandbox_fake::Shared::default();
    let client = sandbox_fake::client(&state);
    let start = task();
    run(&client, &start, 101, false).await.unwrap();
    // Rewrite the stored Secret as the first release left it: no deliveries.
    let journal = stored(&state);
    let (_, name) = journal_name(RELAY).unwrap();
    let api: Api<Secret> = Api::namespaced(client.clone(), "agents");
    let mut prior = api.get(&name).await.unwrap();
    prior.data = None;
    prior.string_data = Some(BTreeMap::from([(DATA.into(), journal.to_string())]));
    api.replace(&name, &PostParams::default(), &prior)
        .await
        .unwrap();
    // An admitted pre-migration trigger replays without a second charge.
    run(&client, &start, 102, false).await.unwrap();
    let migrated = stored(&state);
    assert_eq!(migrated["version"], 1);
    assert_eq!(migrated["tasks"].as_object().unwrap().len(), 1);
    assert_eq!(
        migrated["tasks"][Budget::key(&start)]["receipts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

/// What the first release's manager decodes: `deny_unknown_fields`, one key.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct V1Journal {
    version: u32,
    relay: String,
    tasks: BTreeMap<String, Budget>,
}

/// Rollback: a Secret written with deliveries is read whole by the first
/// release, and a replay after the upgrade charges nothing.
#[tokio::test]
async fn a_journal_with_deliveries_is_readable_by_the_version_one_reader() {
    let state = sandbox_fake::Shared::default();
    let client = sandbox_fake::client(&state);
    let start = task();
    run(&client, &start, 101, false).await.unwrap();
    run(&client, &reply(&start, 2, start.agent), 102, false)
        .await
        .unwrap();
    assert!(!stored_deliveries(&state)["deliveries"]
        .as_object()
        .unwrap()
        .is_empty());
    let secrets = state.lock().unwrap().secrets.clone();
    let secret: Secret = serde_json::from_value(secrets.values().next().unwrap().clone()).unwrap();
    // The v1 manager reads only DATA and the label.
    let v1: V1Journal = serde_json::from_slice(&secret.data.as_ref().unwrap()[DATA].0).unwrap();
    assert_eq!(v1.version, 1);
    assert_eq!(v1.relay, "ws://relay.test");
    assert_eq!(v1.tasks.len(), 2, "no budget is lost");
    assert_eq!(secret.metadata.labels.unwrap()[LABEL], "v1");
    // The v1 manager rewrites the Secret without deliveries; upgrading again
    // keeps the budgets and a replayed trigger is not charged twice.
    let (_, name) = journal_name(RELAY).unwrap();
    let api: Api<Secret> = Api::namespaced(client.clone(), "agents");
    let mut prior = api.get(&name).await.unwrap();
    let kept = prior.data.take().unwrap().remove(DATA).unwrap().0;
    prior.string_data = Some(BTreeMap::from([(
        DATA.into(),
        String::from_utf8(kept).unwrap(),
    )]));
    api.replace(&name, &PostParams::default(), &prior)
        .await
        .unwrap();
    run(&client, &start, 103, false).await.unwrap();
    let after = stored(&state);
    assert_eq!(after["tasks"].as_object().unwrap().len(), 2);
    assert_eq!(
        after["tasks"][Budget::key(&start)]["receipts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn concurrent_fresh_ids_reserve_one_delivery_and_leave_room_for_distinct_work() {
    let state = sandbox_fake::Shared::default();
    let client = sandbox_fake::client(&state);
    let base = task();
    let first = Task {
        handoff: true,
        requester: base.agent,
        agent: Keys::generate().public_key(),
        trigger: EventId::from_byte_array([2; 32]),
        ..base
    };
    let retry = Task {
        trigger: EventId::from_byte_array([3; 32]),
        ..first
    };
    let (a, b) = tokio::join!(
        run(&client, &first, 101, false),
        run(&client, &retry, 102, true)
    );
    let winner = match (a, b) {
        (Ok(_), Err(Error::Duplicate)) => first,
        (Err(Error::Duplicate), Ok(_)) => retry,
        other => panic!("expected exactly one admission: {other:?}"),
    };
    run(&client, &winner, 103, true).await.unwrap();
    assert_eq!(
        stored_deliveries(&state)["deliveries"]
            .as_object()
            .unwrap()
            .len(),
        1
    );
    let distinct = Task {
        trigger: EventId::from_byte_array([4; 32]),
        ..first
    };
    admit(
        client,
        "agents",
        RELAY,
        (&distinct, "another assignment"),
        104,
        false,
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        stored(&state)["tasks"][Budget::key(&base)]["receipts"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

/// Grow the stored deliveries to `bytes` with other tasks' unexpired ones.
fn pad(state: &sandbox_fake::Shared, bytes: usize) {
    let mut state = state.lock().unwrap();
    let stored = state.secrets.values_mut().next().unwrap();
    let mut secret: Secret = serde_json::from_value(stored.clone()).unwrap();
    let data = secret.data.as_mut().unwrap();
    let mut saved: Deliveries = serde_json::from_slice(&data[DELIVERIES].0).unwrap();
    let entry = saved.deliveries.values().next().unwrap().clone();
    for n in 0.. {
        saved.deliveries.insert(format!("{n:0>129}"), entry.clone());
        if n % 100 == 0 && serde_json::to_vec(&saved).unwrap().len() > bytes {
            break;
        }
    }
    data.get_mut(DELIVERIES).unwrap().0 = serde_json::to_vec(&saved).unwrap();
    *stored = serde_json::to_value(&secret).unwrap();
}

/// An owner's own handoffs have no count limit, so storage is what a runaway
/// loop reaches. It must not take the owner's requests or due results with it.
#[tokio::test]
async fn a_nearly_full_journal_refuses_only_new_handoffs() {
    let state = sandbox_fake::Shared::default();
    let client = sandbox_fake::client(&state);
    let admit = |task: Task| {
        let client = client.clone();
        async move {
            let relay = "ws://relay.test";
            super::admit(client, "agents", relay, (&task, "work"), 102, false, false).await
        }
    };
    let base = task();
    let worker = Keys::generate().public_key();
    let handoff = |id: u8, agent| Task {
        handoff: true,
        requester_owner: Some(base.human),
        requester: base.agent,
        agent,
        trigger: EventId::from_byte_array([id; 32]),
        ..base
    };
    let first = handoff(2, worker);
    admit(base).await.unwrap();
    admit(first).await.unwrap();

    pad(&state, MAX_HANDOFF_BYTES);

    let refused = admit(handoff(3, Keys::generate().public_key())).await;
    assert!(matches!(refused, Err(Error::Capacity)), "{refused:?}");
    admit(first).await.expect("a replay charges nothing");
    let result = Task {
        requester: worker,
        agent: base.agent,
        trigger: EventId::from_byte_array([4; 32]),
        origin: Origin {
            parent: first.trigger,
            ..base.origin
        },
        ..first
    };
    admit(result).await.expect("a due result");
    let id = EventId::from_byte_array([5; 32]);
    let request = Task {
        trigger: id,
        origin: Origin {
            request: id,
            parent: id,
            ..base.origin
        },
        ..base
    };
    admit(request).await.expect("a new human request");
}

/// The journal of an owner whose agents keep handing off: finished work drops
/// off the old end, so the size levels out and nothing is refused.
#[tokio::test]
async fn finished_handoffs_are_cleared_as_new_ones_arrive() {
    const STEP: u64 = 180;
    let state = sandbox_fake::Shared::default();
    let client = sandbox_fake::client(&state);
    let relay = "ws://relay.test";
    let base = task();
    let worker = Keys::generate().public_key();
    let event = |n: u64| {
        let mut bytes = [0xab; 32];
        bytes[..8].copy_from_slice(&n.to_be_bytes());
        EventId::from_byte_array(bytes)
    };
    let start = base.requested_at;
    let work = |n: u64, parent| Task {
        handoff: true,
        requester_owner: Some(base.human),
        requester: base.agent,
        agent: worker,
        trigger: event(2 * n),
        created_at: start + n * STEP,
        origin: Origin {
            parent,
            ..base.origin
        },
        ..base
    };
    let answer = |n: u64| Task {
        requester: worker,
        agent: base.agent,
        trigger: event(2 * n + 1),
        ..work(n, event(2 * n))
    };
    let send = |task: Task, now: u64| {
        let client = client.clone();
        async move {
            let text = task.trigger.to_hex();
            super::admit(client, "agents", relay, (&task, &text), now, false, false).await
        }
    };
    let journal = || {
        let state = state.lock().unwrap();
        let secret = state.secrets.values().next().unwrap().clone();
        let secret: Secret = serde_json::from_value(secret).unwrap();
        let bytes: usize = secret
            .data
            .as_ref()
            .unwrap()
            .values()
            .map(|v| v.0.len())
            .sum();
        (
            bytes,
            load(Some(&secret), "ws://relay.test/")
                .or_else(|_| load(Some(&secret), relay))
                .unwrap(),
        )
    };
    send(base, start).await.unwrap();
    // Never answered, so it must outlive everything that finishes after it.
    let open = Task {
        agent: Keys::generate().public_key(),
        trigger: event(9_000_000),
        ..work(1, base.trigger)
    };
    send(open, start + STEP).await.unwrap();

    // A chain, each round citing the previous result. Without clearing, it
    // needs about twice the space left.
    const ROUNDS: u64 = 100;
    pad(&state, KEEP_BYTES - 64 * 1024);
    let mut parent = base.trigger;
    for n in 1..=ROUNDS {
        let now = start + n * STEP;
        send(work(n, parent), now)
            .await
            .unwrap_or_else(|e| panic!("handoff {n}: {e}"));
        send(answer(n), now)
            .await
            .unwrap_or_else(|e| panic!("result {n}: {e}"));
        parent = answer(n).trigger;
    }
    let now = start + ROUNDS * STEP;
    let (bytes, saved) = journal();
    assert!(bytes <= KEEP_BYTES, "{bytes}");
    let has = |task: &Task| saved.deliveries.contains_key(&delivery_key(task));
    assert!(
        !has(&work(1, base.trigger)) && !has(&answer(1)),
        "the oldest are gone"
    );
    assert!(has(&open), "unfinished work stays");
    for n in ROUNDS - KEEP_FINISHED_SECONDS / STEP + 1..=ROUNDS {
        assert!(has(&answer(n)), "a result from the last hour stays: {n}");
    }
    assert!(
        saved.handoffs.len() < ROUNDS as usize && saved.finished.results.len() < ROUNDS as usize
    );

    // The first handoff cites the request itself, so only the marker knows it
    // already ran. A later replay cites a result that is gone.
    let replay = send(work(1, base.trigger), now).await;
    assert!(matches!(replay, Err(Error::Stale)), "{replay:?}");
    let replay = send(work(2, answer(1).trigger), now).await;
    assert!(matches!(replay, Err(Error::Refused(_))), "{replay:?}");
    let replay = send(answer(1), now).await;
    assert!(matches!(replay, Err(Error::Refused(_))), "{replay:?}");
    // The open handoff can still be answered, and new work still starts.
    let late = Task {
        requester: open.agent,
        agent: base.agent,
        trigger: event(9_000_001),
        origin: Origin {
            parent: open.trigger,
            ..base.origin
        },
        ..open
    };
    send(late, now).await.expect("the open handoff's result");
    send(work(ROUNDS + 1, base.trigger), now)
        .await
        .expect("new work from the request");
}

/// The result an agent is working on stays citable however long that takes.
#[tokio::test]
async fn clearing_keeps_each_tasks_newest_result_and_recent_ones() {
    let base = task();
    let worker = Keys::generate().public_key();
    let mut budget = Budget::new(&base, 100).unwrap();
    for n in 0..3u8 {
        let handoff = Task {
            handoff: true,
            requester_owner: Some(base.human),
            requester: base.agent,
            agent: worker,
            trigger: EventId::from_byte_array([10 + n; 32]),
            ..base
        };
        let result = Task {
            requester: worker,
            agent: base.agent,
            trigger: EventId::from_byte_array([20 + n; 32]),
            origin: Origin {
                parent: handoff.trigger,
                ..base.origin
            },
            ..handoff
        };
        assert!(budget.admit(&handoff, 100).unwrap() && budget.admit(&result, 100).unwrap());
    }
    let mut journal = load(None, "ws://relay.test").unwrap();
    journal.budgets.tasks.insert(Budget::key(&base), budget);
    journal.note_finished(100);
    assert_eq!(journal.clear_finished(16, 99 + KEEP_FINISHED_SECONDS), 0);
    assert_eq!(journal.clear_finished(16, 100 + KEEP_FINISHED_SECONDS), 2);
    assert_eq!(journal.clear_finished(16, u64::MAX), 0);
    let left: Vec<_> = journal.budgets.tasks[&Budget::key(&base)]
        .settled()
        .collect();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].result.0, EventId::from_byte_array([22; 32]));
}
