//! The pending sharing choice is written only with `sharing-choice`, and
//! only as `private`.
use super::*;
use axum::{
    extract::State,
    routing::{get, post},
    Json, Router,
};
use nostr::{Event, Keys};
use std::sync::{Arc, Mutex};

type Writes = Arc<Mutex<Vec<Event>>>;

async fn relay(features: Vec<&'static str>) -> (String, Writes, tokio::task::JoinHandle<()>) {
    let writes: Writes = Arc::default();
    let app = Router::new()
        .route(
            "/",
            get(move || async move { Json(json!({"supported_extensions": features})) }),
        )
        .route("/query", post(|| async { Json(json!([])) }))
        .route(
            "/events",
            post(
                |State(writes): State<Writes>, Json(event): Json<Event>| async move {
                    let id = event.id;
                    writes.lock().unwrap().push(event);
                    Json(json!({"event_id": id, "accepted": true, "message": ""}))
                },
            ),
        )
        .with_state(writes.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, writes, server)
}

fn gateway(url: String) -> (BuzzClient, PublicKey) {
    let (owner, gateway) = (Keys::generate(), Keys::generate());
    let auth = buzz_sdk::nip_oa::compute_auth_tag(&owner, &gateway.public_key(), "").unwrap();
    let tag = buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap();
    (
        BuzzClient::new(url, gateway, Some(tag), None).unwrap(),
        owner.public_key(),
    )
}

fn args() -> ChooseArgs {
    ChooseArgs {
        channel: Uuid::new_v4(),
        agent: Keys::generate().public_key(),
    }
}

#[tokio::test]
async fn nothing_is_written_without_sharing_choice() {
    for features in [vec![], vec!["grant-v2", "grant-create-only"]] {
        let (url, writes, server) = relay(features).await;
        let (client, _) = gateway(url);
        let report = choose_private(&client, args()).await.unwrap();
        assert_eq!(report["ok"], false);
        assert_eq!(report["reason"], "feature_unavailable");
        assert!(report["detail"]
            .as_str()
            .unwrap()
            .contains("Share in Ghost Kitchen Setup"));
        assert!(writes.lock().unwrap().is_empty());
        server.abort();
    }
}

#[tokio::test]
async fn a_choice_is_private_only_and_names_the_owner() {
    let (url, writes, server) = relay(vec!["sharing-choice"]).await;
    let (client, owner) = gateway(url);
    let args = args();
    let (channel, agent) = (args.channel, args.agent);
    let report = choose_private(&client, args).await.unwrap();
    assert_eq!(report["ok"], true);
    assert_eq!(report["against"], "none");
    let writes = writes.lock().unwrap();
    let [event] = writes.as_slice() else { panic!() };
    assert_eq!(event.kind.as_u16(), 30183);
    assert_eq!(event.pubkey, client.keys().public_key());
    let body: Value = serde_json::from_str(&event.content).unwrap();
    assert_eq!(
        body,
        json!({"version": 1, "agent": agent, "channel": channel, "owner": owner,
               "choice": "private", "against": "none"})
    );
    assert_eq!(
        event.tags.identifier(),
        Some(format!("{agent}:{channel}").as_str())
    );
    server.abort();
}

#[tokio::test]
async fn an_owner_key_cannot_write_a_pending_choice() {
    let (url, writes, server) = relay(vec!["sharing-choice"]).await;
    let client = BuzzClient::new(url, Keys::generate(), None, None).unwrap();
    assert!(matches!(
        choose_private(&client, args()).await,
        Err(CliError::Auth(_))
    ));
    assert!(writes.lock().unwrap().is_empty());
    server.abort();
}
