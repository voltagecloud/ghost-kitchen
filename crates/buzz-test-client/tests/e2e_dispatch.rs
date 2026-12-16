//! A signed control event alone cannot stand in for authenticated transport.
use buzz_core::dispatch::{DispatchAction, DispatchRequest, DispatchScope};
use nostr::{EventId, Keys};
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires a local relay with real authentication"]
async fn dispatch_requires_transport_proof() {
    let addr: std::net::SocketAddr = std::env::var("TEST_DISPATCH_ADDR")
        .unwrap()
        .parse()
        .unwrap();
    assert!(addr.ip().is_loopback());
    let owner = Keys::generate();
    let request = DispatchRequest {
        scope: DispatchScope {
            owner_key: owner.public_key(),
            gateway: Keys::generate().public_key(),
            community: Uuid::new_v4(),
            destination: Uuid::new_v4(),
            channel: Uuid::new_v4(),
            owner: "operator".into(),
            repository: "example/demo".into(),
            target: "demo".into(),
        },
        action: DispatchAction::RevokeDispatch,
        delivery_id: None,
        nonce: Uuid::new_v4(),
        root: EventId::from_byte_array([1; 32]),
        handoff_id: EventId::from_byte_array([2; 32]),
    };
    let event = request.builder().unwrap().sign_with_keys(&owner).unwrap();
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(format!("http://{addr}/events"))
        .json(&event)
        .send()
        .await
        .unwrap();
    assert!(matches!(response.status().as_u16(), 401 | 403));
}
