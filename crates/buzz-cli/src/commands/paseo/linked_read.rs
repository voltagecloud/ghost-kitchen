//! One delegated-access decision for this gateway, requested before a linked read.
use nostr::PublicKey;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::{client::BuzzClient, error::CliError};

#[derive(clap::Args)]
pub(crate) struct LinkedReadArgs {
    #[arg(long)]
    pub(super) owner: PublicKey,
    #[arg(long)]
    pub(super) channel: Uuid,
    #[arg(long)]
    pub(super) request: Uuid,
}

/// The relay's whole answer. Parsed straight from the response text, so an
/// unknown or repeated field is refused instead of collapsing to one value.
#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct LinkedReadResponse {
    owner: PublicKey,
    gateway: PublicKey,
    channel: Uuid,
    request: Uuid,
    allowed: bool,
}

pub(super) async fn dispatch(args: LinkedReadArgs, client: &BuzzClient) -> Result<(), CliError> {
    let LinkedReadArgs {
        owner,
        channel,
        request,
    } = args;
    let body = json!({"owner": owner, "channel": channel, "request": request});
    let raw = client
        .post_json_authed("/channels/delegated-access", &body)
        .await?;
    let expected = LinkedReadResponse {
        owner,
        gateway: client.keys().public_key(),
        channel,
        request,
        allowed: true,
    };
    let unavailable = || CliError::Auth("linked read unavailable".into());
    // Serde also accepts positional arrays for structs.
    if !raw.trim_start().starts_with('{') {
        return Err(unavailable());
    }
    let response: LinkedReadResponse = serde_json::from_str(&raw).map_err(|_| unavailable())?;
    if response != expected {
        return Err(unavailable());
    }
    println!(
        "{}",
        serde_json::to_string(&response)
            .map_err(|error| CliError::Other(format!("linked read output failed: {error}")))?
    );
    Ok(())
}
