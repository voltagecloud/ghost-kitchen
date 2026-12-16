//! Material state of a project thread, based on authenticated signed events.

use std::{collections::BTreeSet, path::PathBuf};

use buzz_core::nip10::parse_thread_markers;
use nostr::{Event, EventId, PublicKey};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{client::BuzzClient, error::CliError};

use super::{github_snapshot::delivery::Delivery, projects::fetch_projects_for_channel};

const MAX_REPLIES: usize = 1000;
const MAX_QUERY_CANDIDATES: u32 = 5000;
const MESSAGE_KINDS: [u16; 3] = Delivery::THREAD_MESSAGE_KINDS;

#[derive(clap::Args)]
pub struct Args {
    /// Project home channel that contains the watched thread
    #[arg(long)]
    channel: Uuid,
    /// Root event of the watched thread
    #[arg(long)]
    thread: EventId,
    /// Previous complete observation key
    #[arg(long, conflicts_with = "state_file")]
    previous: Option<String>,
    /// Durable baseline and outbox for notifications in the same channel
    #[arg(long, requires_all = ["notify_thread", "notify_agent"])]
    state_file: Option<PathBuf>,
    /// Separate destination thread in the project channel
    #[arg(long, requires = "state_file")]
    notify_thread: Option<EventId>,
    /// Agent to wake in the destination thread
    #[arg(long, requires = "state_file")]
    notify_agent: Option<PublicKey>,
}

fn unavailable(reason: &'static str) -> CliError {
    CliError::Other(format!("project thread signal unavailable: {reason}"))
}

/// A signed thread message that the relay stores in `channel`. The relay
/// assigns the first `h` tag value that parses as a UUID, so extra elements
/// such as relay hints do not change the channel.
fn verified_message(event: &Event, channel: Uuid) -> bool {
    event.verify().is_ok()
        && MESSAGE_KINDS.contains(&event.kind.as_u16())
        && buzz_sdk::extract_channel_id(event) == Some(channel)
}

fn material_ids(
    root: &Event,
    replies: Vec<Event>,
    channel: Uuid,
    root_id: EventId,
) -> Result<BTreeSet<EventId>, CliError> {
    if root.id != root_id
        || !verified_message(root, channel)
        || parse_thread_markers(&root.tags).resolve().is_some()
    {
        return Err(unavailable("invalid thread root"));
    }
    let root_hex = root_id.to_hex();
    let mut ids = BTreeSet::from([root_id]);
    for event in replies {
        // `#e` also returns events that only mention the root from another
        // thread. They are not evidence for this thread, so ignore them.
        if !parse_thread_markers(&event.tags)
            .resolve()
            .is_some_and(|(root, _)| root == root_hex)
        {
            continue;
        }
        if !verified_message(&event, channel) {
            return Err(unavailable("invalid thread reply evidence"));
        }
        ids.insert(event.id);
        if ids.len() > MAX_REPLIES + 1 {
            return Err(unavailable("thread reply limit exceeded"));
        }
    }
    Ok(ids)
}

async fn read(client: &BuzzClient, channel: Uuid, root: EventId) -> Result<Value, CliError> {
    let projects = fetch_projects_for_channel(client, &channel.to_string()).await?;
    if projects.is_empty() || projects.iter().any(|event| event.verify().is_err()) {
        return Err(unavailable("project binding is missing or invalid"));
    }

    let raw = client
        .query(&json!({
            "ids": [root], "kinds": MESSAGE_KINDS, "#h": [channel], "limit": 1,
            "consistency": "strong",
        }))
        .await?;
    let roots: Vec<Event> =
        serde_json::from_str(&raw).map_err(|_| unavailable("invalid thread root response"))?;
    let [event] = roots.as_slice() else {
        return Err(unavailable("thread root is missing or inaccessible"));
    };

    let raw_replies = client
        .query_all_bounded(
            json!({
                "kinds": MESSAGE_KINDS, "#h": [channel], "#e": [root],
                "consistency": "strong",
            }),
            MAX_QUERY_CANDIDATES,
        )
        .await
        .map_err(|_| unavailable("thread candidate query incomplete (scan limit 5000)"))?;
    let replies = raw_replies
        .into_iter()
        .map(serde_json::from_value)
        .collect::<Result<Vec<Event>, _>>()
        .map_err(|_| unavailable("invalid reply response"))?;
    let ids = material_ids(event, replies, channel, root)?;
    let projects: BTreeSet<_> = projects.into_iter().map(|event| event.id).collect();
    Ok(json!({"projects": projects, "messages": ids}))
}

pub(super) async fn run(client: &BuzzClient, args: Args) -> Result<(), CliError> {
    if args.notify_thread == Some(args.thread) {
        return Err(CliError::Usage(
            "notification thread must differ from watched thread".into(),
        ));
    }
    let scope = hex::encode(Sha256::digest(
        json!([
            "project-thread",
            client.relay_url(),
            client.keys().public_key(),
            args.channel,
            args.thread
        ])
        .to_string(),
    ));
    if args.previous.as_ref().is_some_and(|key| {
        key.split_once(':').is_none_or(|(prefix, digest)| {
            prefix != scope
                || digest.len() != 64
                || !digest.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
    }) {
        return Err(CliError::Usage(
            "previous signal belongs to a different scope or is invalid".into(),
        ));
    }

    let mut delivery = match (args.state_file, args.notify_thread, args.notify_agent) {
        (Some(path), Some(root), Some(agent)) => Some(Delivery::open(
            client,
            &path,
            &scope,
            args.channel,
            root,
            agent,
        )?),
        _ => None,
    };
    let state = match read(client, args.channel, args.thread).await {
        Ok(state) => state,
        Err(_) => {
            println!(
                "{}",
                json!({"signal":"unavailable","channel":args.channel,"thread":args.thread})
            );
            return Err(unavailable(
                "project binding or thread evidence could not be established",
            ));
        }
    };
    let digest = hex::encode(Sha256::digest(state.to_string()));
    let key = format!("{scope}:{digest}");
    let resumed = match &mut delivery {
        Some(delivery) => delivery.resume(&key).await?,
        None => None,
    };
    let previous = delivery
        .as_ref()
        .and_then(Delivery::previous)
        .or(args.previous.as_deref());
    let signal = match previous {
        None => "baseline",
        Some(previous) if previous == key => "unchanged",
        Some(_) => "changed",
    };
    let mut output = json!({
        "signal": signal, "signal_key": key, "channel": args.channel, "thread": args.thread,
        "message_count": state["messages"].as_array().map(Vec::len),
    });
    if let Some(event) = resumed {
        output["resumed_notification_event"] = json!(event);
    }
    if let Some(delivery) = &mut delivery {
        let message = format!(
            "Project thread state changed. Review buzz://message?channel={}&id={}",
            args.channel, args.thread,
        );
        if let Some(event) = delivery.observe_message(&key, &message).await? {
            output["notification_event"] = json!(event);
        }
    }
    println!("{output}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    #[tokio::test]
    async fn a_missing_project_binding_never_counts_as_an_empty_thread() {
        use axum::{routing::post, Json, Router};

        let relay = Router::new().route(
            "/query",
            post(|Json(filters): Json<Vec<Value>>| async move {
                assert_eq!(filters[0]["kinds"], json!([30621]));
                Json(json!([]))
            }),
        );
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(socket, relay).await.unwrap() });
        let client =
            BuzzClient::new(format!("http://{address}"), Keys::generate(), None, None).unwrap();
        let error = read(&client, Uuid::new_v4(), EventId::from_byte_array([1; 32]))
            .await
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("project binding is missing or invalid"));
        server.abort();
    }

    #[test]
    fn material_state_orders_and_deduplicates_signed_replies() {
        let channel = Uuid::new_v4();
        let keys = Keys::generate();
        let build = |text, parent: Option<EventId>| {
            let mut builder = EventBuilder::new(Kind::Custom(9), text)
                .tag(Tag::parse(["h", &channel.to_string()]).unwrap());
            if let Some(id) = parent {
                builder = builder.tag(Tag::parse(["e", &id.to_hex(), "", "reply"]).unwrap());
            }
            builder.sign_with_keys(&keys).unwrap()
        };
        let root = build("root", None);
        let first = build("first", Some(root.id));
        let second = build("second", Some(root.id));
        let unrelated = build("cross-reference", Some(first.id));
        let baseline =
            material_ids(&root, vec![first.clone(), second.clone()], channel, root.id).unwrap();
        assert_eq!(baseline.len(), 3);
        assert_eq!(
            baseline,
            material_ids(
                &root,
                vec![unrelated, second, first.clone(), first.clone()],
                channel,
                root.id
            )
            .unwrap()
        );
        assert_ne!(
            baseline,
            material_ids(&root, vec![first], channel, root.id).unwrap()
        );
        assert!(material_ids(&root, vec![], Uuid::new_v4(), root.id).is_err());
    }

    #[test]
    fn thread_evidence_uses_the_relay_channel_and_ignores_other_threads() {
        let channel = Uuid::new_v4();
        let keys = Keys::generate();
        let build = |h: Vec<String>, parent: Option<EventId>| {
            let mut builder =
                EventBuilder::new(Kind::Custom(9), "text").tag(Tag::parse(h).unwrap());
            if let Some(id) = parent {
                builder = builder.tag(Tag::parse(["e", &id.to_hex(), "", "reply"]).unwrap());
            }
            builder.sign_with_keys(&keys).unwrap()
        };
        let canonical = vec!["h".to_string(), channel.to_string()];
        let root = build(canonical.clone(), None);
        let other_root = build(canonical.clone(), None);
        let hinted = build(
            vec![
                "h".into(),
                channel.to_string(),
                "wss://relay.example".into(),
            ],
            Some(root.id),
        );
        let uppercase = build(
            vec!["h".into(), channel.to_string().to_uppercase()],
            Some(root.id),
        );
        // Mentions the watched root from another thread, with evidence this
        // thread cannot validate.
        let cross = EventBuilder::new(Kind::Custom(9), "see also")
            .tag(Tag::parse(["h", "not-a-uuid"]).unwrap())
            .tag(Tag::parse(["e", &other_root.id.to_hex(), "", "root"]).unwrap())
            .tag(Tag::parse(["e", &root.id.to_hex(), "", "mention"]).unwrap())
            .sign_with_keys(&keys)
            .unwrap();

        let ids = material_ids(
            &root,
            vec![hinted.clone(), uppercase.clone(), cross],
            channel,
            root.id,
        )
        .unwrap();
        assert_eq!(ids, BTreeSet::from([root.id, hinted.id, uppercase.id]));

        let foreign = build(
            vec!["h".into(), Uuid::new_v4().to_string(), channel.to_string()],
            Some(root.id),
        );
        assert!(material_ids(&root, vec![foreign], channel, root.id).is_err());
    }
}
