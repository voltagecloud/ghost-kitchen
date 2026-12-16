//! Private requests from the hosted gateway to its owner. A request carries
//! no signing authority. Only the owner-side setup flow can apply it.
use std::time::Duration;

use buzz_ws_client::{NostrWsConnection, RelayMessage};
use nostr::{
    nips::{nip44, nip59::UnwrappedGift},
    Event, EventBuilder, EventId, JsonUtil, Keys, Kind, PublicKey, Tag, Timestamp,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::workspace_membership::require_active_gateway;
use crate::{
    client::{to_ws_url, BuzzClient},
    error::CliError,
};

const TOPIC: &str = "buzz-paseo-workspace-request-v1";
const LIFETIME: u64 = 24 * 60 * 60;
const LIMIT: usize = 32;
const READ_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(clap::Subcommand)]
pub(crate) enum WorkspaceRequestCmd {
    /// Send a proposal with the hosted gateway key. The workspace name is read from stdin.
    Send {
        /// Owner who can decrypt and approve the proposal.
        #[arg(long)]
        owner: PublicKey,
        /// Propose only these agents of the owner (comma-separated hex keys).
        /// `--agents` with no value proposes none. Omitted, the owner's
        /// approval enrolls every eligible agent, as before.
        #[arg(long, value_delimiter = ',', num_args = 0..)]
        agents: Option<Vec<PublicKey>>,
    },
    /// Read proposals with the direct owner key.
    List {
        /// Currently admitted gateway from the owner's enrollment.
        #[arg(long)]
        gateway: PublicKey,
        /// Read this exact proposal, independently of the inbox window.
        #[arg(long)]
        id: Option<EventId>,
    },
    /// Confirm that the nominated gateway still has a live owner grant.
    Check {
        #[arg(long)]
        gateway: PublicKey,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    name: String,
    /// The agents the hosted form chose. Absent in requests from older
    /// hosted daemons; present (possibly empty) for an explicit choice.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_list"
    )]
    agents: Option<Vec<PublicKey>>,
}

/// A field that, when present, must be a list: `null` fails to parse.
fn present_list<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<PublicKey>>, D::Error> {
    Vec::deserialize(deserializer).map(Some)
}

/// Most agents one request may propose, as the relay accepts on approval.
const MAX_AGENTS: usize = 64;

fn valid_agents(agents: Option<&[PublicKey]>) -> bool {
    agents.is_none_or(|agents| {
        agents.len() <= MAX_AGENTS
            && agents
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len()
                == agents.len()
    })
}

fn valid_name(name: &str) -> bool {
    name.chars().count() <= 64
        && name.chars().any(|ch| ch.is_ascii_alphanumeric())
        && !name.chars().any(char::is_control)
}

fn unavailable() -> CliError {
    CliError::Other("Could not confirm workspace requests with the Buzz relay. Try again.".into())
}

async fn wrap(
    keys: &Keys,
    owner: &PublicKey,
    request: Request,
    now: Timestamp,
) -> Result<Event, CliError> {
    let content = serde_json::to_string(&request).map_err(|_| unavailable())?;
    let rumor = EventBuilder::new(Kind::PrivateDirectMessage, content)
        .tag(Tag::public_key(*owner))
        .custom_created_at(now)
        .build(keys.public_key());
    let seal = EventBuilder::seal(keys, owner, rumor)
        .await
        .and_then(|seal| seal.sign_with_keys(keys))
        .map_err(|_| unavailable())?;
    let wrapper = Keys::generate();
    let encrypted = nip44::encrypt(
        wrapper.secret_key(),
        owner,
        seal.as_json(),
        nip44::Version::V2,
    )
    .map_err(|_| unavailable())?;
    // Buzz applies a 15-minute timestamp window to gift wraps. Use the actual
    // creation time on the outer event while keeping the seal's NIP-59 timestamp.
    EventBuilder::new(Kind::GiftWrap, encrypted)
        .tags([
            Tag::public_key(*owner),
            Tag::parse(["t", TOPIC]).map_err(|_| unavailable())?,
            Tag::expiration(Timestamp::from(now.as_secs() + LIFETIME)),
        ])
        .custom_created_at(now)
        .sign_with_keys(&wrapper)
        .map_err(|_| unavailable())
}

async fn read_request(event: &Event, keys: &Keys, gateway: PublicKey, now: u64) -> Option<Request> {
    let recipient = keys.public_key();
    let has_topic = event.tags.iter().any(|tag| tag.as_slice() == ["t", TOPIC]);
    if !has_topic
        || !event.tags.public_keys().any(|key| *key == recipient)
        || event.verify().is_err()
    {
        return None;
    }
    let gift = UnwrappedGift::from_gift_wrap(keys, event).await.ok()?;
    let time = gift.rumor.created_at.as_secs();
    if gift.sender != gateway
        || gift.rumor.kind != Kind::PrivateDirectMessage
        || !gift.rumor.tags.public_keys().any(|key| *key == recipient)
        || time > now.saturating_add(60)
        || time.saturating_add(LIFETIME) <= now
    {
        return None;
    }
    let request: Request = serde_json::from_str(&gift.rumor.content).ok()?;
    (valid_name(&request.name) && valid_agents(request.agents.as_deref())).then_some(request)
}

pub(crate) async fn dispatch(
    command: WorkspaceRequestCmd,
    client: &BuzzClient,
) -> Result<(), CliError> {
    let keys = client.keys();
    let relay = to_ws_url(client.relay_url());
    match command {
        WorkspaceRequestCmd::Send { owner, agents } => {
            let input = super::read_stdin(512)?;
            let name = input.trim();
            if !valid_name(name) || owner == keys.public_key() {
                return Err(CliError::Usage(
                    "Provide a workspace name of 1 to 64 characters and a separate owner key."
                        .into(),
                ));
            }
            if !valid_agents(agents.as_deref()) {
                return Err(CliError::Usage(
                    "Propose each agent at most once, and at most 64 agents.".into(),
                ));
            }
            let request = Request {
                name: name.to_owned(),
                agents,
            };
            let event = wrap(keys, &owner, request, Timestamp::now()).await?;
            let mut connection = NostrWsConnection::connect_authenticated(&relay, keys, None)
                .await
                .map_err(|_| unavailable())?;
            let reply = connection
                .send_event(event)
                .await
                .map_err(|_| unavailable())?;
            if !reply.accepted {
                return Err(unavailable());
            }
            println!("{}", json!({"accepted": true}));
        }
        WorkspaceRequestCmd::Check { gateway } => {
            require_active_gateway(client, gateway).await?;
            println!("{}", json!({"active": true}));
        }
        WorkspaceRequestCmd::List { gateway, id } => {
            require_active_gateway(client, gateway).await?;
            list(&relay, keys, gateway, id).await?;
        }
    }
    Ok(())
}

async fn list(
    relay: &str,
    keys: &Keys,
    gateway: PublicKey,
    id: Option<EventId>,
) -> Result<(), CliError> {
    let mut connection = NostrWsConnection::connect_authenticated(relay, keys, None)
        .await
        .map_err(|_| unavailable())?;
    let now = Timestamp::now().as_secs();
    let limit = if id.is_some() { 1 } else { LIMIT + 1 };
    let mut filter = json!({
        "kinds": [1059],
        "#p": [keys.public_key()],
        "#t": [TOPIC],
        "since": now.saturating_sub(LIFETIME + 60),
        "limit": limit,
    });
    if let Some(id) = id {
        filter["ids"] = json!([id]);
    }
    let (requests, truncated) = tokio::time::timeout(READ_TIMEOUT, async {
        connection
            .send_raw(&json!(["REQ", "workspace-requests", filter]))
            .await
            .map_err(|_| unavailable())?;
        let mut requests = Vec::new();
        let mut received = 0;
        loop {
            match connection
                .next_event(READ_TIMEOUT)
                .await
                .map_err(|_| unavailable())?
            {
                RelayMessage::Event {
                    subscription_id,
                    event,
                } if subscription_id == "workspace-requests" => {
                    received += 1;
                    if received > limit {
                        return Err(unavailable());
                    }
                    if received > LIMIT || id.is_some_and(|wanted| event.id != wanted) {
                        continue;
                    }
                    if let Some(request) = read_request(&event, keys, gateway, now).await {
                        // `agents` is null for a request without a choice.
                        requests.push(json!({
                            "id": event.id, "name": request.name, "agents": request.agents,
                        }));
                    }
                }
                RelayMessage::Eose { subscription_id }
                    if subscription_id == "workspace-requests" =>
                {
                    return Ok((requests, received > LIMIT));
                }
                RelayMessage::Closed {
                    subscription_id, ..
                } if subscription_id == "workspace-requests" => {
                    return Err(unavailable());
                }
                _ => {}
            }
        }
    })
    .await
    .map_err(|_| unavailable())??;
    println!("{}", json!({"requests": requests, "truncated": truncated}));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_owner_can_read_recent_requests_from_current_gateway() {
        let owner = Keys::generate();
        let gateway = Keys::generate();
        let other = Keys::generate();
        let now = Timestamp::now();
        let event = wrap(
            &gateway,
            &owner.public_key(),
            Request {
                name: "Business".into(),
                agents: None,
            },
            now,
        )
        .await
        .unwrap();
        let request = read_request(&event, &owner, gateway.public_key(), now.as_secs())
            .await
            .unwrap();
        assert_eq!(request.name, "Business");
        assert!(!event.content.contains("Business"));
        assert_eq!(
            event.created_at, now,
            "Buzz rejects old outer gift-wrap timestamps"
        );
        assert!(
            read_request(&event, &other, gateway.public_key(), now.as_secs())
                .await
                .is_none()
        );
        assert!(
            read_request(&event, &owner, other.public_key(), now.as_secs())
                .await
                .is_none()
        );
        assert!(read_request(
            &event,
            &owner,
            gateway.public_key(),
            now.as_secs() + LIFETIME
        )
        .await
        .is_none());
    }

    #[tokio::test]
    async fn a_request_keeps_an_explicit_agent_choice_apart_from_none() {
        let owner = Keys::generate();
        let gateway = Keys::generate();
        let agent = Keys::generate().public_key();
        let now = Timestamp::now();
        for agents in [None, Some(vec![]), Some(vec![agent])] {
            let request = Request {
                name: "Team".into(),
                agents: agents.clone(),
            };
            let event = wrap(&gateway, &owner.public_key(), request, now)
                .await
                .unwrap();
            let read = read_request(&event, &owner, gateway.public_key(), now.as_secs())
                .await
                .unwrap();
            assert_eq!(read.agents, agents);
        }
        // An older request has no agents field; null is unreadable.
        let legacy: Request = serde_json::from_str(r#"{"name":"Team"}"#).unwrap();
        assert_eq!(legacy.agents, None);
        assert!(serde_json::from_str::<Request>(r#"{"name":"Team","agents":null}"#).is_err());
        assert_eq!(
            serde_json::to_string(&Request {
                name: "Team".into(),
                agents: None
            })
            .unwrap(),
            r#"{"name":"Team"}"#,
            "an absent choice stays readable by older owner clients"
        );
        assert!(!valid_agents(Some(&[agent, agent])));
    }
}
