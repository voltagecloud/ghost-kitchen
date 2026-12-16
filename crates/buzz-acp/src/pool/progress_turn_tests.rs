//! A channel turn reports progress through the production prompt path.
use super::tests::make_prompt_context_no_owner;
use super::*;
use buzz_sdk::progress::State;
use nostr::{EventBuilder, Keys, Kind};

/// An ACP agent that answers each prompt with `text` and then `end_turn`.
async fn agent_saying(text: &str, channel_id: Uuid) -> OwnedAgent {
    let update = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "live-session",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": text},
            },
        },
    })
    .to_string()
    .replace('\'', "'\\''");
    let script = format!(
        r#"count=0
while IFS= read -r line; do
  printf '%s\n' '{update}'
  printf '%s\n' "{{\"jsonrpc\":\"2.0\",\"id\":$count,\"result\":{{\"stopReason\":\"end_turn\"}}}}"
  count=$((count + 1))
done"#
    );
    let acp = AcpClient::spawn("bash", &["-c".to_string(), script], &[], false)
        .await
        .expect("spawn ACP script");
    let mut agent = OwnedAgent {
        index: 0,
        acp,
        state: SessionState::default(),
        model_capabilities: None,
        desired_model: None,
        model_overridden: false,
        desired_model_request_id: None,
        desired_model_pending_ack: false,
        startup_effort: None,
        agent_name: "progress-test-agent".into(),
        goose_system_prompt_supported: None,
        protocol_version: 2,
    };
    let scope = SessionScope::Conversation { channel_id };
    agent
        .state
        .sessions
        .insert(scope.clone(), "live-session".into());
    agent
        .state
        .deliveries
        .insert(scope, ChannelDeliveryState::default());
    agent
}

/// A relay bridge that answers every request with no events, so the turn's
/// project and profile lookups resolve to nothing.
async fn empty_relay() -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0; 8192];
                let _ = socket.read(&mut request).await;
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]")
                    .await;
            });
        }
    });
    url
}

/// Run one channel turn on a top-level message in a channel of
/// `channel_type`, with a reporter whose owner is public.
async fn run_turn(channel_type: &str, text: &str) -> Vec<(State, String)> {
    run_turn_for(true, channel_type, text).await
}

/// Run one channel turn as [`run_turn`] does, for a public or private owner.
async fn run_turn_for(public: bool, channel_type: &str, text: &str) -> Vec<(State, String)> {
    let mut fixture = crate::progress::tests::Fixture::new(Ok(public));
    let event = EventBuilder::new(Kind::Custom(9), "please look")
        .sign_with_keys(&Keys::generate())
        .unwrap();
    // A top-level message starts its own thread.
    fixture.root = event.id;
    let channel_id = fixture.channel;
    let agent = agent_saying(text, channel_id).await;
    let mut ctx = make_prompt_context_no_owner();
    ctx.rest_client.base_url = empty_relay().await;
    ctx.channel_info = ChannelInfoResolver::new(
        HashMap::from([(
            channel_id,
            crate::relay::ChannelInfo {
                name: "team".into(),
                channel_type: channel_type.into(),
                description: None,
            },
        )]),
        ctx.rest_client.clone(),
    );
    ctx.progress = Some(Arc::clone(&fixture.reporter));
    let batch = FlushBatch {
        channel_id,
        scope: SessionScope::Conversation { channel_id },
        events: vec![crate::queue::BatchEvent {
            edit: None,
            event,
            prompt_tag: "test".into(),
            received_at: std::time::Instant::now(),
        }],
        cancelled_events: vec![],
        cancel_reason: None,
    };
    let (result_tx, mut result_rx) = mpsc::unbounded_channel();
    run_prompt_task(
        agent,
        Some(batch),
        None,
        Arc::new(ctx),
        result_tx,
        None,
        "progress-turn".into(),
        Default::default(),
    )
    .await;
    let mut result = result_rx.recv().await.expect("prompt result");
    assert!(matches!(result.outcome, PromptOutcome::Ok(_)));
    result.agent.acp.shutdown().await;
    // Summaries post in the background.
    for _ in 0..100 {
        if fixture.posted().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    fixture.posted()
}

#[tokio::test]
async fn channel_turn_posts_working_then_needs_you() {
    let posted = run_turn("stream", "Needs you: pick region A or B").await;
    let states: Vec<State> = posted.iter().map(|(state, _)| *state).collect();
    assert_eq!(states, [State::Working, State::NeedsYou]);
    assert_eq!(posted[1].1, "pick region A or B");
}

#[tokio::test]
async fn channel_turn_without_a_decision_posts_stopped() {
    let posted = run_turn("stream", "Done, see the reply.").await;
    let states: Vec<State> = posted.iter().map(|(state, _)| *state).collect();
    assert_eq!(states, [State::Working, State::Stopped]);
}

#[tokio::test]
async fn dm_turn_posts_no_summary() {
    let posted = run_turn("dm", "Needs you: pick").await;
    assert!(posted.is_empty());
}

/// Regression: the end-of-turn decision check once sliced the first line at a
/// byte index and panicked inside a multi-byte character. The panic crashed the
/// agent after its reply posted, so the requeued turn posted the reply again.
/// It runs for private owners too, before the owner's marker matters.
#[tokio::test]
async fn non_ascii_turn_text_finishes_the_turn() {
    for text in [
        "Status: \u{1F7E2} all green",
        "Summary: \u{2705} fixed",
        "日本語のテキストです",
        "Я закончил работу",
    ] {
        let posted = run_turn("stream", text).await;
        let states: Vec<State> = posted.iter().map(|(state, _)| *state).collect();
        assert_eq!(states, [State::Working, State::Stopped], "{text:?}");
        let posted = run_turn_for(false, "stream", text).await;
        assert!(posted.is_empty(), "a private owner posts nothing: {text:?}");
    }
}

#[tokio::test]
async fn non_ascii_decision_posts_needs_you() {
    let posted = run_turn("stream", "Needs you: 地域 A か B を選んでください").await;
    let states: Vec<State> = posted.iter().map(|(state, _)| *state).collect();
    assert_eq!(states, [State::Working, State::NeedsYou]);
    assert_eq!(posted[1].1, "地域 A か B を選んでください");
}
