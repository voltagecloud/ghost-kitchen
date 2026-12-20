//! Minimal E2E helper: publishes an owner-signed kind:30177 remote agent listing
//! (runtime = "voltage.remote-workspace/sandbox") with a persona name so
//! mention-launch and `buzz-swarm` `personas()` resolve personas by name.
//!
//! Usage: e2e-publish-listing <relay_wss_url> <owner_secret_hex> <agent_pubkey_hex> [persona_name]

use buzz_ws_client::NostrWsConnection;
use nostr::{EventBuilder, Keys, Kind, Tag};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 4 && args.len() != 5 {
        eprintln!(
            "Usage: {} <relay_wss_url> <owner_secret_hex> <agent_pubkey_hex> [persona_name]",
            args[0]
        );
        std::process::exit(2);
    }
    let relay_url = &args[1];
    let owner_keys = Keys::parse(&args[2])?;
    let agent_hex = &args[3];
    let name = args.get(4).map(String::as_str).unwrap_or("K3d E2E Agent");

    let mut conn = NostrWsConnection::connect_to_addr(relay_url, "127.0.0.1:3000").await?;
    conn.authenticate(&owner_keys, None).await?;
    let event = EventBuilder::new(
        Kind::Custom(30177),
        serde_json::json!({"name": name}).to_string(),
    )
    .tags([
        Tag::parse(["d", agent_hex])?,
        Tag::parse(["runtime", "voltage.remote-workspace/sandbox"])?,
    ])
    .sign_with_keys(&owner_keys)?;

    let ok = conn.send_event(event).await?;
    if !ok.accepted {
        return Err(format!("relay rejected kind:30177 listing: {}", ok.message).into());
    }
    println!(
        "published kind:30177 listing name={} event_id={}",
        name, ok.event_id
    );
    Ok(())
}
