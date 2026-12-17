//! Relay-side evidence for the opt-in Paseo Lific intake.
use std::io::Read;

use buzz_sdk::sharing::task::single_tag;
use nostr::{Event, EventBuilder, EventId, Kind, PublicKey, Tag, Timestamp};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::{client::BuzzClient, error::CliError};

const MAX_AGE: u64 = 12 * 60 * 60;

#[derive(clap::Args)]
pub(crate) struct IntakeArgs {
    #[arg(long)]
    owner: PublicKey,
    #[arg(long)]
    channel: Uuid,
    #[arg(long)]
    root: EventId,
    #[arg(long, conflicts_with = "receipt")]
    handoff: Option<EventId>,
    /// Publish a replayable thread receipt from stdin at this request's timestamp.
    #[arg(long)]
    receipt: Option<u64>,
    #[arg(long, requires = "receipt")]
    nonce: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    operation: String,
    channel: Uuid,
    root: EventId,
    owner: String,
    target: String,
    repository: String,
    title: String,
    instructions: String,
}

fn denied() -> CliError {
    CliError::Auth(
        "Lific intake requires a live gateway, posting access, and verified thread evidence".into(),
    )
}

fn thread_event(event: &Event, channel: Uuid) -> bool {
    event.verify().is_ok()
        && single_tag(event, "h", 2)
            .is_ok_and(|tag| tag.is_some_and(|tag| tag[1] == channel.to_string()))
}

fn intent_reference(event: &Event, args: &IntakeArgs) -> Option<String> {
    let markers = buzz_core::nip10::parse_thread_markers(&event.tags);
    let (root, _) = markers.resolve()?;
    let intent: Intent = serde_json::from_str(&event.content).ok()?;
    let unique_markers = ["root", "reply"].iter().all(|marker| {
        event
            .tags
            .iter()
            .filter(|tag| {
                let fields = tag.as_slice();
                fields[0] == "e" && fields.get(3).is_some_and(|value| value == marker)
            })
            .count()
            <= 1
    });
    if Some(event.id) != args.handoff
        || !thread_event(event, args.channel)
        || !unique_markers
        || event.kind.as_u16() != 9
        || event.pubkey != args.owner
        || event
            .tags
            .iter()
            .any(|tag| matches!(tag.as_slice()[0].as_str(), "auth" | "expiration"))
        || root != args.root.to_hex()
        || intent.operation != buzz_core::dispatch::LIFIC_TASK
        || intent.channel != args.channel
        || intent.root != args.root
        || [intent.owner, intent.target, intent.repository, intent.title]
            .iter()
            .any(|text| text.trim().is_empty())
    {
        return None;
    }
    let (origin, project, issue, revision) =
        buzz_core::dispatch::lific_reference(&intent.instructions)?;
    Some(format!("{origin} {project} {issue} {revision}"))
}

async fn query(client: &BuzzClient, filter: Value) -> Result<Vec<Event>, CliError> {
    serde_json::from_str(&client.query(&filter).await?).map_err(|_| denied())
}

async fn event(
    client: &BuzzClient,
    channel: Uuid,
    id: EventId,
    kinds: &[u16],
) -> Result<Option<Event>, CliError> {
    let rows = query(
        client,
        json!({"consistency":"strong", "kinds":kinds, "ids":[id], "#h":[channel], "limit":2}),
    )
    .await?;
    match rows.as_slice() {
        [] => Ok(None),
        [row]
            if row.id == id && kinds.contains(&row.kind.as_u16()) && thread_event(row, channel) =>
        {
            Ok(Some(row.clone()))
        }
        _ => Err(denied()),
    }
}

async fn authorize(client: &BuzzClient, args: &IntakeArgs) -> Result<(), CliError> {
    use super::workspace_membership::{posting_member, relay_key, roster_role};
    use buzz_core::channel::MemberRole;
    let gateway = client.keys().public_key();
    if client.auth_tag().is_some()
        || gateway == args.owner
        || !matches!(buzz_sdk::gateway::gateway_of(
            |mut filter| {
                filter["consistency"] = json!("strong");
                query(client, filter)
            },
            gateway,
            Timestamp::now().as_secs(),
        ).await?, buzz_sdk::gateway::GatewayOf::Live(owner) if owner == args.owner)
        || !roster_role(client, args.channel, args.owner)
            .await?
            .is_some_and(|role| role.can_post() && role != MemberRole::Bot)
        || !posting_member(client, args.channel, gateway).await?
    {
        return Err(denied());
    }
    let relay = relay_key(client).await?;
    let channel = args.channel.to_string();
    let rows = query(
        client,
        json!({"consistency":"strong","kinds":[39000],"authors":[relay],"#d":[channel],"limit":2}),
    )
    .await?;
    let [metadata] = rows.as_slice() else {
        return Err(denied());
    };
    let valid = metadata.pubkey == relay
        && metadata.kind.as_u16() == 39000
        && metadata.tags.identifier() == Some(channel.as_str())
        && metadata.verify().is_ok()
        && metadata
            .tags
            .iter()
            .find(|tag| tag.as_slice().first().is_some_and(|key| key == "t"))
            .is_some_and(|tag| tag.as_slice() == ["t", "stream"])
        && metadata
            .tags
            .iter()
            .any(|tag| tag.as_slice() == ["private"])
        && !metadata.tags.iter().any(|tag| {
            let fields = tag.as_slice();
            fields[0] == "public"
                || (fields[0] == "archived" && fields.get(1).is_none_or(|value| value != "false"))
        });
    if !valid {
        return Err(denied());
    }
    let root = event(client, args.channel, args.root, &[9])
        .await?
        .ok_or_else(denied)?;
    if buzz_core::nip10::parse_thread_markers(&root.tags)
        .resolve()
        .is_some()
    {
        return Err(denied());
    }
    Ok(())
}

pub(super) async fn dispatch(args: IntakeArgs, client: &BuzzClient) -> Result<(), CliError> {
    authorize(client, &args).await?;
    if let Some(id) = args.handoff {
        let event = event(client, args.channel, id, &[9])
            .await?
            .ok_or_else(denied)?;
        let reference = intent_reference(&event, &args).ok_or_else(denied)?;
        println!("{}", json!({ "reference": reference }));
    } else if let Some(at) = args.receipt {
        publish(&args, client, at).await?;
    } else {
        println!("{}", json!({"allowed":true}));
    }
    Ok(())
}

async fn publish(args: &IntakeArgs, client: &BuzzClient, at: u64) -> Result<(), CliError> {
    let now = Timestamp::now().as_secs();
    let nonce = args.nonce.ok_or_else(denied)?;
    if nonce.is_nil() || at > now + 60 || now.saturating_sub(at) > MAX_AGE {
        return Err(denied());
    }
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(16_385)
        .read_to_end(&mut bytes)
        .map_err(|_| CliError::Usage("could not read intake receipt".into()))?;
    let text =
        String::from_utf8(bytes).map_err(|_| CliError::Usage("invalid intake receipt".into()))?;
    if text.trim().is_empty() || text.len() > 16_384 {
        return Err(CliError::Usage("invalid intake receipt size".into()));
    }
    let signed = client.sign_event(receipt(args, at, nonce, text)?)?;
    let id = signed.id;
    if event(client, args.channel, id, &[9]).await?.is_none() {
        let raw = client.submit_event(signed).await?;
        let ack: Value = serde_json::from_str(&raw).map_err(|_| denied())?;
        if (ack["accepted"] != true || ack["event_id"] != id.to_hex())
            && event(client, args.channel, id, &[9]).await?.is_none()
        {
            return Err(denied());
        }
    }
    println!("{}", json!({"event_id":id}));
    Ok(())
}

fn receipt(
    args: &IntakeArgs,
    at: u64,
    nonce: Uuid,
    text: String,
) -> Result<EventBuilder, CliError> {
    let tags = [
        vec!["h".into(), args.channel.to_string()],
        vec![
            "e".into(),
            args.root.to_hex(),
            String::new(),
            "reply".into(),
        ],
        vec!["buzz-lific-intake".into(), nonce.to_string()],
    ]
    .map(Tag::parse)
    .into_iter()
    .collect::<Result<Vec<_>, _>>()
    .map_err(|_| denied())?;
    // Same body, request and time produce the same Nostr ID after a lost reply.
    Ok(EventBuilder::new(Kind::Custom(9), text)
        .tags(tags)
        .custom_created_at(Timestamp::from(at)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::Keys;

    #[tokio::test]
    async fn live_relay_evidence_gates_the_pilot() {
        use axum::{
            routing::{get, post},
            Json, Router,
        };

        let signed = |keys: &Keys, kind, tags: Vec<Vec<String>>| {
            EventBuilder::new(Kind::Custom(kind), "")
                .tags(tags.into_iter().map(|tag| Tag::parse(tag).unwrap()))
                .sign_with_keys(keys)
                .unwrap()
        };
        let member =
            |key: PublicKey, role: &str| vec!["p".into(), key.to_hex(), String::new(), role.into()];
        let relay = Keys::generate();
        let owner = Keys::generate();
        let gateway = Keys::generate();
        let channel = Uuid::new_v4();
        let ch = channel.to_string();
        let root = signed(&owner, 9, vec![vec!["h".into(), ch.clone()]]);
        let mut args = IntakeArgs {
            owner: owner.public_key(),
            channel,
            root: root.id,
            handoff: None,
            receipt: None,
            nonce: None,
        };
        let at = Timestamp::now().as_secs();
        let grant =
            buzz_sdk::gateway::build_gateway_grant(&owner, gateway.public_key(), at + 3_600)
                .unwrap();
        let d = vec!["d".into(), ch.clone()];
        let t = vec!["t".into(), "stream".into()];
        let mut data = vec![
            (
                "valid",
                grant.clone(),
                "member",
                relay.clone(),
                vec![
                    d.clone(),
                    t.clone(),
                    vec!["t".into(), "pilot".into()],
                    vec!["private".into()],
                ],
                root.clone(),
            ),
            (
                "guest",
                grant.clone(),
                "guest",
                relay.clone(),
                vec![d.clone(), t.clone(), vec!["private".into()]],
                root.clone(),
            ),
            (
                "foreign roster",
                grant.clone(),
                "member",
                Keys::generate(),
                vec![d.clone(), t.clone(), vec!["private".into()]],
                root.clone(),
            ),
            (
                "public",
                grant.clone(),
                "member",
                relay.clone(),
                vec![d.clone(), t.clone(), vec!["public".into()]],
                root.clone(),
            ),
            (
                "archived",
                grant.clone(),
                "member",
                relay.clone(),
                vec![
                    d.clone(),
                    t,
                    vec!["private".into()],
                    vec!["archived".into()],
                ],
                root.clone(),
            ),
            (
                "foreign thread",
                grant.clone(),
                "member",
                relay.clone(),
                vec![
                    d.clone(),
                    vec!["t".into(), "stream".into()],
                    vec!["private".into()],
                ],
                signed(
                    &owner,
                    9,
                    vec![vec!["h".into(), Uuid::new_v4().to_string()]],
                ),
            ),
            (
                "revoked",
                buzz_sdk::gateway::Delegation::revoke(gateway.public_key(), at)
                    .unwrap()
                    .sign_with_keys(&owner)
                    .unwrap(),
                "member",
                relay.clone(),
                vec![
                    d.clone(),
                    vec!["t".into(), "stream".into()],
                    vec!["private".into()],
                ],
                root.clone(),
            ),
        ];
        for name in ["absent profile", "other owner"] {
            let mut row = data[0].clone();
            row.0 = name;
            data.push(row);
        }
        for (case, grant, role, roster_signer, metadata, candidate) in data {
            let principal = if case == "other owner" {
                Keys::generate().public_key()
            } else {
                owner.public_key()
            };
            let profile = signed(
                &gateway,
                0,
                vec![vec!["buzz-gateway".into(), principal.to_hex()]],
            );
            args.root = candidate.id;
            let roster = signed(
                &roster_signer,
                39002,
                vec![
                    d.clone(),
                    member(owner.public_key(), role),
                    member(gateway.public_key(), "member"),
                ],
            );
            let metadata = signed(&relay, 39000, metadata);
            let relay_pub = relay.public_key();
            let app = Router::new()
                .route(
                    "/",
                    get(move || async move { Json(json!({"self":relay_pub})) }),
                )
                .route(
                    "/query",
                    post(move |Json(filters): Json<Vec<Value>>| {
                        assert_eq!(filters[0]["consistency"], "strong");
                        let rows = [&grant, &roster, &metadata, &candidate, &profile]
                            .into_iter()
                            .filter(|event| {
                                !(case == "absent profile" && event.kind == Kind::Metadata)
                                    && filters[0]["kinds"]
                                        .as_array()
                                        .unwrap()
                                        .contains(&json!(event.kind.as_u16()))
                            })
                            .cloned()
                            .collect::<Vec<_>>();
                        async move { Json(rows) }
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = BuzzClient::new(
                format!("http://{}", listener.local_addr().unwrap()),
                gateway.clone(),
                None,
                None,
            )
            .unwrap();
            let serve = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            assert_eq!(
                authorize(&client, &args).await.is_ok(),
                case == "valid",
                "{case}"
            );
            serve.abort();
        }
        let nonce = Uuid::new_v4();
        let make = |text: &str| {
            receipt(&args, at, nonce, text.into())
                .unwrap()
                .sign_with_keys(&gateway)
                .unwrap()
        };
        assert_eq!(make("receipt").id, make("receipt").id);
        assert_ne!(make("receipt").id, make("changed receipt").id);
    }

    #[test]
    fn only_owner_signed_intents_can_bind_the_exact_scope() {
        let keys = Keys::generate();
        let channel = Uuid::new_v4();
        let root = EventId::from_byte_array([3; 32]);
        let mut args = IntakeArgs {
            owner: keys.public_key(),
            channel,
            root,
            handoff: None,
            receipt: None,
            nonce: None,
        };
        let task = json!({
            "operation":"order-up.enqueue.lific.v1", "channel":channel, "root":root,
            "owner":"pilot", "target":"demo", "repository":"example/demo", "title":"Synthetic issue",
            "instructions":"Lific issue: https://tracker.example.test 7 123 42\nExplain the acceptance criteria."
        });
        let h = Tag::parse(["h", &channel.to_string()]).unwrap();
        let e = Tag::parse(["e", &root.to_hex(), "", "reply"]).unwrap();
        let build = |payload: &Value, signer: &Keys, tags: Vec<Tag>| {
            EventBuilder::new(Kind::Custom(9), payload.to_string())
                .tags(tags)
                .sign_with_keys(signer)
                .unwrap()
        };
        let valid = build(&task, &keys, vec![h.clone(), e.clone()]);
        args.handoff = Some(valid.id);
        assert_eq!(
            intent_reference(&valid, &args).as_deref(),
            Some("https://tracker.example.test 7 123 42")
        );
        let mut tampered = valid.clone();
        tampered.content.push_str(" changed after signing");
        assert!(intent_reference(&tampered, &args).is_none());

        let mut mismatched = task.clone();
        mismatched["root"] = json!(EventId::all_zeros());
        let mut loose_text = task.clone();
        loose_text["instructions"] = json!("Refer to PILOT-7 somewhere in Lific");
        let exp = Tag::parse(["expiration", "9999999999"]).unwrap();
        for invalid in [
            build(&task, &Keys::generate(), vec![h.clone(), e.clone()]),
            build(&task, &keys, vec![h.clone(), e.clone(), e.clone()]),
            build(&task, &keys, vec![h.clone(), e.clone(), exp]),
            build(&task, &keys, vec![h.clone()]),
            build(&mismatched, &keys, vec![h.clone(), e.clone()]),
            build(&loose_text, &keys, vec![h, e]),
        ] {
            args.handoff = Some(invalid.id);
            assert!(intent_reference(&invalid, &args).is_none());
        }
    }
}
