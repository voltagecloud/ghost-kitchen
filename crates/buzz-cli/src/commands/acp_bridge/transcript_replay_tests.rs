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
        job_evidence_id: None,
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

const EVIDENCE: &str = "8b491da3669fc0d4cbd518a4a590f2a7a344d992391d4c14d73919aab9646a52";
const TURN: &str = "11000000-0000-4000-8000-000000000001";

fn trace_request(ids: &Ids, root: EventId) -> Value {
    json!({"sessionId":root.to_hex(),"channel":ids.channel,
           "trace":{"trace_id":"run","attempt":"1","role":"implement"}})
}

#[tokio::test]
async fn trace_turns_reconnect_and_duplicate_parts_only_export_opaque_references() {
    let ids = Ids::new();
    let root = root(&ids);
    let request = trace_request(&ids, root.id);
    let mut first = payload(root.id);
    first.turn_id = TURN.into();
    first.job_evidence_id = Some(EVIDENCE.into());
    first.updates[1]["_meta"] = json!({"buzzEvidenceId":"forged"});
    let mut second = first.clone();
    second.updates = first.updates.split_off(2);
    let encrypt =
        |p: &TranscriptPayload, index| part(&ids, &ids.agent, ids.signer.public_key(), p, index, 2);
    let mut harness = start(&ids, Timing::default());
    harness.relay_tx.send(RelayInbound::Live).await.unwrap();
    harness.history.lock().unwrap().0 = vec![root.clone(), encrypt(&second, 1)];
    let (missing, notes) = harness
        .client
        .request(1, "_buzz/traceTurns", request.clone())
        .await;
    assert_eq!(missing["result"], json!({"turns":[]}));
    assert!(notes.is_empty());

    harness.relay_tx.send(RelayInbound::Down).await.unwrap();
    harness
        .history
        .lock()
        .unwrap()
        .0
        .extend([encrypt(&first, 0), encrypt(&first, 0)]);
    harness.relay_tx.send(RelayInbound::Live).await.unwrap();
    for id in [2, 3] {
        let (reply, notes) = harness
            .client
            .request(id, "_buzz/traceTurns", request.clone())
            .await;
        assert!(notes.is_empty());
        assert_eq!(
            reply["result"],
            json!({"trace_id":"run","attempt":"1","role":"implement",
                     "turns":[{"turn_ref":TURN,"evidence_id":EVIDENCE}]}),
            "{reply}"
        );
    }
    for (key, value) in [("trace_id", "other"), ("role", "review"), ("attempt", "2")] {
        let mut wrong = request.clone();
        wrong["trace"][key] = json!(value);
        let (reply, _) = harness.client.request(4, "_buzz/traceTurns", wrong).await;
        assert_eq!(reply["result"], json!({"turns":[]}));
    }
    let mut wrong = request.clone();
    wrong["channel"] = json!(Uuid::new_v4());
    let (denied, _) = harness.client.request(5, "_buzz/traceTurns", wrong).await;
    assert_eq!(denied["error"]["message"], "trace unavailable");
    let (_, notes) = harness
        .client
        .request(6, "session/load", json!({"sessionId":root.id.to_hex()}))
        .await;
    let tool = notes
        .iter()
        .filter_map(|note| note.pointer("/params/update"))
        .find(|update| update["sessionUpdate"] == "tool_call")
        .unwrap();
    assert_eq!(tool["_meta"]["buzzEvidenceId"], EVIDENCE);
    assert!(tool.get("rawInput").is_some());
    second.job_evidence_id = None;
    harness.history.lock().unwrap().0.push(encrypt(&second, 1));
    let (conflict, _) = harness.client.request(7, "_buzz/traceTurns", request).await;
    assert_eq!(conflict["result"], json!({"turns":[]}));
    harness.bridge.abort();
}

#[tokio::test]
async fn trace_turns_deny_expired_gateway_even_with_a_decryptable_copy() {
    let ids = Ids::new();
    let owner = Keys::generate();
    let mut scope = ids.scope();
    scope.owner = owner.public_key();
    let root = root(&ids);
    let now = nostr::Timestamp::now().as_secs();
    let expired = buzz_sdk::gateway::Delegation::grant(ids.signer.public_key(), now - 1, now - 601)
        .unwrap()
        .sign_with_keys(&owner)
        .unwrap();
    let mut turn = payload(root.id);
    turn.turn_id = TURN.into();
    turn.job_evidence_id = Some(EVIDENCE.into());
    let mut harness = start_scope(scope, Timing::default());
    harness.relay_tx.send(RelayInbound::Live).await.unwrap();
    harness.history.lock().unwrap().0 = vec![
        root.clone(),
        expired,
        part(&ids, &ids.agent, ids.signer.public_key(), &turn, 0, 1),
    ];
    let (reply, notes) = harness
        .client
        .request(1, "_buzz/traceTurns", trace_request(&ids, root.id))
        .await;
    assert_eq!(reply["error"]["message"], "trace unavailable");
    assert!(notes.is_empty());
    let load = json!({"sessionId":root.id.to_hex()});
    let (response, notes) = harness
        .client
        .request(3, "session/load", load.clone())
        .await;
    assert!(response.get("result").is_some(), "{response}");
    assert!(!notes
        .iter()
        .any(|note| note.pointer("/params/update/sessionUpdate") == Some(&json!("tool_call"))));
    let renewed =
        buzz_sdk::gateway::build_gateway_grant(&owner, ids.signer.public_key(), now + 600).unwrap();
    harness.history.lock().unwrap().0.push(renewed);
    let (reply, _) = harness
        .client
        .request(2, "_buzz/traceTurns", trace_request(&ids, root.id))
        .await;
    assert_eq!(reply["result"]["turns"][0]["turn_ref"], TURN, "{reply}");
    let (_, notes) = harness.client.request(4, "session/load", load).await;
    assert!(notes
        .iter()
        .any(|note| note.pointer("/params/update/_meta/buzzEvidenceId") == Some(&json!(EVIDENCE))));
    harness.bridge.abort();
}
