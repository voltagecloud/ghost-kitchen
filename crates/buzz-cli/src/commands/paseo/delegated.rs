//! What this gateway key may do for its owner, and the gateway-signed
//! requests it sends (`docs/hosted-channel-management.md`). The relay decides
//! every request against the owner's live grant at commit; these reads only
//! choose which actions the hosted daemon offers.
use buzz_core::kind::KIND_PASEO_DELEGATED_CHANNEL_ACTION;
use buzz_sdk::gateway::{Live, Permissions};
use nostr::{Event, EventBuilder, PublicKey, Tag, Timestamp};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::{client::BuzzClient, error::CliError};

/// Tag naming the owner on the records a delegated create signs.
pub(super) const OWNER_TAG: &str = "buzz-owner";

/// The owner's live grant to `gateway`, if any.
pub(super) async fn live_grant(
    client: &BuzzClient,
    owner: PublicKey,
    gateway: PublicKey,
) -> Result<Option<Live>, CliError> {
    let grants = buzz_sdk::gateway::lookup(
        |mut filter| async move {
            filter["consistency"] = json!("strong");
            let raw = client.query(&filter).await?;
            serde_json::from_str::<Vec<Event>>(&raw)
                .map_err(|e| CliError::Other(format!("invalid gateway response: {e}")))
        },
        owner,
        &[owner],
        Timestamp::now().as_secs(),
    )
    .await?;
    Ok(grants.into_iter().find(|grant| grant.gateway() == gateway))
}

/// The permissions the owner's live grant gives this key; none without one.
pub(super) async fn permissions(
    client: &BuzzClient,
    owner: PublicKey,
) -> Result<Permissions, CliError> {
    Ok(live_grant(client, owner, client.keys().public_key())
        .await?
        .map_or(Permissions::NONE, |grant| grant.permissions()))
}

/// `{"active", "permissions", "expires_at"}` for `buzz paseo delegation`.
pub(super) async fn status(client: &BuzzClient, owner: PublicKey) -> Result<(), CliError> {
    let grant = live_grant(client, owner, client.keys().public_key()).await?;
    let permissions: Vec<&str> = grant
        .iter()
        .flat_map(|grant| grant.permissions().iter())
        .map(|permission| permission.as_str())
        .collect();
    println!(
        "{}",
        json!({
            "active": grant.is_some(),
            "permissions": permissions,
            "expires_at": grant.map(|grant| grant.expires_at()),
        })
    );
    Ok(())
}

/// The one membership change a request asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Change {
    Add,
    Remove,
    Promote,
    Demote,
}

impl Change {
    fn as_str(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Remove => "remove",
            Self::Promote => "promote",
            Self::Demote => "demote",
        }
    }
}

/// Sign and send one membership request for `owner`.
pub(super) async fn send_member_change(
    client: &BuzzClient,
    owner: PublicKey,
    channel: Uuid,
    person: PublicKey,
    change: Change,
) -> Result<(), CliError> {
    // A fresh nonce keeps add, remove, add within one second three events;
    // the relay treats a repeated event ID as a replay of the first.
    let tags = [
        ["h".to_owned(), channel.to_string()],
        ["nonce".to_owned(), Uuid::new_v4().to_string()],
    ]
    .into_iter()
    .map(Tag::parse)
    .collect::<Result<Vec<_>, _>>()
    .map_err(|error| CliError::Other(error.to_string()))?;
    let request = EventBuilder::new(
        nostr::Kind::Custom(KIND_PASEO_DELEGATED_CHANNEL_ACTION as u16),
        json!({"owner": owner, "action": {"member": {
            "channel": channel, "pubkey": person, "change": change.as_str(),
        }}})
        .to_string(),
    )
    .tags(tags);
    let response = client.submit_event(client.sign_event(request)?).await?;
    super::super::parse_write_response(&response, "channel membership changed concurrently; retry")
        .map(|_| ())
}

/// `{"agents":[{pubkey,name}],"excluded":[…],"warnings":[…]}` for
/// `buzz paseo workspace owner-agents`: the agents a hosted create may
/// select. The same inventory as Agents in channels: keys the owner lists
/// (kind:30177) whose newest kind:0 attests the owner, minus archived ones.
/// The relay still decides each agent at commit.
pub(super) async fn owner_agents(client: &BuzzClient, owner: PublicKey) -> Result<Value, CliError> {
    let mut excluded = Vec::new();
    let mut warnings = Vec::new();
    let owned =
        super::channel_agents::owned(client, owner, Timestamp::now().as_secs(), &mut excluded)
            .await?;
    let archived = match crate::commands::agents::fetch_archived_snapshot(client).await {
        Ok(archived) => archived,
        Err(_) => {
            warnings.push(
                "the relay's list of archived agents could not be read, so an archived agent may be listed; it will not join".to_owned(),
            );
            Vec::new()
        }
    };
    let mut agents = Vec::new();
    for agent in owned.agents {
        if archived.contains(&agent.pubkey.to_hex()) {
            excluded.push(json!({"pubkey": agent.pubkey, "reason": "archived"}));
        } else {
            agents.push(json!({"pubkey": agent.pubkey, "name": agent.name}));
        }
    }
    Ok(json!({"agents": agents, "excluded": excluded, "warnings": warnings}))
}

/// Split `selected` into the agents the channel's current relay-signed
/// roster lists and the ones it does not. `None` when the roster cannot be
/// read: unknown, never "not joined".
pub(super) async fn joined(
    client: &BuzzClient,
    channel: Uuid,
    selected: &[PublicKey],
) -> Option<(Vec<PublicKey>, Vec<PublicKey>)> {
    if selected.is_empty() {
        return Some((Vec::new(), Vec::new()));
    }
    // The write already committed: a slow read only makes the report unknown,
    // and never outlasts the caller's budget for the whole command.
    tokio::time::timeout(ROSTER_READ_BUDGET, read_joined(client, channel, selected))
        .await
        .ok()
        .flatten()
}

/// How long the read-back after a committed write may take.
const ROSTER_READ_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

async fn read_joined(
    client: &BuzzClient,
    channel: Uuid,
    selected: &[PublicKey],
) -> Option<(Vec<PublicKey>, Vec<PublicKey>)> {
    let members = read_members(client, channel).await?;
    Some(
        selected
            .iter()
            .partition(|agent| members.iter().any(|(key, _)| key == *agent)),
    )
}

pub(super) async fn read_members(
    client: &BuzzClient,
    channel: Uuid,
) -> Option<super::channel_members::Members> {
    let relay = super::workspace_membership::relay_key(client).await.ok()?;
    let raw = client
        .query(
            &json!({"consistency": "strong", "kinds": [39002], "authors": [relay],
            "#d": [channel.to_string()], "limit": 1}),
        )
        .await
        .ok()?;
    let rosters: Vec<Event> = serde_json::from_str(&raw).ok()?;
    let [roster] = rosters.as_slice() else {
        return None;
    };
    if roster.pubkey != relay
        || roster.kind.as_u16() != 39002
        || roster.tags.identifier() != Some(channel.to_string().as_str())
        || roster.verify().is_err()
    {
        return None;
    }
    super::channel_members::roster_members(roster)
}
