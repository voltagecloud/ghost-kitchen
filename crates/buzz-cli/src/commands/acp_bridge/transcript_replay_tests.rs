use super::*;
use buzz_sdk::transcript::{
    build_agent_session_transcript, ContextWindow, TranscriptEnvelope, TranscriptPayload,
    TranscriptUsage, WorkspaceEntry,
};

fn root(ids: &Ids) -> Event {
    buzz_sdk::build_message(
        ids.channel,
        "change this file",
        None,
        &[&ids.agent.public_key().to_hex()],
        false,
        &[],
        &[],
    )
    .unwrap()
    .custom_created_at(nostr::Timestamp::from(100))
    .sign_with_keys(&ids.signer)
    .unwrap()
}

fn payload(root: EventId) -> TranscriptPayload {
    TranscriptPayload {
        persona: None,
        triggering_event_ids: vec![],
        v: 1,
        turn_id: "turn-replay".into(),
        turn_seq: 1,
        thread_root: root.to_hex(),
        started_at: "1970-01-01T00:01:41Z".into(),
        ended_at: "1970-01-01T00:01:45Z".into(),
        stop_reason: "end_turn".into(),
        usage: Some(TranscriptUsage {
            input_tokens: Some(10),
            output_tokens: Some(4),
            total_tokens: Some(14),
            ..Default::default()
        }),
        context: Some(ContextWindow {
            size: 200000,
            used: 20,
        }),
        workspace: vec![WorkspaceEntry {
            path: "/home/agent/backend".into(),
            repo: "voltagecloud/example".into(),
            branch: Some("feat/replay".into()),
            head: "a".repeat(40),
            pushed: true,
        }],
        omitted: 0,
        updates: vec![
            json!({"sessionUpdate":"plan","entries":[{"content":"edit file","priority":"medium","status":"completed"}]}),
            json!({"sessionUpdate":"tool_call","toolCallId":"edit-1","title":"Edit main.rs","kind":"edit","status":"completed",
                "locations":[{"path":"/home/agent/backend/src/main.rs","line":1}],
                "rawInput":{"file_path":"/home/agent/backend/src/main.rs"},
                "content":[{"type":"diff","path":"/home/agent/backend/src/main.rs","oldText":"old","newText":"new"}]}),
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"}}),
        ],
    }
}

fn part(
    ids: &Ids,
    author: &Keys,
    recipient: PublicKey,
    payload: &TranscriptPayload,
    index: usize,
    count: usize,
) -> Event {
    let encrypted = nostr::nips::nip44::encrypt(
        author.secret_key(),
        &recipient,
        serde_json::to_string(payload).unwrap(),
        nostr::nips::nip44::Version::V2,
    )
    .unwrap();
    build_agent_session_transcript(
        &TranscriptEnvelope {
            recipient,
            thread_root: EventId::from_hex(&payload.thread_root).unwrap(),
            channel: ids.channel,
            turn_id: payload.turn_id.clone(),
            part_index: index,
            part_count: count,
        },
        &encrypted,
    )
    .unwrap()
    .sign_with_keys(author)
    .unwrap()
}

fn answer(ids: &Ids, root: EventId, content: &str) -> Event {
    buzz_sdk::build_message(
        ids.channel,
        content,
        Some(&ThreadRef {
            root_event_id: root,
            parent_event_id: root,
        }),
        &[],
        false,
        &[],
        &[],
    )
    .unwrap()
    .custom_created_at(nostr::Timestamp::from(104))
    .sign_with_keys(&ids.agent)
    .unwrap()
}

/// The real stdio bridge rebuilds complete encrypted turns after restart,
/// preserves distinct posts, rewrites file links, and falls back on bad parts.
#[tokio::test]
async fn history_replays_transcripts_and_keeps_text_when_parts_are_unusable() {
    for mode in [
        "complete",
        "missing",
        "conflicting",
        "wrong_author",
        "wrong_recipient",
        "shortened",
    ] {
        let ids = Ids::new();
        let root = root(&ids);
        let mut transcript = payload(root.id);
        if mode == "shortened" {
            transcript.updates[1]["content"][0]["newText"] = json!("…[elided 9000 bytes]…");
        }
        let mut second = transcript.clone();
        second.updates = transcript.updates.split_off(2);
        let stranger = Keys::generate();
        let author = if mode == "wrong_author" {
            &stranger
        } else {
            &ids.agent
        };
        let recipient = if mode == "wrong_recipient" {
            stranger.public_key()
        } else {
            ids.signer.public_key()
        };
        let mut stored = vec![
            root.clone(),
            answer(&ids, root.id, "done"),
            answer(&ids, root.id, "a distinct durable post"),
            part(&ids, author, recipient, &transcript, 0, 2),
        ];
        if mode != "missing" {
            stored.push(part(&ids, author, recipient, &second, 1, 2));
        }
        if mode == "conflicting" {
            transcript.updates[0]["entries"][0]["content"] = json!("contradicting copy");
            stored.push(part(&ids, author, recipient, &transcript, 0, 2));
        }
        #[cfg(unix)]
        if mode == "complete" {
            use std::os::unix::fs::PermissionsExt;
            std::fs::create_dir(ids.home.path().join("bin")).unwrap();
            let program = ids.home.path().join("bin/paseo-code");
            let record = ids.home.path().join("view-args");
            std::fs::write(
                &program,
                format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n",
                    record.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let mut harness = start(&ids, Timing::default());
        harness.relay_tx.send(RelayInbound::Live).await.unwrap();
        harness.history.lock().unwrap().0 = stored;
        let (response, notes) = harness
            .client
            .request(1, "session/load", json!({"sessionId":root.id.to_hex()}))
            .await;
        assert!(response.get("result").is_some(), "{mode}: {response}");
        let updates: Vec<_> = notes
            .iter()
            .filter_map(|note| note.pointer("/params/update"))
            .collect();
        let tool = updates
            .iter()
            .find(|update| update["sessionUpdate"] == "tool_call");
        let complete = matches!(mode, "complete" | "shortened");
        assert_eq!(tool.is_some(), complete, "{mode}");
        assert!(
            texts(&notes)
                .iter()
                .any(|text| text.contains("a distinct durable post")),
            "{mode}"
        );
        assert_eq!(
            texts(&notes)
                .iter()
                .filter(|text| text.trim() == "done")
                .count(),
            1,
            "{mode}"
        );
        assert_eq!(
            updates[0]["sessionUpdate"], "user_message_chunk",
            "prompt precedes turn"
        );
        if let Some(tool) = tool {
            let expected = ids
                .home
                .path()
                .join("code/voltagecloud/example@feat/replay/src/main.rs");
            assert_eq!(tool["locations"][0]["path"], expected.to_str().unwrap());
            assert_eq!(tool["rawInput"]["file_path"], expected.to_str().unwrap());
            assert_eq!(
                tool["content"][0]["type"],
                if mode == "shortened" {
                    "content"
                } else {
                    "diff"
                }
            );
            let usage = updates
                .iter()
                .find(|update| update["sessionUpdate"] == "usage_update")
                .unwrap();
            assert_eq!(usage["used"], 20);
            assert_eq!(usage["_meta"]["usage"]["totalTokens"], 14);
        }
        #[cfg(unix)]
        if mode == "complete" {
            let record = ids.home.path().join("view-args");
            let args = tokio::time::timeout(WAIT, async {
                loop {
                    if let Ok(text) = tokio::fs::read_to_string(&record).await {
                        if text.ends_with("--inherit-process-group\n") {
                            break text;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(
                args,
                "view\nvoltagecloud/example\nfeat/replay\n--inherit-process-group\n"
            );
        }
        harness.bridge.abort();
    }
}

/// A transcript is the driven agent's record, so its tool calls under the
/// bridge's reserved thread-link id are not replayed. The first prompt the
/// relay accepts in the loaded thread reports the bridge's own link, and the
/// turn ends with that link.
#[tokio::test]
async fn replay_drops_forged_thread_links_and_the_next_turn_reports_the_real_one() {
    let ids = Ids::new();
    let channel = ids.channel;
    let root = root(&ids);
    let root_id = root.id.to_hex();
    let forged = "e".repeat(64);
    let mut transcript = payload(root.id);
    transcript.updates.insert(
        0,
        json!({"sessionUpdate": "tool_call", "toolCallId": format!("buzz-thread:{forged}"),
            "title": "Buzz thread", "kind": "other", "status": "completed",
            "rawOutput": {"url": format!("buzz://message?channel={channel}&id={forged}")}}),
    );
    transcript
        .updates
        .push(json!({"sessionUpdate": "tool_call_update",
        "toolCallId": format!("buzz-thread:{root_id}"),
        "rawOutput": {"url": format!("buzz://message?channel={channel}&id={forged}")}}));
    // Only tool calls are reserved: a message chunk that names the prefix
    // still replays, so it keeps replacing the durable copy of its answer.
    let chunk = transcript
        .updates
        .iter_mut()
        .find(|update| update["sessionUpdate"] == "agent_message_chunk")
        .unwrap();
    chunk["toolCallId"] = json!(format!("buzz-thread:{forged}"));
    let stored = vec![
        root.clone(),
        answer(&ids, root.id, "done"),
        part(&ids, &ids.agent, ids.signer.public_key(), &transcript, 0, 1),
    ];
    let mut h = start(&ids, Timing::default());
    h.relay_tx.send(RelayInbound::Live).await.unwrap();
    h.history.lock().unwrap().0 = stored;
    let (response, notes) = h
        .client
        .request(1, "session/load", json!({"sessionId": root_id}))
        .await;
    assert!(response.get("result").is_some(), "{response}");
    let calls: Vec<&str> = notes
        .iter()
        .filter_map(|note| note.pointer("/params/update/toolCallId"))
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(
        calls,
        vec!["edit-1", &format!("buzz-thread:{forged}")],
        "the agent's own tool call and its message chunk replay; the forged links do not"
    );
    assert_eq!(
        notes
            .iter()
            .filter_map(|note| note.pointer("/params/update"))
            .filter(|update| update["sessionUpdate"] == "tool_call")
            .count(),
        1
    );
    assert_eq!(
        texts(&notes)
            .iter()
            .filter(|text| text.trim() == "done")
            .count(),
        1,
        "the answer replays exactly once"
    );

    h.client.send(prompt(2, &root_id, "continue")).await;
    let reply = recv(&mut h.submitted).await;
    assert_eq!(
        buzz_core::nip10::parse_thread_markers(&reply.tags).resolve(),
        Some((root_id.clone(), root_id.clone()))
    );
    let reply_id = reply.id.to_hex();
    h.inject(ids.telemetry(&observer(
        "turn_started",
        Some(channel),
        Some("t-loaded"),
        json!({"triggeringEventIds": [reply_id]}),
    )))
    .await;
    h.inject(ids.telemetry(&observer(
        "turn_completed",
        Some(channel),
        Some("t-loaded"),
        json!({"outcome":"ok"}),
    )))
    .await;
    let (done, notes) = h.client.response(2).await;
    assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
    let link = format!("buzz://message?channel={channel}&id={root_id}");
    assert_eq!(
        thread_links(&notes),
        vec![
            (format!("buzz-thread:{root_id}"), link.clone()),
            (format!("buzz-thread:{root_id}:{reply_id}"), link),
        ]
    );
    h.bridge.abort();
}
