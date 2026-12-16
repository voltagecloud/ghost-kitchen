//! Server-only observer transport. One overlapping history/live REQ; no owner
//! keys, authority changes, or reconstruction of owner-addressed history.
use std::{io::Write, time::Duration};

use buzz_core::observer::{
    decrypt_observer_payload, OBSERVER_AGENT_TAG, OBSERVER_FRAME_TAG, OBSERVER_FRAME_TELEMETRY,
};
use buzz_ws_client::{NostrWsConnection, RelayMessage, WsClientError};
use nostr::Event;
use serde_json::{json, Value};

use crate::{client::BuzzClient, error::CliError};

fn tag<'a>(event: &'a Event, key: &str) -> Option<&'a str> {
    event.tags.iter().find_map(|tag| {
        let parts = tag.as_slice();
        (parts.first().map(String::as_str) == Some(key))
            .then(|| parts.get(1).map(String::as_str))
            .flatten()
    })
}

fn emit(value: &Value) -> Result<(), CliError> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{value}")
        .and_then(|_| out.flush())
        .map_err(|e| CliError::Other(e.to_string()))
}

/// Return only signed telemetry addressed to this identity, matching its
/// claimed agent. Channel checks apply to every inner event, not its envelope.
fn decode(client: &BuzzClient, event: &Event, channel: &str) -> Vec<Value> {
    if event.kind.as_u16() != 24200
        || tag(event, "p") != Some(client.keys().public_key().to_hex().as_str())
        || tag(event, OBSERVER_FRAME_TAG) != Some(OBSERVER_FRAME_TELEMETRY)
        || tag(event, OBSERVER_AGENT_TAG) != Some(event.pubkey.to_hex().as_str())
        || event.verify().is_err()
    {
        return Vec::new();
    }
    let Ok(outer) = decrypt_observer_payload::<Value>(client.keys(), event) else {
        return Vec::new();
    };
    let events = if outer["kind"] == "batch" {
        outer["payload"]["events"]
            .as_array()
            .map(|v| v.iter().take(1024).cloned().collect())
            .unwrap_or_default()
    } else {
        vec![outer]
    };
    events
        .into_iter()
        .filter(|v| v["channelId"].as_str() == Some(channel) && v["kind"] != "batch")
        .map(|value| json!({"type":"frame", "agent":event.pubkey.to_hex(), "event":value}))
        .collect()
}

pub(super) async fn run(client: &BuzzClient, channel: uuid::Uuid) -> Result<(), CliError> {
    let url = client
        .relay_url()
        .replacen("https://", "wss://", 1)
        .replacen("http://", "ws://", 1);
    let mut socket = tokio::time::timeout(
        Duration::from_secs(30),
        NostrWsConnection::connect_authenticated(&url, client.keys(), client.auth_tag()),
    )
    .await
    .map_err(|_| CliError::Other("activity connection deadline expired".into()))?
    .map_err(|e| CliError::Other(e.to_string()))?;
    // Kind 24200 is ephemeral. Subscribe once, with no history reconstruction;
    // fresh frames arriving before EOSE are buffered by the server projection.
    send(&mut socket, json!(["REQ", "activity", {"kinds":[24200], "#p":[client.keys().public_key().to_hex()], "limit":0}]), Duration::from_secs(20)).await?;
    stream(
        &mut socket,
        client,
        &channel.to_string(),
        Duration::from_secs(20),
        emit,
    )
    .await
}

async fn stream(
    socket: &mut NostrWsConnection,
    client: &BuzzClient,
    channel: &str,
    idle: Duration,
    mut output: impl FnMut(&Value) -> Result<(), CliError>,
) -> Result<(), CliError> {
    let mut initial = Some(tokio::time::Instant::now() + idle);
    let mut probe = None;
    loop {
        // Notices and protocol pings cannot extend verification deadlines.
        let absolute = initial.into_iter().chain(probe).min();
        let deadline = absolute.unwrap_or_else(|| tokio::time::Instant::now() + idle);
        if absolute.is_some_and(|at| tokio::time::Instant::now() >= at) {
            return Err(CliError::Other(
                "activity verification deadline expired".into(),
            ));
        }
        let received = match tokio::time::timeout_at(deadline, socket.next_event(idle)).await {
            Ok(result) => result,
            Err(_) if absolute.is_some() => {
                return Err(CliError::Other(
                    "activity verification deadline expired".into(),
                ))
            }
            Err(_) => Err(WsClientError::Timeout),
        };
        if absolute.is_some_and(|at| tokio::time::Instant::now() >= at) {
            return Err(CliError::Other(
                "activity verification deadline expired".into(),
            ));
        }
        match received {
            Ok(RelayMessage::Event {
                subscription_id,
                event,
            }) if subscription_id == "activity" => {
                for frame in decode(client, &event, channel) {
                    output(&frame)?;
                }
            }
            Ok(RelayMessage::Eose { subscription_id }) if subscription_id == "activity" => {
                initial = None;
                output(&json!({"type":"ready"}))?
            }
            Ok(RelayMessage::Eose { subscription_id }) if subscription_id == "activity-health" => {
                probe = None;
                send(socket, json!(["CLOSE", "activity-health"]), idle).await?;
            }
            Err(WsClientError::Timeout) if probe.is_none() => {
                // A read-only zero-history probe verifies an idle socket without
                // treating quiet agents as transport failures or spending retries.
                probe = Some(tokio::time::Instant::now() + idle);
                send(socket, json!(["REQ", "activity-health", {"kinds":[24200], "#p":[client.keys().public_key().to_hex()], "limit":0}]), idle).await?;
            }
            Ok(RelayMessage::Closed {
                subscription_id, ..
            }) if subscription_id == "activity-health" && probe.is_none() => {}
            Ok(RelayMessage::Closed { .. } | RelayMessage::Auth { .. }) => {
                return Err(CliError::Other(
                    "activity subscription is no longer verified".into(),
                ))
            }
            Err(error) => {
                return Err(CliError::Other(format!(
                    "activity subscription lost: {error}"
                )))
            }
            _ => {}
        }
    }
}

async fn send(
    socket: &mut NostrWsConnection,
    value: Value,
    budget: Duration,
) -> Result<(), CliError> {
    tokio::time::timeout(budget, socket.send_raw(&value))
        .await
        .map_err(|_| CliError::Other("activity write deadline expired".into()))?
        .map_err(|error| CliError::Other(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_core::observer::encrypt_observer_payload;
    use nostr::Keys;

    #[tokio::test]
    async fn only_addressed_signed_agent_frames_in_the_channel_leave_transport() {
        let sender = Keys::generate();
        let reader = Keys::generate();
        let stranger = Keys::generate();
        let client =
            BuzzClient::new("http://localhost".into(), reader.clone(), None, None).unwrap();
        let payload = json!({"kind":"batch","payload":{"events":[
            {"kind":"turn_started","channelId":"ours"},
            {"kind":"turn_started","channelId":"theirs"},
            {"kind":"turn_started"}
        ]}});
        let content = encrypt_observer_payload(&sender, &reader.public_key(), &payload).unwrap();
        let event = buzz_sdk::build_agent_observer_frame(
            &reader.public_key().to_hex(),
            &sender.public_key().to_hex(),
            OBSERVER_FRAME_TELEMETRY,
            &content,
        )
        .unwrap()
        .sign_with_keys(&sender)
        .unwrap();
        let decoded = decode(&client, &event, "ours");
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0]["event"]["channelId"], "ours");
        let foreign =
            BuzzClient::new("http://localhost".into(), stranger.clone(), None, None).unwrap();
        assert!(decode(&foreign, &event, "ours").is_empty());
        let forged_agent = buzz_sdk::build_agent_observer_frame(
            &reader.public_key().to_hex(),
            &stranger.public_key().to_hex(),
            OBSERVER_FRAME_TELEMETRY,
            &content,
        )
        .unwrap()
        .sign_with_keys(&sender)
        .unwrap();
        assert!(decode(&client, &forged_agent, "ours").is_empty());
        let mut forged_content = event;
        forged_content.content.push('x');
        assert!(decode(&client, &forged_content, "ours").is_empty());
    }

    #[tokio::test]
    async fn idle_probe_keeps_subscription_alive_for_a_later_turn() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::{accept_async, tungstenite::Message};
        let reader = Keys::generate();
        let sender = Keys::generate();
        let client =
            BuzzClient::new("http://localhost".into(), reader.clone(), None, None).unwrap();
        let content = encrypt_observer_payload(
            &sender,
            &reader.public_key(),
            &json!({"kind":"turn_started","channelId":"ours"}),
        )
        .unwrap();
        let event = buzz_sdk::build_agent_observer_frame(
            &reader.public_key().to_hex(),
            &sender.public_key().to_hex(),
            OBSERVER_FRAME_TELEMETRY,
            &content,
        )
        .unwrap()
        .sign_with_keys(&sender)
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(tcp).await.unwrap();
            ws.send(Message::Text(
                json!(["EOSE", "activity"]).to_string().into(),
            ))
            .await
            .unwrap();
            let request = ws.next().await.unwrap().unwrap();
            let value: Value = serde_json::from_str(request.to_text().unwrap()).unwrap();
            assert_eq!(value[0], "REQ");
            assert_eq!(value[1], "activity-health");
            assert_eq!(value[2]["limit"], 0);
            ws.send(Message::Text(
                json!(["EOSE", "activity-health"]).to_string().into(),
            ))
            .await
            .unwrap();
            let close = ws.next().await.unwrap().unwrap();
            let close: Value = serde_json::from_str(close.to_text().unwrap()).unwrap();
            assert_eq!(close, json!(["CLOSE", "activity-health"]));
            // Buzz acknowledges a deliberate CLOSE with CLOSED. That is not
            // a failure of the still-live activity subscription.
            ws.send(Message::Text(
                json!(["CLOSED", "activity-health", "closed"])
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!(["EVENT", "activity", event]).to_string().into(),
            ))
            .await
            .unwrap();
        });
        let mut socket = NostrWsConnection::connect(&format!("ws://{address}"))
            .await
            .unwrap();
        let mut frames = Vec::new();
        let _ = stream(
            &mut socket,
            &client,
            "ours",
            Duration::from_millis(50),
            |frame| {
                if frame["type"] != "frame" {
                    return Ok(());
                }
                frames.push(frame.clone());
                Err(CliError::Other("test consumer finished".into()))
            },
        )
        .await;
        server.await.unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["event"]["kind"], "turn_started");
    }

    #[tokio::test]
    async fn notices_cannot_extend_initial_or_health_verification_deadlines() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::{accept_async, tungstenite::Message};
        for health in [false, true] {
            let client =
                BuzzClient::new("http://localhost".into(), Keys::generate(), None, None).unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut ws = accept_async(tcp).await.unwrap();
                if health {
                    ws.send(Message::Text(
                        json!(["EOSE", "activity"]).to_string().into(),
                    ))
                    .await
                    .unwrap();
                    let request = ws.next().await.unwrap().unwrap();
                    let request: Value = serde_json::from_str(request.to_text().unwrap()).unwrap();
                    assert_eq!(request[1], "activity-health");
                }
                for _ in 0..100 {
                    if ws
                        .send(Message::Text(
                            json!(["NOTICE", "still here"]).to_string().into(),
                        ))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            });
            let mut socket = NostrWsConnection::connect(&format!("ws://{address}"))
                .await
                .unwrap();
            let started = std::time::Instant::now();
            let result = stream(
                &mut socket,
                &client,
                "ours",
                Duration::from_millis(50),
                |_| Ok(()),
            )
            .await;
            assert!(result.is_err());
            assert!(started.elapsed() < Duration::from_millis(250));
            drop(socket);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_ready_late_eose_cannot_clear_an_expired_deadline() {
        use futures_util::SinkExt;
        use tokio_tungstenite::{accept_async, tungstenite::Message};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (sent, received) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(tcp).await.unwrap();
            ws.send(Message::Text(
                json!(["EOSE", "activity"]).to_string().into(),
            ))
            .await
            .unwrap();
            sent.send(()).unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        });
        let mut socket = NostrWsConnection::connect(&format!("ws://{address}"))
            .await
            .unwrap();
        received.await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        let client =
            BuzzClient::new("http://localhost".into(), Keys::generate(), None, None).unwrap();
        let mut output = Vec::new();
        let result = stream(&mut socket, &client, "ours", Duration::ZERO, |frame| {
            output.push(frame.clone());
            Ok(())
        })
        .await;
        assert!(result.is_err());
        assert!(output.is_empty(), "late EOSE must not emit ready");
        server.await.unwrap();
    }
}
