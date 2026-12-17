//! Controller-side grant issuance + encrypted kind-24210 `Op::JobBind` client.
//!
//! Persists the signed grant durably in [`GrantStore`] before sending an
//! encrypted `Op::JobBind` request to the sandbox manager, then waits for
//! terminal `Status::Done` with `ok == true` before returning success.

use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use buzz_sdk::job_events::issuance;
use buzz_session_control::{build_request, open_reply, Op, Request as Envelope, Status, KIND};
use buzz_ws_client::{NostrWsConnection, RelayMessage, WsClientError};
use nostr::{Keys, PublicKey, Timestamp};
use serde_json::json;
use uuid::Uuid;

use crate::relay::RelayConfig;
use crate::store::GrantStore;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const READ_STEP_TIMEOUT: Duration = Duration::from_secs(5);
const SUBSCRIPTION_ID: &str = "job-bind";

/// Parameters for [`bind_job`].
#[derive(Debug, Clone)]
pub struct BindConfig {
    pub relay: RelayConfig,
    pub manager: PublicKey,
    pub lifetime_secs: u64,
    pub isolated: bool,
    pub timeout: Duration,
}

/// Durable confirmation returned once the grant is stored and the sandbox
/// manager has acknowledged `Op::JobBind` with `ok == true`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindResult {
    pub slot: String,
    pub issued_at: u64,
    pub expires_at: u64,
}

/// Issue (or idempotently recover) a durable job grant in `store`, send an
/// encrypted `Op::JobBind` request to `config.manager`, and wait until the
/// manager confirms `Status::Done` with `ok == true`.
pub async fn bind_job(
    controller_keys: &Keys,
    store: &GrantStore,
    binding: &issuance::Binding,
    config: &BindConfig,
) -> Result<BindResult> {
    let controller_pk = controller_keys.public_key();
    ensure!(
        config.manager != controller_pk
            && config.manager != binding.producer
            && config.manager != binding.chat_owner,
        "manager pubkey must be distinct from controller, producer, and chat owner"
    );

    let now = Timestamp::now().as_secs();
    let store_clone = store.clone();
    let keys_clone = controller_keys.clone();
    let binding_clone = binding.clone();
    let lifetime_secs = config.lifetime_secs;
    let (slot, issued) = tokio::task::spawn_blocking(move || {
        store_clone.issue(&keys_clone, &binding_clone, now, lifetime_secs)
    })
    .await
    .context("joining durable job grant issuance task")?
    .context("issuing durable job grant")?;
    let grant_tag = issued
        .grant
        .to_tag()
        .context("encoding signed scope grant tag")?
        .to_vec();

    let mut conn = connect_authenticated(controller_keys, &config.relay).await?;
    let filter = json!({
        "kinds": [KIND],
        "#p": [controller_pk.to_hex()],
        "authors": [config.manager.to_hex()],
        "since": now.saturating_sub(buzz_session_control::MAX_CREATED_AT_SKEW_SECS + 5),
    });
    conn.send_raw(&json!(["REQ", SUBSCRIPTION_ID, filter]))
        .await
        .context("subscribing for jobbind reply")?;
    wait_for_eose(&mut conn, SUBSCRIPTION_ID, CONNECT_TIMEOUT).await?;

    let request_id = Uuid::new_v4().to_string();
    let payload = json!({
        "agent": issued.binding.producer.to_hex(),
        "channel_id": issued.binding.channel_id,
        "thread_root": issued.binding.thread_root.to_hex(),
        "relay_url": issued.binding.relay,
        "scope": issued.binding.scope,
        "grant_tag": grant_tag,
        "isolated": config.isolated,
    });
    let envelope = Envelope::new(Op::JobBind, request_id.clone(), payload);
    let request_event = build_request(
        controller_keys,
        &config.manager,
        None,
        &envelope,
        Timestamp::now(),
    )
    .context("encrypting Op::JobBind request")?;
    let request_event_id = request_event.id;
    let ok = conn
        .send_event(request_event)
        .await
        .context("sending Op::JobBind event to relay")?;
    ensure!(
        ok.accepted,
        "relay refused Op::JobBind event: {}",
        ok.message
    );

    let deadline = Instant::now()
        + config
            .timeout
            .clamp(Duration::from_secs(5), Duration::from_secs(300));
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            let _ = conn.send_raw(&json!(["CLOSE", SUBSCRIPTION_ID])).await;
            bail!("timed out waiting for sandbox manager jobbind reply");
        };
        let step = remaining.min(READ_STEP_TIMEOUT);
        let msg = match conn.next_event(step).await {
            Ok(msg) => msg,
            Err(WsClientError::Timeout) => continue,
            Err(WsClientError::ConnectionClosed) => {
                bail!("relay closed connection while waiting for sandbox manager jobbind reply");
            }
            Err(err) => return Err(err).context("reading jobbind reply from relay"),
        };
        match msg {
            RelayMessage::Event {
                subscription_id,
                event,
            } if subscription_id == SUBSCRIPTION_ID => {
                let Ok(reply) =
                    open_reply(&event, controller_keys, &config.manager, &request_event_id)
                else {
                    continue;
                };
                if reply.request_id != request_id {
                    continue;
                }
                match reply.status {
                    Status::Accepted | Status::Progress => continue,
                    Status::Done => {
                        let _ = conn.send_raw(&json!(["CLOSE", SUBSCRIPTION_ID])).await;
                        let response = reply.response.unwrap_or(serde_json::Value::Null);
                        if response.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
                            return Ok(BindResult {
                                slot,
                                issued_at: issued.issued_at,
                                expires_at: issued.grant.expires_at,
                            });
                        }
                        let code = response
                            .get("code")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("refused");
                        let detail = response
                            .get("error")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("sandbox manager refused jobbind");
                        bail!("sandbox manager refused jobbind ({code}): {detail}");
                    }
                }
            }
            RelayMessage::Closed {
                subscription_id,
                message,
            } if subscription_id == SUBSCRIPTION_ID => {
                bail!("relay closed jobbind subscription: {message}");
            }
            _ => {}
        }
    }
}

async fn connect_authenticated(
    controller_keys: &Keys,
    relay: &RelayConfig,
) -> Result<NostrWsConnection> {
    let connect_fut = async {
        match &relay.relay_addr {
            Some(addr) => {
                let mut c = NostrWsConnection::connect_to_addr(&relay.relay_url, addr)
                    .await
                    .context("connecting to relay addr")?;
                c.authenticate(controller_keys, None)
                    .await
                    .context("NIP-42 authentication")?;
                Ok::<_, anyhow::Error>(c)
            }
            None => {
                NostrWsConnection::connect_authenticated(&relay.relay_url, controller_keys, None)
                    .await
                    .context("connecting and authenticating to relay")
            }
        }
    };
    tokio::time::timeout(CONNECT_TIMEOUT, connect_fut)
        .await
        .context("relay connect/auth timed out")?
}

async fn wait_for_eose(
    conn: &mut NostrWsConnection,
    sub_id: &str,
    timeout: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            bail!("timed out waiting for EOSE on {sub_id}");
        };
        match conn.next_event(remaining.min(READ_STEP_TIMEOUT)).await {
            Ok(RelayMessage::Eose { subscription_id }) if subscription_id == sub_id => {
                return Ok(())
            }
            Ok(RelayMessage::Closed {
                subscription_id,
                message,
            }) if subscription_id == sub_id => {
                bail!("relay closed subscription before EOSE: {message}");
            }
            Ok(_) => {}
            Err(WsClientError::Timeout) => {}
            Err(WsClientError::ConnectionClosed) => bail!("relay closed connection before EOSE"),
            Err(err) => return Err(err).context("waiting for EOSE"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use buzz_sdk::job_events::ScopeIds;
    use buzz_session_control::{build_reply, open_request, Reply};
    use futures_util::{SinkExt, StreamExt};
    use nostr::{Event, EventId};
    use tokio::net::TcpListener;
    use tokio_tungstenite::{accept_async, tungstenite::Message as WsMessage};

    fn sample_binding(producer: &Keys, chat_owner: &Keys, relay: &str) -> issuance::Binding {
        issuance::Binding {
            producer: producer.public_key(),
            chat_owner: chat_owner.public_key(),
            relay: relay.to_owned(),
            namespace: "agent-ns-dev".to_owned(),
            channel_id: Uuid::new_v4(),
            thread_root: EventId::from_byte_array([0xcd; 32]),
            repository: "acme/widgets".to_owned(),
            attempt_number: 1,
            scope: ScopeIds {
                kitchen: "k-1".to_owned(),
                run: "run-1".to_owned(),
                session: "sess-1".to_owned(),
                attempt: "1".to_owned(),
                project: "acme-widgets".to_owned(),
            },
        }
    }

    async fn spawn_mock_manager_relay(
        manager_keys: Keys,
        reply_payload: serde_json::Value,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            ws.send(WsMessage::Text(
                json!(["AUTH", "challenge-job-bind"]).to_string().into(),
            ))
            .await
            .unwrap();
            let mut sub_id = String::new();
            while let Some(Ok(frame)) = ws.next().await {
                let WsMessage::Text(text) = frame else {
                    continue;
                };
                let parsed: Vec<serde_json::Value> = serde_json::from_str(&text).unwrap();
                match parsed.first().and_then(|v| v.as_str()) {
                    Some("AUTH") => {
                        let ev: Event = serde_json::from_value(parsed[1].clone()).unwrap();
                        ws.send(WsMessage::Text(
                            json!(["OK", ev.id.to_hex(), true, ""]).to_string().into(),
                        ))
                        .await
                        .unwrap();
                    }
                    Some("REQ") => {
                        sub_id = parsed[1].as_str().unwrap().to_owned();
                        ws.send(WsMessage::Text(json!(["EOSE", sub_id]).to_string().into()))
                            .await
                            .unwrap();
                    }
                    Some("EVENT") => {
                        let ev: Event = serde_json::from_value(parsed[1].clone()).unwrap();
                        ws.send(WsMessage::Text(
                            json!(["OK", ev.id.to_hex(), true, ""]).to_string().into(),
                        ))
                        .await
                        .unwrap();
                        let opened = open_request(&ev, &manager_keys).unwrap();
                        assert_eq!(opened.request.op, Op::JobBind);
                        assert!(opened.auth_tag.is_none());

                        let accepted = build_reply(
                            &manager_keys,
                            &opened.signer,
                            &opened.event_id,
                            &Reply::accepted(opened.request.request_id.clone()),
                            Timestamp::now(),
                        )
                        .unwrap();
                        ws.send(WsMessage::Text(
                            json!(["EVENT", sub_id, accepted]).to_string().into(),
                        ))
                        .await
                        .unwrap();

                        let done = build_reply(
                            &manager_keys,
                            &opened.signer,
                            &opened.event_id,
                            &Reply::done(opened.request.request_id, reply_payload.clone()),
                            Timestamp::now(),
                        )
                        .unwrap();
                        ws.send(WsMessage::Text(
                            json!(["EVENT", sub_id, done]).to_string().into(),
                        ))
                        .await
                        .unwrap();
                    }
                    Some("CLOSE") => break,
                    _ => {}
                }
            }
        });
        (format!("ws://{addr}"), handle)
    }

    #[tokio::test]
    async fn bind_job_issues_grant_sends_jobbind_and_handles_done_and_refusal() {
        let controller = Keys::generate();
        let manager = Keys::generate();
        let producer = Keys::generate();
        let chat_owner = Keys::generate();

        // 1. Happy path: persists grant + receives Accepted then Done{ok:true}.
        let tmp = tempfile::tempdir().unwrap();
        let store = GrantStore::open_or_create(tmp.path().join("grants")).unwrap();
        let (relay_url, server) =
            spawn_mock_manager_relay(manager.clone(), json!({"ok": true, "claim": "job-abc"}))
                .await;
        let binding = sample_binding(&producer, &chat_owner, &relay_url);
        let res = bind_job(
            &controller,
            &store,
            &binding,
            &BindConfig {
                relay: RelayConfig {
                    relay_url: relay_url.clone(),
                    relay_addr: None,
                },
                manager: manager.public_key(),
                lifetime_secs: 3600,
                isolated: true,
                timeout: Duration::from_secs(10),
            },
        )
        .await
        .unwrap();
        assert!(!res.slot.is_empty());
        assert!(res.expires_at > res.issued_at);
        // Verify grant was durably persisted and recovers cleanly.
        let recovered = store
            .recover_for_scope(
                controller.public_key(),
                producer.public_key(),
                &binding.scope,
                res.issued_at,
            )
            .unwrap();
        assert_eq!(recovered.binding.repository, "acme/widgets");
        server.await.unwrap();

        // 2. Refusal path: Done{ok:false} fails closed.
        let (relay_url2, server2) = spawn_mock_manager_relay(
            manager.clone(),
            json!({"ok": false, "code": "job_bind_conflict", "error": "thread already bound"}),
        )
        .await;
        let mut binding2 = sample_binding(&producer, &chat_owner, &relay_url2);
        binding2.attempt_number = 2;
        binding2.scope.attempt = "2".to_owned();
        let err = bind_job(
            &controller,
            &store,
            &binding2,
            &BindConfig {
                relay: RelayConfig {
                    relay_url: relay_url2,
                    relay_addr: None,
                },
                manager: manager.public_key(),
                lifetime_secs: 3600,
                isolated: true,
                timeout: Duration::from_secs(10),
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("job_bind_conflict"));
        server2.await.unwrap();
    }
}
