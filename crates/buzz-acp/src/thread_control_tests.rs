//! End-to-end pause and resume against a fixture relay: the harness judges
//! each control with the shared human test, holds and releases the bound
//! thread's queue, cancels the running turn, keeps results and refuses new
//! work with a notice.
use super::*;
use crate::pool::{AgentPool, ControlSignal};
use crate::queue::QueuedEvent;
use buzz_sdk::gateway::Delegation;
use std::sync::Mutex as StdMutex;

fn now() -> u64 {
    Timestamp::now().as_secs()
}

fn signed(keys: &Keys, kind: u16, tags: Vec<Vec<String>>, content: &str, time: u64) -> Event {
    EventBuilder::new(Kind::Custom(kind), content)
        .tags(tags.into_iter().map(|t| Tag::parse(t).unwrap()))
        .custom_created_at(Timestamp::from(time))
        .sign_with_keys(keys)
        .unwrap()
}

#[derive(Default)]
struct FixtureRelay {
    key: Option<PublicKey>,
    events: StdMutex<Vec<Event>>,
    published: StdMutex<Vec<Event>>,
    fail: std::sync::atomic::AtomicBool,
}

impl FixtureRelay {
    fn matches(filter: &Value, e: &Event) -> bool {
        filter["kinds"]
            .as_array()
            .unwrap()
            .contains(&json!(e.kind.as_u16()))
            && filter
                .get("authors")
                .is_none_or(|a| a.as_array().unwrap().contains(&json!(e.pubkey)))
            && ["d", "p", "h", "e"].iter().all(|tag| {
                filter.get(format!("#{tag}")).is_none_or(|values| {
                    e.tags.iter().any(|t| {
                        t.as_slice().first().map(String::as_str) == Some(tag)
                            && values.as_array().unwrap().contains(&json!(t.as_slice()[1]))
                    })
                })
            })
    }
}

impl Relay for FixtureRelay {
    fn query(&self, filter: Value) -> BoxFuture<'_, Result<Vec<Event>, ()>> {
        Box::pin(async move {
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(());
            }
            let mut found: Vec<Event> = self
                .events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| Self::matches(&filter, e))
                .cloned()
                .collect();
            found.sort_by_key(|e| std::cmp::Reverse(e.created_at));
            // Thread reads page with `since`, `until` (inclusive) and `limit`.
            if filter["kinds"][0].as_u64() == Some(9) {
                let at = |e: &Event| e.created_at.as_secs();
                found.retain(|e| {
                    filter["since"].as_u64().is_none_or(|s| at(e) >= s)
                        && filter["until"].as_u64().is_none_or(|u| at(e) <= u)
                });
                if let Some(limit) = filter["limit"].as_u64() {
                    found.truncate(limit as usize);
                }
            }
            if matches!(filter["kinds"][0].as_u64(), Some(0 | 13534 | 39002)) {
                let mut seen = Vec::new();
                found.retain(|e| {
                    let fresh = !seen.contains(&e.pubkey);
                    seen.push(e.pubkey);
                    fresh
                });
            }
            Ok(found)
        })
    }

    fn relay_key(&self) -> BoxFuture<'_, Result<PublicKey, ()>> {
        Box::pin(async move { self.key.ok_or(()) })
    }

    fn publish(&self, event: Event) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.published.lock().unwrap().push(event);
            Ok(())
        })
    }
}

/// Avery and Sam in one channel; Avery's hosted gateway (live, and like a
/// real hosted gateway a NIP-43 member with a person profile); Avery's agent.
struct Fixture {
    relay: Arc<FixtureRelay>,
    avery: Keys,
    sam: Keys,
    gateway: Keys,
    agent: Keys,
    channel: Uuid,
    root: EventId,
}

impl Fixture {
    fn new() -> Self {
        let (relay_keys, avery, sam, gateway, agent) = (
            Keys::generate(),
            Keys::generate(),
            Keys::generate(),
            Keys::generate(),
            Keys::generate(),
        );
        let channel = Uuid::new_v4();
        let t = now() - 100;
        let mut events = vec![
            signed(&avery, 0, vec![], r#"{"display_name":"Avery"}"#, t),
            signed(&sam, 0, vec![], r#"{"name":"Sam"}"#, t),
            signed(
                &gateway,
                0,
                vec![vec![
                    buzz_sdk::gateway::GATEWAY_PROFILE_TAG.into(),
                    avery.public_key().to_hex(),
                ]],
                r#"{"name":"Avery's Paseo"}"#,
                t,
            ),
            Delegation::grant(gateway.public_key(), t + 86_400, t)
                .unwrap()
                .sign_with_keys(&avery)
                .unwrap(),
        ];
        let auth = buzz_sdk::nip_oa::compute_auth_tag(&avery, &agent.public_key(), "").unwrap();
        events.push(
            EventBuilder::new(Kind::Metadata, "{}")
                .tag(buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap())
                .custom_created_at(Timestamp::from(t))
                .sign_with_keys(&agent)
                .unwrap(),
        );
        let member =
            |k: &Keys, role: &str| vec!["member".into(), k.public_key().to_hex(), role.into()];
        events.push(signed(
            &relay_keys,
            13534,
            vec![
                member(&avery, "owner"),
                member(&sam, "member"),
                member(&gateway, "member"),
            ],
            "",
            t,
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
        events.push(signed(&relay_keys, 39002, roster, "", t));
        let root = signed(
            &sam,
            9,
            vec![vec!["h".into(), channel.to_string()]],
            "plan",
            t,
        );
        let root_id = root.id;
        events.push(root);
        Self {
            relay: Arc::new(FixtureRelay {
                key: Some(relay_keys.public_key()),
                events: StdMutex::new(events),
                ..Default::default()
            }),
            avery,
            sam,
            gateway,
            agent,
            channel,
            root: root_id,
        }
    }

    fn controls(&self) -> (ThreadControls, mpsc::UnboundedReceiver<Verdict>) {
        ThreadControls::new(
            self.channel,
            self.root,
            Arc::clone(&self.relay) as Arc<dyn Relay>,
            self.agent.clone(),
        )
    }

    fn control(&self, by: &Keys, action: &str, at: u64) -> Event {
        signed(
            by,
            9,
            vec![
                vec!["h".into(), self.channel.to_string()],
                vec!["e".into(), self.root.to_hex(), "".into(), "reply".into()],
                vec!["buzz-thread-control".into(), "1".into(), action.into()],
            ],
            "Paused all agents in this thread.",
            at,
        )
    }

    fn store(&self, event: &Event) {
        self.relay.events.lock().unwrap().push(event.clone());
    }

    fn queued(&self, event: Event, prompt_tag: &str) -> QueuedEvent {
        QueuedEvent {
            channel_id: self.channel,
            scope: SessionScope::Thread {
                channel_id: self.channel,
                root_event_id: self.root.to_hex(),
            },
            event,
            received_at: std::time::Instant::now(),
            prompt_tag: prompt_tag.into(),
            edit: None,
        }
    }

    /// Sam mentions the agent: new work.
    fn mention(&self) -> Event {
        signed(
            &self.sam,
            9,
            vec![
                vec!["h".into(), self.channel.to_string()],
                vec!["e".into(), self.root.to_hex(), "".into(), "reply".into()],
                vec!["p".into(), self.agent.public_key().to_hex()],
            ],
            "please look",
            now(),
        )
    }
}

/// Start the controls, apply the startup verdict, and return them.
async fn started(
    f: &Fixture,
    queue: &mut EventQueue,
) -> (ThreadControls, mpsc::UnboundedReceiver<Verdict>) {
    let (mut controls, mut rx) = f.controls();
    controls.start(queue);
    let verdict = rx.recv().await.unwrap();
    controls.apply(verdict, queue);
    (controls, rx)
}

/// Feed a live control through the production observe → verdict → apply path.
async fn live(
    controls: &mut ThreadControls,
    rx: &mut mpsc::UnboundedReceiver<Verdict>,
    queue: &mut EventQueue,
    event: &Event,
) -> Change {
    assert!(controls.observe(event), "a control is never a prompt");
    let verdict = rx.recv().await.unwrap();
    controls.apply(verdict, queue)
}

#[tokio::test]
async fn the_queue_is_held_until_the_startup_read_finishes() {
    let f = Fixture::new();
    let mut queue = EventQueue::new(crate::config::DedupMode::Queue);
    let (mut controls, mut rx) = f.controls();
    controls.start(&mut queue);
    queue.push(f.queued(f.mention(), "mention"));
    assert!(queue.flush_next().is_none(), "held before the read");
    let verdict = rx.recv().await.unwrap();
    assert_eq!(controls.apply(verdict, &mut queue), Change::None);
    assert!(
        queue.flush_next().is_some(),
        "released when nothing paused it"
    );
}

/// Design guard "Startup overlap" and "Recovery": a stop already in the
/// thread pauses a harness that starts afterwards, and queued new work that
/// arrived during startup is refused with a notice.
#[tokio::test]
async fn a_stop_before_startup_keeps_the_thread_paused() {
    let f = Fixture::new();
    f.store(&f.control(&f.sam, "stop", now() - 5));
    let mut queue = EventQueue::new(crate::config::DedupMode::Queue);
    let (mut controls, mut rx) = f.controls();
    controls.start(&mut queue);
    let mention = f.mention();
    queue.push(f.queued(mention.clone(), "mention"));
    let verdict = rx.recv().await.unwrap();
    assert_eq!(
        controls.apply(verdict, &mut queue),
        Change::Paused { by: "Sam".into() }
    );
    controls.refuse_queued(&mut queue);
    assert!(queue.flush_next().is_none());
    assert_eq!(queue.queued_event_count(controls.scope().clone()), 0);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let notices = f.relay.published.lock().unwrap().clone();
    assert_eq!(notices.len(), 1);
    assert!(notices[0]
        .content
        .starts_with("Paused: not started: nostr:note1"));
    assert!(!notices[0].tags.iter().any(|t| t.as_slice()[0] == "p"));
}

/// Decision 5: a gateway counts as its owner. The harness judges Avery's
/// gateway with the same relay reads every daemon uses, so its stop pauses
/// the thread "by Avery", and Sam's later resume releases it.
#[tokio::test]
async fn a_live_gateway_stop_pauses_as_its_owner_and_a_member_resumes() {
    let f = Fixture::new();
    let mut queue = EventQueue::new(crate::config::DedupMode::Queue);
    let (mut controls, mut rx) = started(&f, &mut queue).await;
    let stop = f.control(&f.gateway, "stop", now());
    assert_eq!(
        live(&mut controls, &mut rx, &mut queue, &stop).await,
        Change::Paused { by: "Avery".into() }
    );
    assert!(queue.is_paused(controls.scope()));
    let resume = f.control(&f.sam, "resume", now() + 1);
    assert_eq!(
        live(&mut controls, &mut rx, &mut queue, &resume).await,
        Change::Resumed
    );
    assert!(!queue.is_paused(controls.scope()));
}

/// A gateway whose delegation was revoked counts as nobody, although it is a
/// NIP-43 member with a person profile; an agent's stop counts as nobody.
#[tokio::test]
async fn revoked_gateways_and_agents_cannot_pause() {
    let f = Fixture::new();
    f.store(
        &Delegation::revoke(f.gateway.public_key(), now() - 50)
            .unwrap()
            .sign_with_keys(&f.avery)
            .unwrap(),
    );
    let mut queue = EventQueue::new(crate::config::DedupMode::Queue);
    let (mut controls, mut rx) = started(&f, &mut queue).await;
    for author in [&f.gateway, &f.agent] {
        let stop = f.control(author, "stop", now());
        assert_eq!(
            live(&mut controls, &mut rx, &mut queue, &stop).await,
            Change::None
        );
        assert!(!queue.is_paused(controls.scope()));
    }
}

/// Design guard "Stop wins a tie", applied in either verdict order.
#[tokio::test]
async fn a_stop_and_a_resume_in_one_second_resolve_to_stop() {
    let f = Fixture::new();
    let at = now();
    for order in [["stop", "resume"], ["resume", "stop"]] {
        let mut queue = EventQueue::new(crate::config::DedupMode::Queue);
        let (mut controls, mut rx) = started(&f, &mut queue).await;
        for action in order {
            live(
                &mut controls,
                &mut rx,
                &mut queue,
                &f.control(&f.sam, action, at),
            )
            .await;
        }
        assert!(controls.is_paused(), "{order:?}");
        assert!(queue.is_paused(controls.scope()));
    }
}

/// While paused a result waits, keeps the session alive and dispatches after
/// resume; a new mention is refused instead of queued.
#[tokio::test]
async fn results_wait_for_resume_and_new_work_is_refused() {
    let f = Fixture::new();
    let mut queue = EventQueue::new(crate::config::DedupMode::Queue);
    let (mut controls, mut rx) = started(&f, &mut queue).await;
    live(
        &mut controls,
        &mut rx,
        &mut queue,
        &f.control(&f.sam, "stop", now()),
    )
    .await;
    let scope = controls.scope().clone();
    let mention = f.mention();
    assert!(controls.refuses(&scope, &mention));
    let job = f.queued(
        signed(&f.agent, 9, vec![], "build finished", now()),
        crate::job_notifications::PROMPT_TAG,
    );
    let job_id = job.event.id;
    queue.push(job);
    assert!(controls.owes_results(&queue));
    assert!(queue.flush_next().is_none(), "held while paused");
    live(
        &mut controls,
        &mut rx,
        &mut queue,
        &f.control(&f.avery, "resume", now() + 1),
    )
    .await;
    assert!(!controls.owes_results(&queue));
    let batch = queue.flush_next().expect("delivered after resume");
    assert_eq!(batch.events[0].event.id, job_id);
}

/// Through the production seam: a pause cancels the running turn with the
/// cancel signal, which drops its batch so it is not restarted.
#[tokio::test]
async fn a_pause_cancels_the_running_turn() {
    let f = Fixture::new();
    let mut queue = EventQueue::new(crate::config::DedupMode::Queue);
    let (mut controls, mut rx) = started(&f, &mut queue).await;
    let mut pool = AgentPool::from_slots(vec![]);
    let (tx, signal) = tokio::sync::oneshot::channel();
    let abort = pool.join_set.spawn(async {});
    pool.task_map_mut().insert(
        abort.id(),
        crate::pool::TaskMeta {
            dispatched: std::time::Instant::now(),
            agent_index: 0,
            channel_id: Some(f.channel),
            scope: Some(controls.scope().clone()),
            turn_id: "t".into(),
            recoverable_batch: None,
            handoff_completion: Default::default(),
            control_tx: Some(tx),
            steer_tx: None,
            successful_steer_deliveries: std::collections::HashSet::new(),
            in_flight_lease: None,
        },
    );
    let mut ctx = crate::pool::tests::make_prompt_context_no_owner();
    let mut progress = crate::progress::tests::Fixture::new(Ok(true));
    (progress.channel, progress.root) = (f.channel, f.root);
    ctx.progress = Some(Arc::clone(&progress.reporter));
    queue.push(f.queued(f.mention(), "mention"));
    assert!(controls.observe(&f.control(&f.sam, "stop", now())));
    let verdict = rx.recv().await.unwrap();
    crate::apply_thread_control(&mut controls, verdict, &mut pool, &mut queue, &ctx).await;
    assert_eq!(signal.await.unwrap(), ControlSignal::Cancel);
    // Queued new work is refused with the notice, and the pause is reported.
    assert_eq!(queue.queued_event_count(controls.scope().clone()), 0);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let notices = f.relay.published.lock().unwrap().clone();
    assert!(notices[0].content.starts_with("Paused: not started:"));
    assert_eq!(
        progress.posted(),
        [(
            buzz_sdk::progress::State::Stopped,
            "paused by Sam".to_string()
        )]
    );
}

/// An unreadable relay at startup does not hold the thread forever.
#[tokio::test(start_paused = true)]
async fn a_failed_startup_read_starts_unpaused() {
    let f = Fixture::new();
    f.relay
        .fail
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let mut queue = EventQueue::new(crate::config::DedupMode::Queue);
    let (controls, _rx) = started(&f, &mut queue).await;
    assert!(!controls.is_paused());
    assert!(!queue.is_paused(controls.scope()));
}

/// Only a bound thread session follows its thread, and only in its channel.
#[test]
fn only_the_bound_thread_channel_follows_controls() {
    let mut config = crate::build_mcp_servers_tests::test_config();
    let (bound, other) = (Uuid::new_v4(), Uuid::new_v4());
    let root = "c".repeat(64);
    let rules = crate::startup_subscription_rules(&config).unwrap();
    let filters = crate::config::resolve_channel_filters(&config, &[bound, other], &rules);
    assert!(filters.values().all(|f| f.thread_controls.is_none()));
    config.bound_session = Some(crate::config::BoundSession::Thread {
        channel_id: bound,
        thread_root: root.clone(),
    });
    let filters = crate::config::resolve_channel_filters(&config, &[bound, other], &rules);
    assert_eq!(
        filters[&bound].thread_controls.as_deref(),
        Some(root.as_str())
    );
    assert!(filters
        .get(&other)
        .is_none_or(|f| f.thread_controls.is_none()));
    let dynamic = crate::config::resolve_dynamic_channel_filter(&config, bound, &rules).unwrap();
    assert_eq!(dynamic.thread_controls.as_deref(), Some(root.as_str()));
}

/// Review optional item 2 on #412: a turn already being cancelled for a
/// steer when the stop lands requeues its batch, with the new mention merged
/// in. On resume that batch does not run again; the mention gets the notice
/// and a result in it is still delivered.
#[tokio::test]
async fn an_interrupted_batch_requeued_during_the_pause_does_not_restart() {
    let f = Fixture::new();
    let mut queue = EventQueue::new(crate::config::DedupMode::Queue);
    let (mut controls, mut rx) = started(&f, &mut queue).await;
    let mut pool = AgentPool::from_slots(vec![]);
    let ctx = crate::pool::tests::make_prompt_context_no_owner();
    live(
        &mut controls,
        &mut rx,
        &mut queue,
        &f.control(&f.sam, "stop", now()),
    )
    .await;
    let batch_event = |event: Event, tag: &str| crate::queue::BatchEvent {
        event,
        prompt_tag: tag.into(),
        received_at: std::time::Instant::now(),
        edit: None,
    };
    let job = signed(&f.agent, 9, vec![], "build finished", now());
    let job_id = job.id;
    queue.requeue_as_cancelled(
        crate::queue::FlushBatch {
            channel_id: f.channel,
            scope: controls.scope().clone(),
            events: vec![
                batch_event(f.mention(), "mention"),
                batch_event(job, crate::job_notifications::PROMPT_TAG),
            ],
            cancelled_events: vec![],
            cancel_reason: None,
        },
        crate::queue::CancelReason::Steer,
    );
    assert!(controls.observe(&f.control(&f.sam, "resume", now() + 1)));
    let verdict = rx.recv().await.unwrap();
    crate::apply_thread_control(&mut controls, verdict, &mut pool, &mut queue, &ctx).await;
    let batch = queue.flush_next().expect("the result is delivered");
    let ids: Vec<EventId> = batch.events.iter().map(|e| e.event.id).collect();
    assert_eq!(ids, [job_id]);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(f.relay.published.lock().unwrap()[0]
        .content
        .starts_with("Paused: not started:"));
}

/// Decision 5: a stop always takes effect, even right after a resume.
#[tokio::test]
async fn a_stop_after_a_resume_pauses() {
    let f = Fixture::new();
    let mut queue = EventQueue::new(crate::config::DedupMode::Queue);
    let (mut controls, mut rx) = started(&f, &mut queue).await;
    let t = now();
    let steps = [
        (&f.sam, "stop", t, Change::Paused { by: "Sam".into() }),
        (&f.avery, "resume", t + 1, Change::Resumed),
        (&f.sam, "stop", t + 2, Change::Paused { by: "Sam".into() }),
    ];
    for (by, action, at, want) in steps {
        let change = live(
            &mut controls,
            &mut rx,
            &mut queue,
            &f.control(by, action, at),
        )
        .await;
        assert_eq!(change, want, "{action} at {at}");
    }
    assert!(queue.is_paused(controls.scope()));
}

/// Decision 5: each person resumes at most once a minute per thread. Avery's
/// gateway counts as Avery, so it shares her limit; Sam has his own.
#[tokio::test]
async fn a_person_resumes_once_a_minute_across_devices_and_gateway() {
    let f = Fixture::new();
    let mut queue = EventQueue::new(crate::config::DedupMode::Queue);
    let (mut controls, mut rx) = started(&f, &mut queue).await;
    let t = now();
    let steps = [
        (&f.sam, "stop", t, Change::Paused { by: "Sam".into() }),
        (&f.avery, "resume", t + 1, Change::Resumed),
        (&f.sam, "stop", t + 2, Change::Paused { by: "Sam".into() }),
        // Avery again, through her gateway and then directly: not counted.
        (&f.gateway, "resume", t + 3, Change::None),
        (&f.avery, "resume", t + 4, Change::None),
        // A different member's resume counts.
        (&f.avery, "stop", t + 5, Change::None),
        (&f.sam, "resume", t + 6, Change::Resumed),
    ];
    for (by, action, at, want) in steps {
        let change = live(
            &mut controls,
            &mut rx,
            &mut queue,
            &f.control(by, action, at),
        )
        .await;
        assert_eq!(change, want, "{action} at {at}");
    }
    // A minute after Avery's last resume attempt, hers counts again.
    let stop = f.control(&f.sam, "stop", t + 7);
    live(&mut controls, &mut rx, &mut queue, &stop).await;
    let early = f.control(&f.avery, "resume", t + 63);
    assert_eq!(
        live(&mut controls, &mut rx, &mut queue, &early).await,
        Change::None
    );
    let later = f.control(&f.gateway, "resume", t + 63 + 60);
    assert_eq!(
        live(&mut controls, &mut rx, &mut queue, &later).await,
        Change::Resumed
    );
}

/// The startup read decides as a live session does, past the old window of
/// the 8 newest controls: Avery's resume 9 controls back still limits hers
/// after Sam's stop.
#[tokio::test]
async fn startup_agrees_beyond_the_newest_eight_controls() {
    let f = Fixture::new();
    let t = now() - 1_000;
    f.store(&f.control(&f.avery, "resume", t));
    for n in 1..=8 {
        f.store(&f.control(&f.sam, "resume", t + n));
    }
    f.store(&f.control(&f.sam, "stop", t + 9));
    f.store(&f.control(&f.avery, "resume", t + 30));
    let mut queue = EventQueue::new(crate::config::DedupMode::Queue);
    let (controls, _rx) = started(&f, &mut queue).await;
    assert_eq!(controls.paused_by().as_deref(), Some("Sam"));
    assert!(queue.is_paused(controls.scope()));
}

/// The startup read pages back to a minute before the newest stop when the
/// thread holds more events than one page between them.
#[tokio::test]
async fn startup_reads_back_a_minute_before_the_newest_stop() {
    let f = Fixture::new();
    let t = now() - 1_000;
    f.store(&f.control(&f.avery, "resume", t + 5));
    for n in 0..600u64 {
        let filler = signed(
            &f.sam,
            9,
            vec![
                vec!["h".into(), f.channel.to_string()],
                vec!["e".into(), f.root.to_hex(), "".into(), "reply".into()],
            ],
            "talk",
            t + 10 + n / 20,
        );
        f.store(&filler);
    }
    f.store(&f.control(&f.sam, "stop", t + 40));
    f.store(&f.control(&f.avery, "resume", t + 50));
    let mut queue = EventQueue::new(crate::config::DedupMode::Queue);
    let (controls, _rx) = started(&f, &mut queue).await;
    assert_eq!(controls.paused_by().as_deref(), Some("Sam"));
    assert!(controls.complete_from <= t + 40 - 59);
}

/// The kept controls stay bounded without losing the pause: the newest stop
/// is never dropped, and a resume whose minute was dropped does not count.
#[tokio::test]
async fn a_flood_of_resumes_keeps_the_newest_stop() {
    let f = Fixture::new();
    let mut queue = EventQueue::new(crate::config::DedupMode::Queue);
    let (mut controls, _rx) = started(&f, &mut queue).await;
    let (avery, sam) = (
        Human {
            key: f.avery.public_key(),
            gateway: None,
            name: Some("Avery".into()),
        },
        Human {
            key: f.sam.public_key(),
            gateway: None,
            name: Some("Sam".into()),
        },
    );
    let t = now();
    let control = |by: &Keys, action: &str, at: u64, n: usize| {
        let event = signed(
            by,
            9,
            vec![
                vec!["h".into(), f.channel.to_string()],
                vec!["e".into(), f.root.to_hex(), "".into(), "reply".into()],
                vec!["buzz-thread-control".into(), "1".into(), action.into()],
            ],
            &format!("{action} {n}"),
            at,
        );
        thread_control::parse(&event).unwrap()
    };
    controls.apply(
        Verdict::Live(control(&f.avery, "resume", t, 0), Some(avery.clone())),
        &mut queue,
    );
    controls.apply(
        Verdict::Live(control(&f.sam, "stop", t + 1, 0), Some(sam)),
        &mut queue,
    );
    for n in 0..MAX_KEPT + 10 {
        controls.apply(
            Verdict::Live(control(&f.avery, "resume", t + 2, n), Some(avery.clone())),
            &mut queue,
        );
    }
    assert!(controls.counted.len() <= MAX_KEPT);
    assert_eq!(controls.paused_by().as_deref(), Some("Sam"));
    assert!(controls.complete_from > t);
}
