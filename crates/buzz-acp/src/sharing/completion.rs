//! Terminal outcomes for admitted handoffs. Existing signed returns win over
//! the fallback. Indeterminate reads retain the existing notice journal record.
use super::{Client, Error};
use buzz_sdk::sharing::task;
use nostr::{Event, EventId, PublicKey, Tag, Timestamp};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::sync::watch;
use tokio_util::task::TaskTracker;

/// Shared by the ACP client and task recovery metadata. Either result handling
/// or panic recovery takes the owner after deciding the batch's actual fate.
#[derive(Clone)]
pub(crate) struct Slot(Arc<watch::Sender<Option<Arc<State>>>>);

impl Default for Slot {
    fn default() -> Self {
        Self(Arc::new(watch::channel(None).0))
    }
}

impl Slot {
    pub(crate) fn get(&self) -> Option<Arc<State>> {
        self.0.borrow().clone()
    }
    pub(crate) fn record(&self, message: &Value) {
        if let Some(state) = self.0.borrow().as_ref() {
            state.record(message);
        }
    }
    pub(crate) fn take(&self) -> Option<Arc<State>> {
        self.0.send_replace(None)
    }
    fn set(&self, state: Arc<State>) {
        self.0.send_replace(Some(state));
    }
}

pub(crate) struct State {
    pending: Arc<[task::IncomingHandoff]>,
    finished: AtomicBool,
    tool_failed: AtomicBool,
    client: Arc<Client>,
    tasks: TaskTracker,
}
impl State {
    fn contains(&self, id: EventId) -> bool {
        !self.finished.load(Ordering::Acquire)
            && self.pending.iter().any(|handoff| handoff.trigger() == id)
    }

    pub(crate) fn record(&self, message: &Value) {
        let update = &message["params"]["update"];
        if message["method"] == "session/update"
            && matches!(
                update["sessionUpdate"].as_str(),
                Some("tool_call" | "tool_call_update")
            )
            && update["status"] == "failed"
        {
            self.tool_failed.store(true, Ordering::Relaxed);
        }
    }

    pub(crate) fn finish(&self, requeued: &[EventId]) {
        if self.finished.swap(true, Ordering::AcqRel) {
            return;
        }
        let pending = Arc::clone(&self.pending);
        let failed = self.tool_failed.load(Ordering::Relaxed);
        let client = self.client.clone();
        let requeued = requeued.to_vec();
        self.tasks.spawn(async move {
            super::notices::mark_queued_blocking(&client.outbox, requeued.clone()).await;
            for handoff in pending.iter() {
                if requeued.contains(&handoff.trigger()) {
                    continue;
                }
                if client.finish_handoff(handoff, failed).await.is_err() {
                    tracing::error!(
                        code = "handoff_completion_journal_failed",
                        category = "storage",
                        trigger = %handoff.trigger(),
                        "original pending fallback retained for recovery"
                    );
                }
            }
            if client.flush_notice().await.is_err() {
                tracing::error!(
                    code = "handoff_completion_delivery_retry",
                    category = "transport",
                    "handoff terminal outcome remains pending"
                );
            }
        });
    }
}

pub(crate) struct Guard {
    state: Arc<State>,
}
impl Guard {
    pub(crate) fn begin(
        acp: &mut crate::acp::AcpClient,
        client: Option<Arc<Client>>,
        batch: Option<&crate::queue::FlushBatch>,
        tasks: TaskTracker,
    ) -> Option<Self> {
        let client = client?;
        let now = Timestamp::now().as_secs();
        let pending: Arc<[task::IncomingHandoff]> = batch?
            .events
            .iter()
            .chain(&batch?.cancelled_events)
            .filter_map(|item| {
                task::IncomingHandoff::parse(&item.event, client.keys.public_key(), now).ok()
            })
            .filter(|handoff| handoff.scope() == client.scope)
            .collect::<Vec<_>>()
            .into();
        if pending.is_empty() {
            return None;
        }
        let state = Arc::new(State {
            pending,
            finished: AtomicBool::new(false),
            tool_failed: AtomicBool::new(false),
            client: client.clone(),
            tasks,
        });
        acp.handoff_completion.set(state.clone());
        Some(Self { state })
    }
    pub(crate) async fn reserve(&self) -> Result<(), super::notices::ReservationError> {
        for handoff in self.state.pending.iter() {
            let notice = self
                .state
                .client
                .fallback(handoff, false)
                .map_err(|_| super::notices::ReservationError::Storage)?;
            super::notices::reserve_completion_blocking(
                &self.state.client.outbox,
                handoff.trigger(),
                notice,
            )
            .await?;
        }
        Ok(())
    }
}

impl Client {
    /// Run at the main loop's stable queue boundary. Limit reconciliation to
    /// the at-most-32 records whose owners explicitly requeued them. Never wait
    /// for disk I/O on the event-processing path.
    pub(crate) async fn recover_abandoned(
        &self,
        queue: &crate::queue::EventQueue,
        pool: &crate::pool::AgentPool,
    ) {
        let abandoned = {
            let Ok(outbox) = self.outbox.try_lock() else {
                return;
            };
            outbox.collect_abandoned(|id| {
                queue.retains_event(id)
                    || pool.task_map().values().any(|meta| {
                        // Registered before spawn, while the completion slot
                        // remains empty until the task is first polled.
                        meta.recoverable_batch.as_ref().is_some_and(|batch| {
                            batch
                                .events
                                .iter()
                                .chain(&batch.cancelled_events)
                                .any(|item| item.event.id == id)
                        }) || meta
                            .handoff_completion
                            .get()
                            .is_some_and(|state| state.contains(id))
                    })
            })
        };
        if super::notices::recover_abandoned_blocking(&self.outbox, abandoned)
            .await
            .is_err()
        {
            tracing::error!(
                code = "handoff_completion_recovery_retry",
                category = "storage",
                "abandoned handoff record retained for another recovery sweep"
            );
        }
    }

    fn fallback(&self, handoff: &task::IncomingHandoff, tool_failed: bool) -> Result<Event, Error> {
        let (code, category) = if tool_failed {
            ("tool_failed", "tool")
        } else {
            ("handoff_no_return", "turn")
        };
        let notice = handoff.complete(
            &format!("Handoff failed: code={code}; category={category}. The turn ended without a return."),
            task::Completion::Failed, false).map_err(|_| Error)?
            .tag(Tag::parse(["buzz-handoff-failure", code, category]).map_err(|_| Error)?)
            .sign_with_keys(&self.keys).map_err(|_| Error)?;
        Ok(notice)
    }

    async fn finish_handoff(
        &self,
        handoff: &task::IncomingHandoff,
        tool_failed: bool,
    ) -> Result<(), Error> {
        let notice = self.fallback(handoff, tool_failed)?;
        super::notices::release_completion_blocking(&self.outbox, handoff.trigger(), notice).await
    }

    /// The journal may be restored from disk. Bind the signed fallback to
    /// the same incoming handoff before any lookup or publication.
    pub(super) fn valid_completion(&self, trigger: EventId, notice: &Event) -> bool {
        let Ok(Some(tag)) = task::single_tag(notice, "p", 2) else {
            return false;
        };
        let Ok(target) = PublicKey::from_hex(&tag[1]) else {
            return false;
        };
        task::scope(notice, target, Timestamp::now().as_secs()).ok() == Some(self.scope)
            && matches!(task::origin(notice), Ok(Some(origin)) if origin.parent == trigger)
            && matches!(
                task::completion(notice),
                Ok(Some((task::Completion::Failed, false)))
            )
    }

    async fn events(&self, mut filter: Value) -> Result<Vec<Event>, Error> {
        filter["consistency"] = json!("strong");
        let raw = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            self.rest.query_raw(&[filter]),
        )
        .await
        .map_err(|_| Error)?
        .map_err(|_| Error)?;
        serde_json::from_value(raw).map_err(|_| Error)
    }

    pub(super) async fn event(&self, id: EventId) -> Result<Event, Error> {
        let mut events = self
            .events(json!({"kinds":[9,40002],"ids":[id],"#h":[self.scope.channel],"limit":1}))
            .await?;
        if events.len() != 1 {
            return Err(Error);
        }
        let event = events.pop().ok_or(Error)?;
        if event.id != id || event.verify().is_err() {
            return Err(Error);
        }
        Ok(event)
    }

    /// The signed marker can defer interruption after ingress authorization.
    /// Parent and return-budget checks stay at the existing admission boundary.
    pub(crate) fn is_routine_completion(&self, event: &Event) -> bool {
        self.accepts(event) && matches!(task::completion(event), Ok(Some((_, false))))
    }

    pub(super) async fn completion_needed(&self, notice: &Event) -> Result<bool, Error> {
        let expected = task::origin(notice).map_err(|_| Error)?.ok_or(Error)?;
        let source = self.event(expected.parent).await?;
        if !self.accepts(&source)
            || !notice
                .tags
                .iter()
                .any(|tag| tag.as_slice() == ["p", &source.pubkey.to_hex()])
        {
            return Err(Error);
        }
        let origin = task::origin(&source).map_err(|_| Error)?.ok_or(Error)?;
        if expected.request != origin.request || expected.agent != origin.agent {
            return Err(Error);
        }
        // An untagged reply to our delegation is a legacy return. A reply
        // to our explicit result is new work, even from the same agent.
        let parent = self.event(origin.parent).await?;
        if parent.pubkey == self.keys.public_key()
            && task::origin(&parent).map_err(|_| Error)?.is_some()
            && task::completion(&parent).map_err(|_| Error)?.is_none()
            && task::scope(&parent, source.pubkey, Timestamp::now().as_secs()).ok()
                == Some(self.scope)
        {
            return Ok(false);
        }
        let results = self
            .events(json!({"kinds":[9,40002],"authors":[self.keys.public_key()],
            "#h":[self.scope.channel],"#e":[source.id],"#p":[source.pubkey],"limit":64}))
            .await?;
        if results.len() >= 64 {
            return Err(Error);
        }
        Ok(!results.iter().any(|event| {
            event.pubkey == self.keys.public_key()
                && task::scope(event, source.pubkey, Timestamp::now().as_secs()).ok()
                    == Some(self.scope)
                && task::origin(event).ok().flatten() == Some(expected)
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::{
            ws::{Message, WebSocketUpgrade},
            Json,
        },
        routing::{get, post},
        Router,
    };
    use futures_util::StreamExt;
    use nostr::{EventBuilder, Keys, Kind};
    use std::sync::Mutex;

    async fn assert_exhausted_recovery(client: &Client, directory: &std::path::Path) {
        use super::super::notices::Outbox;

        let mut recovered = Outbox::new(directory.into());
        let mut now = recovered.next(u64::MAX).unwrap().unwrap().record().next_try;
        for (attempt, delay) in [10, 20, 40, 60, 60, 60, 60, 60].into_iter().enumerate() {
            let due = recovered.next(now).unwrap().unwrap();
            assert_eq!(due.record().attempts as usize, attempt);
            // Crash after durably recording each send, before the relay's OK.
            assert!(due.prepare(client).await.unwrap().is_some());
            recovered = Outbox::new(directory.into());
            now += delay;
            assert!(recovered.next(now - 1).unwrap().is_none());
        }
        // A late acknowledgement can still be reconciled, but there is no
        // ninth publication, even across another process restart.
        let due = recovered.next(now).unwrap().unwrap();
        assert_eq!(due.record().attempts, 8);
        assert_eq!(due.record().lookup_failures, 0);
        assert!(due.prepare(client).await.unwrap().is_none());
        let mut reopened = Outbox::new(directory.into());
        assert!(reopened.next(now + 9).unwrap().is_none());
        let due = reopened.next(now + 10).unwrap().unwrap();
        assert_eq!(due.record().attempts, 8);
        assert_eq!(due.record().lookup_failures, 1);
        assert!(due.prepare(client).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn turn_completion_returns_safe_failure_or_preserves_existing_outcome() {
        for mode in [
            "tool_failed",
            "no_return",
            "returned",
            "requeued",
            "lookup_failed",
            "incoming_return",
            "legacy_return",
            "follow_up_restart",
            "follow_up_returned",
            "restart",
            "double_crash",
            "lookup_recovers",
            "attempts_exhausted",
            "lost_ack",
            "capacity_full",
            "storage_failed",
            "returned_double_crash",
            "expired_restart",
            "expired_returned",
        ] {
            let (owner, sender, worker) = (Keys::generate(), Keys::generate(), Keys::generate());
            let now = Timestamp::now().as_secs();
            let channel = uuid::Uuid::new_v4();
            let expired = matches!(mode, "expired_restart" | "expired_returned");
            let root = EventBuilder::new(Kind::Custom(9), "private-repository-content")
                .custom_created_at(Timestamp::from(if expired { now - 361 } else { now }))
                .tags([
                    Tag::parse(["h", &channel.to_string()]).unwrap(),
                    Tag::public_key(sender.public_key()),
                ])
                .sign_with_keys(&owner)
                .unwrap();
            let mut events = vec![root.clone()];
            let (handoff, result) = testing::exchange(&root, &sender, &worker, now, expired);
            let (handoff, result) = if matches!(mode, "follow_up_restart" | "follow_up_returned") {
                let follow_up = testing::exchange(&result, &sender, &worker, now, false);
                events.extend([handoff, result]);
                follow_up
            } else {
                (handoff, result)
            };
            let (agent, source) = if mode == "incoming_return" {
                (sender.clone(), result.clone())
            } else if mode == "legacy_return" {
                let reply = task::handoff(
                    &handoff,
                    worker.public_key(),
                    sender.public_key(),
                    "done",
                    now,
                )
                .unwrap()
                .sign_with_keys(&worker)
                .unwrap();
                events.push(reply.clone());
                (sender.clone(), reply)
            } else {
                (worker.clone(), handoff.clone())
            };
            events.extend([
                handoff,
                EventBuilder::new(Kind::Custom(39000), "")
                    .tags([
                        Tag::parse(["d", &channel.to_string()]).unwrap(),
                        Tag::parse(["name", "test"]).unwrap(),
                    ])
                    .sign_with_keys(&owner)
                    .unwrap(),
            ]);
            if matches!(
                mode,
                "returned"
                    | "incoming_return"
                    | "returned_double_crash"
                    | "follow_up_returned"
                    | "expired_returned"
            ) {
                events.push(result);
            }
            let fixtures = Arc::new(events);
            let writes = Arc::new(Mutex::new(Vec::<Event>::new()));
            let capture = writes.clone();
            let committed = writes.clone();
            let query = fixtures.clone();
            let fail = Arc::new(AtomicBool::new(matches!(
                mode,
                "lookup_failed" | "lookup_recovers" | "attempts_exhausted"
            )));
            let query_fails = fail.clone();
            let manager = owner.clone();
            let app = Router::new()
                .route(
                    "/query",
                    post(move |Json(filters): Json<Vec<Value>>| {
                        let mut events = query.as_ref().clone();
                        if mode == "lost_ack" {
                            events.extend(committed.lock().unwrap().iter().cloned());
                        }
                        let fail = query_fails.clone();
                        async move {
                            if filters[0]["kinds"] == json!([9, 40002]) {
                                assert_eq!(filters[0]["consistency"], "strong");
                            }
                            let filter: nostr::Filter =
                                serde_json::from_value(filters[0].clone()).unwrap();
                            Json(if fail.load(Ordering::Relaxed) {
                                Vec::new()
                            } else {
                                events
                                    .iter()
                                    .filter(|event| {
                                        filter.match_event(
                                            event,
                                            nostr::filter::MatchEventOptions::default(),
                                        )
                                    })
                                    .cloned()
                                    .collect::<Vec<_>>()
                            })
                        }
                    }),
                )
                .route(
                    "/",
                    get(move |ws: WebSocketUpgrade| {
                        let capture = capture.clone();
                        let manager = manager.clone();
                        async move {
                            ws.on_upgrade(move |mut socket| async move {
                                socket
                                    .send(Message::Text(json!(["AUTH", "test"]).to_string().into()))
                                    .await
                                    .unwrap();
                                while let Some(Ok(Message::Text(text))) = socket.next().await {
                                    let frame: Value = serde_json::from_str(&text).unwrap();
                                    if frame[0] == "REQ" {
                                        socket
                                            .send(Message::Text(
                                                json!(["EOSE", frame[1]]).to_string().into(),
                                            ))
                                            .await
                                            .unwrap();
                                        continue;
                                    }
                                    // Fault injection below targets returns, independently of pickup.
                                    let is_return = frame[0] == "EVENT"
                                        && frame[1]["kind"] == 9
                                        && !frame[1]["tags"].as_array().unwrap().iter().any(
                                            |tag| {
                                                tag == &json!(["buzz-handoff-status", "picked_up"])
                                            },
                                        );
                                    if is_return {
                                        let event: Event =
                                            serde_json::from_value(frame[1].clone()).unwrap();
                                        event.verify().unwrap();
                                        capture.lock().unwrap().push(event);
                                        if mode == "lost_ack" {
                                            // The relay stored the return, but the worker never sees OK.
                                            return;
                                        }
                                    }
                                    let accepted = !(mode == "double_crash"
                                        && is_return
                                        && capture.lock().unwrap().len() < 3);
                                    let id = frame[1]["id"].clone();
                                    socket
                                        .send(Message::Text(
                                            json!(["OK", id, accepted, ""]).to_string().into(),
                                        ))
                                        .await
                                        .unwrap();
                                    if frame[0] == "EVENT" {
                                        let event: Event =
                                            serde_json::from_value(frame[1].clone()).unwrap();
                                        event.verify().unwrap();
                                        if event.kind.as_u16() != 9 {
                                            let opened = buzz_session_control::open_request(
                                                &event, &manager,
                                            )
                                            .unwrap();
                                            let reply = buzz_session_control::Reply::done(
                                                opened.request.request_id,
                                                json!({"ok":true}),
                                            );
                                            let reply = buzz_session_control::build_reply(
                                                &manager,
                                                &opened.signer,
                                                &event.id,
                                                &reply,
                                                Timestamp::now(),
                                            )
                                            .unwrap();
                                            socket
                                                .send(Message::Text(
                                                    json!(["EVENT", "shared-reply", reply])
                                                        .to_string()
                                                        .into(),
                                                ))
                                                .await
                                                .unwrap();
                                        }
                                    }
                                }
                            })
                        }
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let directory = tempfile::tempdir().unwrap();
            let auth = buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap();
            let outbox_directory = directory.path().join("outbox");
            let wire = directory.path().join("acp-wire");
            let client = Arc::new(Client {
                keys: agent.clone(),
                auth: auth.clone(),
                relay: format!("ws://{addr}"),
                manager: owner.public_key(),
                handoff_owner: expired.then(|| owner.public_key()),
                scope: task::Scope {
                    channel,
                    root: root.id,
                },
                rest: crate::relay::RestClient {
                    http: reqwest::Client::new(),
                    base_url: format!("http://{addr}"),
                    keys: agent,
                    auth_tag_json: Some(auth),
                },
                outbox: Arc::new(Mutex::new(super::super::notices::Outbox::new(
                    outbox_directory.clone(),
                ))),
                wake_receipt_path: super::super::notices::wake_receipt_path_for(&outbox_directory),
                wake_state: Arc::default(),
                attributions: Arc::default(),
                turn_running: Arc::default(),
            });
            if expired {
                // The turn was admitted before the proof expired. Recovery must
                // finish its existing reservation without authorizing new work.
                assert!(task::session_key(&source, now).is_err());
                assert!(matches!(
                    client.authorize(&source).await,
                    Ok(crate::sharing::Admission::Refused(_))
                ));
            }
            if mode == "incoming_return" {
                assert!(client.is_routine_completion(&source));
                let delegated = client
                    .event(task::origin(&source).unwrap().unwrap().parent)
                    .await
                    .unwrap();
                let urgent = task::complete(
                    &delegated,
                    worker.public_key(),
                    "urgent",
                    task::Completion::Reported,
                    true,
                    now,
                )
                .unwrap()
                .sign_with_keys(&worker)
                .unwrap();
                assert!(!client.is_routine_completion(&urgent));
                assert!(!client.is_routine_completion(&delegated));
            }
            if mode == "capacity_full" {
                for i in 0..32 {
                    client
                        .outbox
                        .lock()
                        .unwrap()
                        .reserve(EventId::from_byte_array([i; 32]), source.clone())
                        .unwrap();
                }
            } else if mode == "storage_failed" {
                std::fs::write(&outbox_directory, "not a directory").unwrap();
            }
            let batch = crate::queue::FlushBatch {
                channel_id: channel,
                scope: crate::scope::SessionScope::Thread {
                    channel_id: channel,
                    root_event_id: root.id.to_hex(),
                },
                events: vec![crate::queue::BatchEvent {
                    event: source.clone(),
                    prompt_tag: String::new(),
                    received_at: std::time::Instant::now(),
                    edit: None,
                }],
                cancelled_events: vec![],
                cancel_reason: None,
            };
            let tasks = TaskTracker::new();
            let mut acp = if matches!(
                mode,
                "tool_failed"
                    | "no_return"
                    | "capacity_full"
                    | "storage_failed"
                    | "incoming_return"
            ) {
                let notification = if mode == "tool_failed" {
                    r#"printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call_update","status":"failed","rawInput":"super-secret","rawOutput":"private-repository-content"}}}';"#
                } else {
                    ""
                };
                let script = format!(
                    r#"while IFS= read -r line; do echo received >> '{}'; {notification} printf '%s\n' '{{"jsonrpc":"2.0","id":0,"result":{{"stopReason":"end_turn"}}}}'; done"#,
                    wire.display()
                );
                crate::acp::AcpClient::spawn("bash", &["-c".into(), script], &[], false)
                    .await
                    .unwrap()
            } else {
                crate::acp::AcpClient::spawn("cat", &[], &[], false)
                    .await
                    .unwrap()
            };
            if matches!(
                mode,
                "tool_failed"
                    | "no_return"
                    | "capacity_full"
                    | "storage_failed"
                    | "incoming_return"
            ) {
                let mut state = crate::pool::SessionState::default();
                state
                    .sessions
                    .insert(batch.scope.clone(), "test-session".into());
                let agent = crate::pool::OwnedAgent {
                    index: 0,
                    acp,
                    state,
                    model_capabilities: None,
                    desired_model: None,
                    model_overridden: false,
                    desired_model_request_id: None,
                    desired_model_pending_ack: false,
                    startup_effort: None,
                    agent_name: "legacy-test-agent".into(),
                    goose_system_prompt_supported: None,
                    protocol_version: 1,
                };
                let mut ctx = crate::pool::tests::make_prompt_context_no_owner();
                ctx.agent_keys = client.keys.clone();
                ctx.rest_client = client.rest.clone();
                ctx.channel_info =
                    crate::pool::ChannelInfoResolver::new(Default::default(), client.rest.clone());
                ctx.sharing = Some(client.clone());
                ctx.dedup_mode = crate::config::DedupMode::Queue;
                ctx.transcript_tasks = tasks.clone();
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                let scope = batch.scope.clone();
                let ctx = Arc::new(ctx);
                let batch = if mode == "incoming_return" {
                    let mut queue = crate::queue::EventQueue::new(crate::config::DedupMode::Queue);
                    let push = |queue: &mut crate::queue::EventQueue, event: Event| {
                        queue.push(crate::queue::QueuedEvent {
                            channel_id: channel,
                            scope: scope.clone(),
                            event,
                            received_at: std::time::Instant::now(),
                            prompt_tag: "@mention".into(),
                            edit: None,
                        })
                    };
                    assert!(push(&mut queue, root.clone()));
                    queue.flush_next().expect("an active recipient turn");
                    assert!(push(&mut queue, source.clone()));
                    assert!(
                        queue.flush_next().is_none(),
                        "busy recipient must retain completion"
                    );
                    queue.mark_complete(scope.clone());
                    queue
                        .flush_next()
                        .expect("completion can dispatch after active turn")
                } else {
                    batch
                };
                let replay_batch = batch.clone();
                tokio::time::timeout(
                    std::time::Duration::from_secs(15),
                    crate::pool::run_prompt_task(
                        agent,
                        Some(batch),
                        None,
                        ctx.clone(),
                        tx,
                        None,
                        "terminal-test".into(),
                        Default::default(),
                    ),
                )
                .await
                .unwrap();
                let result = rx.recv().await.unwrap();
                if matches!(mode, "capacity_full" | "storage_failed") {
                    let reason = if mode == "capacity_full" {
                        "handoff completion capacity is full; retry this task"
                    } else {
                        "handoff completion storage is unavailable; retry this task"
                    };
                    assert!(
                        matches!(&result.outcome, crate::pool::PromptOutcome::Error(crate::acp::AcpError::HandoffAdmissionRetry(text)) if text == reason)
                    );
                    assert!(!wire.exists(), "refused admission must never reach ACP");
                    assert_eq!(result.batch.as_ref().unwrap().events[0].event.id, source.id);
                } else {
                    assert!(matches!(result.outcome, crate::pool::PromptOutcome::Ok(_)));
                    assert!(wire.exists());
                }
                if mode == "incoming_return" {
                    let mut agent = result.agent;
                    assert!(agent.acp.handoff_completion.take().is_none());
                    let origin = task::origin(&source).unwrap().unwrap();
                    let delegated = client.event(origin.parent).await.unwrap();
                    let mut replay_batch = replay_batch;
                    replay_batch.events[0].event = task::complete(
                        &delegated,
                        worker.public_key(),
                        "repeat after lost acknowledgement",
                        task::Completion::Reported,
                        false,
                        now,
                    )
                    .unwrap()
                    .sign_with_keys(&worker)
                    .unwrap();
                    assert_ne!(source.id, replay_batch.events[0].event.id);
                    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                    let mut restarted = (*client).clone();
                    restarted.outbox = Arc::new(Mutex::new(super::super::notices::Outbox::new(
                        outbox_directory.clone(),
                    )));
                    restarted.wake_receipt_path =
                        super::super::notices::wake_receipt_path_for(&outbox_directory);
                    restarted.wake_state = Arc::default();
                    let mut restart_ctx = crate::pool::tests::make_prompt_context_no_owner();
                    restart_ctx.agent_keys = restarted.keys.clone();
                    restart_ctx.rest_client = restarted.rest.clone();
                    restart_ctx.channel_info = crate::pool::ChannelInfoResolver::new(
                        Default::default(),
                        restarted.rest.clone(),
                    );
                    restart_ctx.sharing = Some(Arc::new(restarted));
                    restart_ctx.transcript_tasks = tasks.clone();
                    agent.state.sessions.clear();
                    tokio::time::timeout(
                        std::time::Duration::from_secs(15),
                        crate::pool::run_prompt_task(
                            agent,
                            Some(replay_batch),
                            None,
                            Arc::new(restart_ctx),
                            tx,
                            None,
                            "restart-replay".into(),
                            Default::default(),
                        ),
                    )
                    .await
                    .unwrap();
                    let replay = rx.recv().await.unwrap();
                    assert!(matches!(replay.outcome, crate::pool::PromptOutcome::Ok(_)));
                    acp = replay.agent.acp;
                    assert!(acp.handoff_completion.take().is_none());
                    assert_eq!(
                        std::fs::read_to_string(&wire).unwrap().lines().count(),
                        1,
                        "the fixture ACP process must receive one prompt"
                    );
                } else {
                    acp = result.agent.acp;
                    acp.handoff_completion.take().unwrap().finish(&[]);
                }
            } else {
                let guard =
                    Guard::begin(&mut acp, Some(client.clone()), Some(&batch), tasks.clone())
                        .unwrap();
                guard.reserve().await.unwrap();
                if matches!(
                    mode,
                    "restart"
                        | "expired_restart"
                        | "expired_returned"
                        | "double_crash"
                        | "returned_double_crash"
                        | "follow_up_restart"
                        | "follow_up_returned"
                        | "legacy_return"
                ) {
                    let saved = std::fs::read(outbox_directory.join(format!("{}.json", source.id)))
                        .unwrap();
                    let first: Value = serde_json::from_slice(&saved).unwrap();
                    assert_eq!(first["phase"], "pending");
                    assert!(client
                        .outbox
                        .lock()
                        .unwrap()
                        .next(u64::MAX)
                        .unwrap()
                        .is_none());
                    acp.handoff_completion.take();
                    for crash in 0..if matches!(mode, "double_crash" | "returned_double_crash") {
                        3
                    } else {
                        1
                    } {
                        // Crash after publication but before record deletion. A second
                        // crash during recovery must preserve the exact signed ID.
                        if mode != "double_crash" {
                            std::fs::write(
                                outbox_directory.join(format!("{}.json", source.id)),
                                &saved,
                            )
                            .unwrap();
                        }
                        *client.outbox.lock().unwrap() =
                            super::super::notices::Outbox::new(outbox_directory.clone());
                        client.flush_notice().await.unwrap();
                        if mode == "double_crash" && crash < 2 {
                            let path = outbox_directory.join(format!("{}.json", source.id));
                            let mut actual: Value =
                                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                            assert_eq!(actual["phase"], "ready");
                            assert_eq!(actual["attempts"], crash + 1);
                            // Advance only the retry clock, preserving actual
                            // durable event identity, phase, and attempt count.
                            actual["next_try"] = json!(0);
                            std::fs::write(path, serde_json::to_vec(&actual).unwrap()).unwrap();
                        }
                    }
                }
                if mode == "requeued" {
                    let state = acp.handoff_completion.take().unwrap();
                    state.finish(&[source.id]);
                }
                drop(guard);
                if let Some(state) = acp.handoff_completion.take() {
                    state.finish(&[]);
                }
            }
            tasks.close();
            tokio::time::timeout(std::time::Duration::from_secs(15), tasks.wait())
                .await
                .unwrap();
            if mode == "lost_ack" {
                let path = outbox_directory.join(format!("{}.json", source.id));
                let mut saved: Value =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                assert_eq!(saved["attempts"], 1);
                assert_eq!(saved["event"]["id"], writes.lock().unwrap()[0].id.to_hex());
                saved["next_try"] = json!(0);
                std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
                *client.outbox.lock().unwrap() =
                    super::super::notices::Outbox::new(outbox_directory.clone());
                // A strong lookup must discover the signed return and retire
                // the journal entry without emitting another completion.
                client.flush_notice().await.unwrap();
                assert!(!path.exists());
            }
            if mode == "attempts_exhausted" {
                // The first failed status lookup must not consume a send.
                fail.store(false, Ordering::Relaxed);
                assert_exhausted_recovery(&client, &outbox_directory).await;
            }
            if mode == "lookup_recovers" {
                let mut outbox = super::super::notices::Outbox::new(outbox_directory.clone());
                let mut now = outbox.next(u64::MAX).unwrap().unwrap().record().next_try;
                for failures in 1..=10 {
                    let due = outbox.next(now).unwrap().unwrap();
                    assert_eq!(due.record().attempts, 0);
                    assert_eq!(due.record().lookup_failures, failures);
                    assert!(due.prepare(&client).await.unwrap().is_none());
                    now += match failures {
                        1 => 20,
                        2 => 40,
                        _ => 60,
                    };
                    assert!(outbox.next(now - 1).unwrap().is_none());
                }
                fail.store(false, Ordering::Relaxed);
                let due = outbox.next(now).unwrap().unwrap();
                due.prepare(&client)
                    .await
                    .unwrap()
                    .unwrap()
                    .send()
                    .await
                    .unwrap();
            }
            let emitted = writes.lock().unwrap().clone();
            let expected = matches!(
                mode,
                "tool_failed"
                    | "no_return"
                    | "restart"
                    | "expired_restart"
                    | "follow_up_restart"
                    | "double_crash"
                    | "lookup_recovers"
                    | "lost_ack"
            );
            assert_eq!(
                emitted.len(),
                if mode == "double_crash" {
                    3
                } else {
                    usize::from(expected)
                },
                "{mode}"
            );
            if mode == "double_crash" {
                assert!(
                    emitted.iter().all(|event| event == &emitted[0]),
                    "recovery replays exact signed bytes"
                );
            }
            if expected {
                let notice = &emitted[0];
                assert!(notice.content.contains(if mode == "tool_failed" {
                    "code=tool_failed; category=tool"
                } else {
                    "code=handoff_no_return; category=turn"
                }));
                assert!(!notice.content.contains("super-secret"));
                assert!(!notice.content.contains("private-repository-content"));
                assert_eq!(task::origin(notice).unwrap().unwrap().parent, source.id);
                assert_eq!(
                    task::scope(notice, source.pubkey, now).unwrap(),
                    client.scope
                );
            }
            assert_eq!(
                std::fs::read_dir(&outbox_directory)
                    .map(|entries| entries.count())
                    .unwrap_or(0),
                if mode == "capacity_full" {
                    32
                } else {
                    usize::from(matches!(
                        mode,
                        "lookup_failed" | "requeued" | "attempts_exhausted"
                    ))
                },
                "{mode}"
            );
            acp.shutdown().await;
            server.abort();
        }
    }
}

#[cfg(test)]
pub(crate) mod testing;
