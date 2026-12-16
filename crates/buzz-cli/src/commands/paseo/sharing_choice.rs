//! Pending sharing choices (kind 30183) written by a hosted Paseo gateway.
//!
//! A gateway has no sharing authority, so a choice can only restrict: the
//! choice is always `private`, and the personal host applies it with the
//! owner's key. It is written only while the relay advertises
//! `sharing-choice`; otherwise nothing is written and the caller shows
//! "Share in Ghost Kitchen Setup".
use buzz_core::kind::KIND_AGENT_CHANNEL_GRANT;
use buzz_sdk::sharing::Grant;
use nostr::{EventBuilder, Kind, PublicKey, Tag};
use serde_json::{json, Value};
use uuid::Uuid;

use super::channel_agents::{events, strong};
use crate::commands::grant_v2::Features;
use crate::{client::BuzzClient, commands::parse_write_response, error::CliError};

/// Kind 30183, sharing choice. Mirrors the relay's registry.
pub(super) const KIND_SHARING_CHOICE: u16 = 30183;

/// Wording for a relay that does not accept pending choices.
pub(super) const NEEDS_SHARING_CHOICE: &str =
    "this relay does not advertise sharing-choice; Share in Ghost Kitchen Setup";

#[derive(clap::Args)]
pub(crate) struct ChooseArgs {
    #[arg(long)]
    channel: Uuid,
    /// The owner's agent that stays private.
    #[arg(long)]
    agent: PublicKey,
}

/// Record that `agent` stays private in `channel`, for the owner's personal
/// host to apply. Returns the report to print.
pub(super) async fn choose_private(
    client: &BuzzClient,
    args: ChooseArgs,
) -> Result<Value, CliError> {
    let owner = client
        .auth_tag_owner_hex()
        .and_then(|hex| PublicKey::parse(&hex).ok())
        .ok_or_else(|| CliError::Auth("a pending choice needs a delegated gateway key".into()))?;
    let features = Features::fetch(client).await;
    if !features.sharing_choice {
        return Ok(json!({
            "ok": false, "written": false, "reason": "feature_unavailable",
            "detail": NEEDS_SHARING_CHOICE, "features": features.to_json(),
        }));
    }
    let (channel, agent) = (args.channel, args.agent);
    // `against` names the head the owner looked at, or `none` when there is
    // no head, so the personal host never overrides a head that changed.
    let heads = events(
        strong(
            client,
            json!({
                "kinds": [KIND_AGENT_CHANNEL_GRANT], "authors": [owner],
                "#h": [channel], "#d": [Grant::coordinate(agent, channel)],
            }),
        )
        .await?,
        "sharing grant",
    )?;
    let head = heads
        .iter()
        .filter(|head| head.pubkey == owner)
        .max_by_key(|head| (head.created_at, head.id));
    let against = head.map_or_else(|| "none".to_owned(), |head| head.id.to_hex());
    let content = json!({
        "version": 1, "agent": agent, "channel": channel, "owner": owner,
        "choice": "private", "against": against,
    })
    .to_string();
    let tags = [
        vec!["d".to_owned(), format!("{agent}:{channel}")],
        vec!["h".to_owned(), channel.to_string()],
        vec!["p".to_owned(), owner.to_hex()],
    ]
    .into_iter()
    .map(Tag::parse)
    .collect::<Result<Vec<_>, _>>()
    .map_err(|e| CliError::Other(e.to_string()))?;
    let builder = EventBuilder::new(Kind::Custom(KIND_SHARING_CHOICE), content).tags(tags);
    let response = client.submit_event(client.sign_event(builder)?).await?;
    parse_write_response(&response, "a sharing choice is already pending; rerun")?;
    Ok(json!({"ok": true, "written": true, "against": against}))
}

#[cfg(test)]
#[path = "sharing_choice_tests.rs"]
mod tests;
