use super::*;
use nostr::Keys;

#[derive(Default)]
struct NoRelay {
    channels: std::sync::Mutex<Vec<uuid::Uuid>>,
}
impl BridgeRelay for NoRelay {
    fn set_channels(&self, channels: Vec<uuid::Uuid>) {
        *self.channels.lock().unwrap() = channels;
    }
    async fn prepare_prompt(
        &self,
        _channel: uuid::Uuid,
        _content: String,
        _root: Option<String>,
    ) -> Result<Event, CliError> {
        Err(problem("unexpected relay call"))
    }
    async fn submit(&self, _event: Event) -> Result<(), CliError> {
        Err(problem("unexpected relay call"))
    }
    async fn publish_ephemeral(&self, _event: Event) -> Result<(), CliError> {
        Err(problem("unexpected relay call"))
    }
}

fn sample_bridge() -> (Bridge<NoRelay>, mpsc::Receiver<Value>) {
    let signer = Keys::generate();
    let scope = Scope {
        owner: signer.public_key(),
        signer,
        agent: Some(Keys::generate().public_key()),
        channel: Some(uuid::Uuid::new_v4()),
        home: std::path::PathBuf::from("/nonexistent"),
        paseo_code: std::path::PathBuf::from("/nonexistent/paseo-code"),
    };
    let (out, replies) = mpsc::channel(4);
    let (ops, _) = mpsc::channel(4);
    let bridge = Bridge {
        views: BranchViews::new(scope.paseo_code.clone(), scope.home.clone()),
        scope,
        relay: Arc::new(NoRelay::default()),
        out,
        ops,
        timing: Timing::default(),
        sessions: HashMap::new(),
        history_ops: 1,
        memberships: Arc::new(Memberships::default()),
        loading: HashMap::from([(
            "missing".to_owned(),
            HistoryLoad {
                token: 1,
                items: false,
                overflowed: false,
                project: None,
                cwd: None,
            },
        )]),
        history_live: Vec::new(),
        history_live_bytes: 0,
        relay_live: false,
        relay_error: None,
        seen: RecentIds::new(SEEN_EVENT_CAP),
        tick: 0,
        names: Arc::new(Names::default()),
        peer_names: 0,
        prepares: Arc::new(Semaphore::new(4)),
        workspaces: Arc::new(workspaces::Cache::default()),
        route_ops: 0,
        view: Default::default(),
    };
    (bridge, replies)
}

/// An invalid completion is an ACP error response, not a fatal loop error.
#[tokio::test]
async fn missing_root_completion_answers_error_and_keeps_session_creation_available() {
    let (mut bridge, mut replies) = sample_bridge();
    assert!(bridge
        .finish_history_load(
            json!(7),
            "missing".into(),
            1,
            None,
            Ok(Replay {
                facts: Default::default(),
                turns: Vec::new(),
                events: Vec::new(),
                labels: HashMap::new()
            })
        )
        .await
        .is_ok());
    let error = replies.recv().await.unwrap();
    assert_eq!(error["id"], 7);
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("missing a valid thread root"));
    assert!(bridge.sessions.is_empty());
    bridge.on_session_new(json!(8), &json!({})).await.unwrap();
    let next = replies.recv().await.unwrap();
    assert_eq!(next["id"], 8);
    assert!(next["result"]["sessionId"].is_string());
}

#[tokio::test]
async fn delayed_peer_name_cannot_duplicate_a_newer_replay() {
    let (mut bridge, mut replies) = sample_bridge();
    bridge.on_session_new(json!(1), &json!({})).await.unwrap();
    let response = replies.recv().await.unwrap();
    let session = response["result"]["sessionId"].as_str().unwrap().to_owned();
    let state = bridge.sessions.get_mut(&session).unwrap();
    state.replay_epoch = 2;
    bridge.peer_names = 1;
    bridge.on_op(Op::PeerNameWarmed).await.unwrap();
    assert!(replies.try_recv().is_err());
    assert_eq!(bridge.peer_names, 0);
    assert_eq!(bridge.sessions[&session].replay_epoch, 2);
    bridge.sessions.remove(&session);
    bridge.on_op(Op::PeerNameWarmed).await.unwrap();
    assert!(replies.try_recv().is_err());
    assert_eq!(bridge.peer_names, 0);
}

/// Even an indefinitely blocked replay must establish subscription coverage.
#[tokio::test]
async fn history_load_subscribes_before_writing_to_a_full_output_queue() {
    let (mut bridge, _replies) = sample_bridge();
    let channel = uuid::Uuid::new_v4();
    let root = nostr::EventBuilder::new(nostr::Kind::Custom(9), "history")
        .tags([
            nostr::Tag::parse(["h", &channel.to_string()]).unwrap(),
            nostr::Tag::public_key(bridge.scope.agent.unwrap()),
        ])
        .sign_with_keys(&bridge.scope.signer)
        .unwrap();
    for _ in 0..4 {
        bridge.out.try_send(json!({})).unwrap();
    }
    let relay = Arc::clone(&bridge.relay);
    let load = bridge.finish_history_load(
        json!(1),
        "missing".into(),
        1,
        None,
        Ok(Replay {
            facts: Default::default(),
            events: vec![root],
            labels: HashMap::new(),
            turns: Vec::new(),
        }),
    );
    assert!(tokio::time::timeout(Duration::from_millis(50), load)
        .await
        .is_err());
    assert_eq!(*relay.channels.lock().unwrap(), vec![channel]);
}

fn peer_message(author: &Keys, text: &str) -> Event {
    nostr::EventBuilder::new(nostr::Kind::Custom(9), text)
        .sign_with_keys(author)
        .unwrap()
}

#[tokio::test]
async fn peer_labels_complete_out_of_order_but_messages_stay_ordered() {
    let (mut bridge, mut replies) = sample_bridge();
    bridge.on_session_new(json!(1), &json!({})).await.unwrap();
    let response = replies.recv().await.unwrap();
    let session = response["result"]["sessionId"].as_str().unwrap().to_owned();
    bridge.sessions.get_mut(&session).unwrap().root = Some("root".into());
    let first = peer_message(&Keys::generate(), "first");
    let second = peer_message(&Keys::generate(), "second");
    bridge.queue_peer_message(&session, &first).await.unwrap();
    bridge.queue_peer_message(&session, &second).await.unwrap();
    bridge
        .finish_peer_name(&session, 0, "root", second.id, "Ben".into())
        .await
        .unwrap();
    assert!(replies.try_recv().is_err());
    bridge
        .finish_peer_name(&session, 0, "root", first.id, "Ada".into())
        .await
        .unwrap();
    let a = replies.recv().await.unwrap();
    let b = replies.recv().await.unwrap();
    assert_eq!(
        a["params"]["update"]["content"]["text"],
        "\n\n[Ada] first\n\n"
    );
    assert_eq!(
        b["params"]["update"]["content"]["text"],
        "\n\n[Ben] second\n\n"
    );
    // An agent-mode session keeps plain chunks; only thread mode marks
    // posts for the plugin's speaker rows.
    assert!(a["params"]["update"].get("messageId").is_none(), "{a}");
    bridge
        .finish_peer_name(&session, 0, "root", first.id, "Ada".into())
        .await
        .unwrap();
    assert!(replies.try_recv().is_err());
}

#[tokio::test]
async fn peer_label_completion_is_fenced_by_replay_root_and_session_removal() {
    let (mut bridge, mut replies) = sample_bridge();
    bridge.on_session_new(json!(1), &json!({})).await.unwrap();
    let response = replies.recv().await.unwrap();
    let session = response["result"]["sessionId"].as_str().unwrap().to_owned();
    bridge.sessions.get_mut(&session).unwrap().root = Some("root".into());
    let event = peer_message(&Keys::generate(), "late");
    bridge.queue_peer_message(&session, &event).await.unwrap();
    bridge.sessions.get_mut(&session).unwrap().replay_epoch = 1;
    bridge
        .finish_peer_name(&session, 0, "root", event.id, "Old".into())
        .await
        .unwrap();
    assert!(replies.try_recv().is_err());
    bridge
        .finish_peer_name(&session, 1, "old-root", event.id, "Old".into())
        .await
        .unwrap();
    assert!(replies.try_recv().is_err());
    bridge.sessions.remove(&session);
    bridge
        .finish_peer_name(&session, 1, "root", event.id, "Old".into())
        .await
        .unwrap();
    assert!(replies.try_recv().is_err());
}

#[tokio::test]
async fn peer_queue_pressure_delivers_fallback_without_late_duplicates() {
    let (mut bridge, mut replies) = sample_bridge();
    bridge.on_session_new(json!(1), &json!({})).await.unwrap();
    let response = replies.recv().await.unwrap();
    let session = response["result"]["sessionId"].as_str().unwrap().to_owned();
    bridge.sessions.get_mut(&session).unwrap().root = Some("root".into());
    let author = Keys::generate();
    let first = peer_message(&author, "first");
    bridge.queue_peer_message(&session, &first).await.unwrap();
    let large = peer_message(&author, &"x".repeat(256 * 1024 + 1));
    bridge.queue_peer_message(&session, &large).await.unwrap();
    let a = replies.recv().await.unwrap();
    let b = replies.recv().await.unwrap();
    assert!(a["params"]["update"]["content"]["text"]
        .as_str()
        .unwrap()
        .contains("first"));
    assert!(b["params"]["update"]["content"]["text"]
        .as_str()
        .unwrap()
        .contains(&large.content));
    assert!(bridge.sessions[&session].peer_messages.is_empty());
    bridge
        .finish_peer_name(&session, 0, "root", first.id, "Late".into())
        .await
        .unwrap();
    assert!(replies.try_recv().is_err());
}

#[tokio::test]
async fn eviction_flushes_accepted_peer_text_before_removing_session() {
    let (mut bridge, mut replies) = sample_bridge();
    bridge.on_session_new(json!(1), &json!({})).await.unwrap();
    let response = replies.recv().await.unwrap();
    let session = response["result"]["sessionId"].as_str().unwrap().to_owned();
    bridge.sessions.get_mut(&session).unwrap().root = Some("root".into());
    let event = peer_message(&Keys::generate(), "before eviction");
    bridge.queue_peer_message(&session, &event).await.unwrap();
    assert!(bridge.evict_idle_session().await.unwrap());
    let shown = replies.recv().await.unwrap();
    assert!(shown["params"]["update"]["content"]["text"]
        .as_str()
        .unwrap()
        .contains("before eviction"));
    assert!(!bridge.sessions.contains_key(&session));
    bridge
        .finish_peer_name(&session, 0, "root", event.id, "Late".into())
        .await
        .unwrap();
    assert!(replies.try_recv().is_err());
}

#[tokio::test]
async fn cancellation_flushes_peer_text_before_the_final_response() {
    let (mut bridge, mut replies) = sample_bridge();
    bridge.on_session_new(json!(1), &json!({})).await.unwrap();
    let response = replies.recv().await.unwrap();
    let session = response["result"]["sessionId"].as_str().unwrap().to_owned();
    let state = bridge.sessions.get_mut(&session).unwrap();
    state.root = Some("root".into());
    state.pending = Some(PendingPrompt::new(
        json!(3),
        0,
        Prompt::default(),
        Phase::Posted,
    ));
    let event = peer_message(&Keys::generate(), "before cancellation");
    bridge.queue_peer_message(&session, &event).await.unwrap();
    bridge.finish(&session, "cancelled").await.unwrap();
    let shown = replies.recv().await.unwrap();
    assert!(shown["params"]["update"]["content"]["text"]
        .as_str()
        .unwrap()
        .contains("before cancellation"));
    let done = replies.recv().await.unwrap();
    assert_eq!(done["result"]["stopReason"], "cancelled");
    bridge
        .finish_peer_name(&session, 0, "root", event.id, "Late".into())
        .await
        .unwrap();
    assert!(replies.try_recv().is_err());
}

#[tokio::test]
async fn replay_merges_mixed_queued_reply_kinds_in_order_once() {
    let (mut bridge, mut replies) = sample_bridge();
    bridge.on_session_new(json!(1), &json!({})).await.unwrap();
    let response = replies.recv().await.unwrap();
    let session = response["result"]["sessionId"].as_str().unwrap().to_owned();
    let channel = bridge.scope.channel.unwrap();
    let root = nostr::EventBuilder::new(nostr::Kind::Custom(9), "history")
        .tags([
            nostr::Tag::parse(["h", &channel.to_string()]).unwrap(),
            nostr::Tag::public_key(bridge.scope.agent.unwrap()),
        ])
        .custom_created_at(nostr::Timestamp::from(10))
        .sign_with_keys(&bridge.scope.signer)
        .unwrap();
    bridge.sessions.get_mut(&session).unwrap().root = Some(root.id.to_hex());
    let first = nostr::EventBuilder::new(nostr::Kind::Custom(9), "durable first")
        .custom_created_at(nostr::Timestamp::from(20))
        .sign_with_keys(&Keys::generate())
        .unwrap();
    bridge.queue_peer_message(&session, &first).await.unwrap();
    let event = nostr::EventBuilder::new(nostr::Kind::Custom(40002), "live-only reply")
        .custom_created_at(nostr::Timestamp::from(30))
        .sign_with_keys(&Keys::generate())
        .unwrap();
    bridge.queue_peer_message(&session, &event).await.unwrap();
    bridge.loading.insert(
        session.clone(),
        HistoryLoad {
            token: 2,
            items: false,
            overflowed: false,
            project: None,
            cwd: None,
        },
    );
    bridge.history_ops = 1;
    let prior = bridge
        .sessions
        .get(&session)
        .map(|state| (state.generation, state.last_used));
    bridge
        .finish_history_load(
            json!(2),
            session.clone(),
            2,
            prior,
            Ok(Replay {
                facts: Default::default(),
                events: vec![root.clone(), first.clone()],
                labels: HashMap::new(),
                turns: Vec::new(),
            }),
        )
        .await
        .unwrap();
    let mut shown = Vec::new();
    while let Ok(frame) = replies.try_recv() {
        if let Some(text) = frame["params"]["update"]["content"]["text"].as_str() {
            shown.push(text.to_owned());
        }
    }
    assert_eq!(shown.len(), 3, "{shown:?}");
    assert_eq!(shown[0], "history");
    assert!(shown[1].contains("durable first"));
    assert!(shown[2].contains("live-only reply"));
    bridge
        .finish_peer_name(&session, 0, &root.id.to_hex(), event.id, "Late".into())
        .await
        .unwrap();
    assert!(replies.try_recv().is_err());
}
