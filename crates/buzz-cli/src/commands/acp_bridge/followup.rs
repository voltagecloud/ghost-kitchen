//! Continue an owner's one-agent conversation after opening it in thread view.
//! No cached "last speaker": a teammate may have joined while Paseo was away.
use super::*;
use nostr::{EventBuilder, PublicKey, Tag};

fn participant(scope: &Scope, root: &str, events: &[Event]) -> Option<PublicKey> {
    let mine = |key| key == scope.owner || key == scope.signer.public_key();
    let first = events.iter().find(|event| event.id.to_hex() == root)?;
    if !mine(first.pubkey) {
        return None;
    }
    let recipients = mentioned(scope, first);
    let [agent] = recipients.as_slice() else {
        return None;
    };
    let agent = *agent;
    let mut replied = false;
    for event in events {
        if event.pubkey == agent {
            replied |= !thread_items::is_tagged(event);
        } else if !mine(event.pubkey) {
            return None;
        }
        // Even a silent third party makes a conversation ambiguous.
        if mentioned(scope, event).iter().any(|key| *key != agent) {
            return None;
        }
    }
    replied.then_some(agent)
}

async fn target<R: BridgeRelay>(
    relay: &R,
    scope: &Scope,
    cache: &workspaces::Cache,
    channel: uuid::Uuid,
    root: &str,
) -> Result<Option<PublicKey>, CliError> {
    let (events, actual) = history::load_events(relay, scope, cache, root).await?;
    let Some(agent) = participant(scope, root, &events).filter(|_| actual == channel) else {
        return Ok(None);
    };
    let profiles = relay
        .query(json!({"kinds":[0], "authors":[agent.to_hex()], "limit":1, "consistency":"strong"}))
        .await?;
    let [profile] = profiles.as_slice() else {
        return Ok(None);
    };
    if profile.pubkey != agent
        || profile.kind.as_u16() != 0
        || profile.verify().is_err()
        || thread_items::agent_owner(profile) != Some(scope.owner)
    {
        return Ok(None);
    }
    let mut direct = scope.clone();
    direct.agent = Some(agent);
    workspaces::require_members(relay, &direct, channel, "Follow-up").await?;
    Ok(Some(agent))
}

pub(super) fn unaddressed(event: &Event) -> bool {
    !event.tags.iter().any(|tag| tag.as_slice()[0] == "p")
}

pub(super) async fn prepare<R: BridgeRelay>(
    relay: &R,
    scope: &Scope,
    cache: &workspaces::Cache,
    channel: uuid::Uuid,
    prompt: Prompt,
    root: Option<String>,
) -> Result<(Event, Vec<PublicKey>), CliError> {
    let event = relay.prepare_content(channel, prompt, root.clone()).await?;
    let Some(root) = root.filter(|_| scope.agent.is_none() && unaddressed(&event)) else {
        return Ok((event, vec![]));
    };
    // If the signed thread or current membership cannot be established,
    // keep ordinary posting semantics. The composer explains how to address it.
    let agent = match tokio::time::timeout(
        Duration::from_secs(5),
        target(relay, scope, cache, channel, &root),
    )
    .await
    {
        Ok(Ok(Some(agent))) => agent,
        Ok(Ok(None)) => return Ok((event, vec![])),
        _ => {
            eprintln!("acp-bridge: could not confirm a direct follow-up, posting without an implicit mention");
            return Ok((event, vec![]));
        }
    };
    let event = EventBuilder::new(event.kind, event.content)
        .tags(event.tags.to_vec())
        .tag(Tag::public_key(agent))
        .custom_created_at(event.created_at)
        .sign_with_keys(&scope.signer)
        .map_err(|e| CliError::Other(e.to_string()))?;
    Ok((event, vec![agent]))
}
