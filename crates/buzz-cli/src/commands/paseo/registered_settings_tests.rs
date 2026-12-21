use super::*;
use buzz_session_control::agent_settings::MAX_AGENTS;
use futures_util::{SinkExt, StreamExt};
use std::sync::{Arc, Mutex};
use tokio_tungstenite::tungstenite::Message;

type Seen = Arc<Mutex<Vec<Value>>>;

/// A loopback relay standing in for the manager: it opens each owner-signed
/// request, records its payload and replies with `respond(payload)`.
async fn manager(respond: fn(&Value) -> Value) -> (Manager, Seen, tokio::task::JoinHandle<()>) {
    let owner = Keys::generate();
    let manager_keys = Keys::generate();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = format!("ws://{}", listener.local_addr().unwrap());
    let seen: Seen = Arc::default();
    let record = Arc::clone(&seen);
    let (keys, owner_pub) = (manager_keys.clone(), owner.public_key());
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ws.send(Message::Text(
                json!(["AUTH", "challenge"]).to_string().into(),
            ))
            .await
            .unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let frame: Value = serde_json::from_str(&text).unwrap();
                let reply = match frame[0].as_str().unwrap() {
                    "AUTH" => json!(["OK", frame[1]["id"], true, ""]),
                    "REQ" => json!(["EOSE", "paseo-pairing"]),
                    "EVENT" => {
                        let event: nostr::Event = serde_json::from_value(frame[1].clone()).unwrap();
                        let opened = buzz_session_control::open_request(&event, &keys).unwrap();
                        assert_eq!(
                            (opened.signer, opened.request.op),
                            (owner_pub, Op::AgentConfig)
                        );
                        assert!(opened.auth_tag.is_none());
                        record.lock().unwrap().push(opened.request.payload.clone());
                        ws.send(Message::Text(
                            json!(["OK", event.id, true, ""]).to_string().into(),
                        ))
                        .await
                        .unwrap();
                        let reply = buzz_session_control::build_reply(
                            &keys,
                            &owner_pub,
                            &event.id,
                            &buzz_session_control::Reply::done(
                                opened.request.request_id,
                                respond(&opened.request.payload),
                            ),
                            Timestamp::now(),
                        )
                        .unwrap();
                        json!(["EVENT", "paseo-pairing", reply])
                    }
                    other => panic!("unexpected {other}"),
                };
                ws.send(Message::Text(reply.to_string().into()))
                    .await
                    .unwrap();
            }
        }
    });
    let manager = Manager {
        relay,
        owner,
        manager: manager_keys.public_key(),
    };
    (manager, seen, task)
}

fn agent() -> PublicKey {
    Keys::parse(&"22".repeat(32)).unwrap().public_key()
}

fn no_input() -> Result<Zeroizing<String>, CliError> {
    panic!("this action reads no input")
}

#[tokio::test]
async fn list_asks_the_manager_not_a_journal_and_projects_safe_names() {
    let (manager, seen, task) = manager(|_| {
        json!({"ok": true, "truncated": false, "extra": "dropped", "agents": [
            {"agent": agent().to_hex(), "name": "Desktop \u{202e}Scout", "launch": "dropped"},
            {"agent": "ab".repeat(32), "name": "\u{200b}"},
        ]})
    })
    .await;
    let listed = execute(&manager, AgentConfigAction::List, no_input)
        .await
        .unwrap();
    assert_eq!(
        listed,
        json!({"truncated": false, "agents": [
            {"agent": agent().to_hex(), "name": "Desktop Scout"},
            {"agent": "ab".repeat(32), "name": "Agent abababab"},
        ]})
    );
    // The request names only this owner's relay: no journal and no agent.
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        [json!({"action": "list", "relay": manager.relay()})]
    );
    task.abort();
}

#[tokio::test]
async fn registered_returns_the_listed_keys_and_whether_more_exist() {
    for truncated in [false, true] {
        let respond: fn(&Value) -> Value = if truncated {
            |_| json!({"ok": true, "truncated": true, "agents": [{"agent": agent().to_hex(), "name": "Scout"}]})
        } else {
            |_| json!({"ok": true, "truncated": false, "agents": [{"agent": agent().to_hex(), "name": "Scout"}]})
        };
        let (manager, seen, task) = manager(respond).await;
        assert_eq!(
            registered(&manager).await.unwrap(),
            (vec![agent()], truncated)
        );
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            [json!({"action": "list", "relay": manager.relay()})]
        );
        task.abort();
    }
    let (manager, _, task) = manager(|_| json!({"ok": true, "agents": []})).await;
    assert!(registered(&manager).await.is_err());
    task.abort();
}

#[tokio::test]
async fn list_refuses_a_malformed_or_unbounded_manager_reply() {
    for respond in [
        (|_: &Value| json!({"ok": true, "agents": []})) as fn(&Value) -> Value,
        |_| json!({"ok": true, "truncated": false, "agents": [{"agent": "not-a-key", "name": "x"}]}),
        |_| {
            let entry = json!({"agent": agent().to_hex(), "name": "x"});
            json!({"ok": true, "truncated": true, "agents": vec![entry; MAX_AGENTS + 1]})
        },
    ] {
        let (manager, _, task) = manager(respond).await;
        assert!(execute(&manager, AgentConfigAction::List, no_input)
            .await
            .is_err());
        task.abort();
    }
}

#[tokio::test]
async fn show_and_apply_require_an_agent_and_list_refuses_one() {
    for (action, agent) in [
        ("show", None),
        ("apply", None),
        ("list", Some(agent())),
        ("delete", None),
    ] {
        assert!(matches!(
            AgentConfigAction::parse(action, agent),
            Err(CliError::Usage(_))
        ));
    }
    assert_eq!(
        AgentConfigAction::parse("list", None).unwrap(),
        AgentConfigAction::List
    );
    assert_eq!(
        AgentConfigAction::parse("show", Some(agent())).unwrap(),
        AgentConfigAction::Show(agent())
    );
    assert_eq!(
        AgentConfigAction::parse("apply", Some(agent())).unwrap(),
        AgentConfigAction::Apply(agent())
    );
}

fn input(text: Value) -> impl FnOnce() -> Result<Zeroizing<String>, CliError> {
    move || Ok(Zeroizing::new(text.to_string()))
}

/// The manager's reply to an apply: the settings it was sent, at revision 8.
fn applied(payload: &Value) -> Value {
    json!({"ok": true, "agent": payload["agent"], "revision": "8",
        "settings": payload["settings"], "recovery": null})
}

#[tokio::test]
async fn apply_sends_every_settings_field_and_refuses_omitted_or_oversized_ones() {
    let (manager, seen, task) = manager(applied).await;
    let clear = json!({"runtime": "codex", "model": null, "effort": null, "instructions": ""});
    let result = execute(
        &manager,
        AgentConfigAction::Apply(agent()),
        input(json!({"revision": "7", "settings": clear})),
    )
    .await
    .unwrap();
    assert_eq!(
        result,
        json!({"agent": agent(), "revision": "8", "settings": clear, "recovery": null})
    );
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        [
            json!({"action": "apply", "agent": agent(), "relay": manager.relay(),
            "revision": "7", "settings": clear})
        ]
    );
    // An omitted field would otherwise read as a clear; oversized text cannot travel.
    let mut omitted = clear.clone();
    omitted.as_object_mut().unwrap().remove("effort");
    let mut escaped = clear.clone();
    escaped["instructions"] = "\u{1}".repeat(6_000).into();
    for settings in [omitted, escaped] {
        let refused = execute(
            &manager,
            AgentConfigAction::Apply(agent()),
            input(json!({"revision": "7", "settings": settings})),
        )
        .await;
        assert!(matches!(refused, Err(CliError::Usage(_))));
    }
    assert_eq!(seen.lock().unwrap().len(), 1);
    task.abort();
}

/// A stored prompt that cannot travel: withheld, with its size.
fn withheld(payload: &Value) -> Value {
    json!({"ok": true, "agent": payload["agent"], "revision": "9",
        "settings": {"runtime": "codex", "model": "m", "effort": null, "instructions": null},
        "recovery": {"code": "stored_instructions_unavailable", "stored_bytes": 40_000}})
}

#[tokio::test]
async fn show_passes_a_withheld_prompt_on_as_recovery_never_as_empty_text() {
    let (fake, _, task) = manager(withheld).await;
    let shown = execute(&fake, AgentConfigAction::Show(agent()), no_input)
        .await
        .unwrap();
    assert!(shown["settings"]["instructions"].is_null());
    assert_eq!(
        shown["recovery"],
        json!({"code": "stored_instructions_unavailable", "stored_bytes": 40_000})
    );
    // Restating the read is not an apply: the owner must replace or clear.
    let restated = json!({"revision": "9", "settings": shown["settings"]});
    assert!(matches!(
        execute(&fake, AgentConfigAction::Apply(agent()), input(restated)).await,
        Err(CliError::Usage(_))
    ));
    task.abort();
    // A reply that withholds the prompt without saying why, or the reverse, is refused.
    for respond in [
        (|payload: &Value| {
            let mut reply = withheld(payload);
            reply["recovery"] = Value::Null;
            reply
        }) as fn(&Value) -> Value,
        |payload| {
            let mut reply = withheld(payload);
            reply["settings"]["instructions"] = "text".into();
            reply
        },
    ] {
        let (fake, _, task) = manager(respond).await;
        assert!(execute(&fake, AgentConfigAction::Show(agent()), no_input)
            .await
            .is_err());
        task.abort();
    }
}
