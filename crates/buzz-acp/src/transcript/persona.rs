//! Snapshot attribution concurrently with the turn. A later lookup might return
//! a replacement assignment. Never delay dispatch or discard a transcript when
//! the projections are unavailable.
use std::time::Duration;

use buzz_core::kind::{KIND_MANAGED_AGENT, KIND_PERSONA};
use buzz_sdk::transcript::TurnPersona;
use nostr::{Event, PublicKey};
use serde::Deserialize;
use serde_json::json;
use tokio::task::JoinHandle;

use super::Sink;
use crate::relay::RestClient;

pub(super) type Lookup = JoinHandle<Result<Option<TurnPersona>, &'static str>>;

#[derive(Deserialize)]
struct Assignment {
    persona_id: Option<String>,
}

pub(super) fn start(sink: &Sink, started_at: &str) -> Lookup {
    let rest = sink.rest.clone();
    let owner = sink.owner;
    let agent = sink.keys.public_key();
    let started = chrono::DateTime::parse_from_rfc3339(started_at)
        .ok()
        .and_then(|t| u64::try_from(t.timestamp()).ok());
    sink.tasks.spawn(async move {
        let started = started.ok_or("invalid turn time")?;
        tokio::time::timeout(
            Duration::from_secs(2),
            capture(&rest, owner, agent, started),
        )
        .await
        .map_err(|_| "persona lookup timed out")?
    })
}

pub(super) async fn resolve(lookup: Option<Lookup>) -> Option<TurnPersona> {
    match lookup?.await {
        Ok(Ok(value)) => value,
        result => {
            tracing::warn!(target: "pool::transcript", ?result, "NIP-AT: missing persona observation");
            None
        }
    }
}

async fn head(
    rest: &RestClient,
    owner: PublicKey,
    kind: u32,
    d: &str,
    started: u64,
) -> Result<Option<Event>, &'static str> {
    let rows = rest
        .query_raw(&[json!({
            "authors": [owner.to_hex()], "kinds": [kind], "#d": [d],
            "limit": 2, "consistency": "strong"
        })])
        .await
        .map_err(|_| "projection read failed")?;
    let events: Vec<Event> =
        serde_json::from_value(rows).map_err(|_| "invalid projection response")?;
    verified_head(events, owner, kind, d, started)
}

fn verified_head(
    mut events: Vec<Event>,
    owner: PublicKey,
    kind: u32,
    d: &str,
    started: u64,
) -> Result<Option<Event>, &'static str> {
    let Some(event) = events.pop() else {
        return Ok(None);
    };
    if !events.is_empty()
        || event.pubkey != owner
        || u32::from(event.kind.as_u16()) != kind
        || event.verify().is_err()
    {
        return Err("ambiguous or invalid owner projection");
    }
    let mut tags = event
        .tags
        .iter()
        .map(|tag| tag.as_slice())
        .filter(|tag| tag.first().is_some_and(|key| key == "d"));
    if !matches!(tags.next(), Some([_, value, ..]) if value == d) || tags.next().is_some() {
        return Err("wrong projection coordinate");
    }
    // Second-resolution timestamps cannot order simultaneous changes.
    Ok((event.created_at.as_secs() < started && !event.content.is_empty()).then_some(event))
}

async fn capture(
    rest: &RestClient,
    owner: PublicKey,
    agent: PublicKey,
    started: u64,
) -> Result<Option<TurnPersona>, &'static str> {
    let Some(event) = head(rest, owner, KIND_MANAGED_AGENT, &agent.to_hex(), started).await? else {
        return Ok(None);
    };
    let assignment: Assignment =
        serde_json::from_str(&event.content).map_err(|_| "malformed assignment")?;
    let Some(persona_id) = assignment.persona_id else {
        return Ok(None);
    };
    if !TurnPersona::valid_id(&persona_id) {
        return Err("invalid assignment ID");
    }
    // A private definition may be inaccessible even with a valid assignment.
    let definition_event = match tokio::time::timeout(
        Duration::from_millis(750),
        head(rest, owner, KIND_PERSONA, &persona_id, started),
    )
    .await
    {
        Ok(Ok(event)) => event.map(|e| e.id),
        _ => {
            tracing::warn!(target: "pool::transcript", "NIP-AT: unable to read persona definition");
            None
        }
    };
    Ok(Some(TurnPersona {
        owner,
        persona_id,
        assignment_event: event.id,
        definition_event,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::post, Json, Router};
    use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
    use serde_json::Value;

    fn projection(owner: &Keys, kind: u32, d: &str) -> Event {
        EventBuilder::new(Kind::Custom(kind as u16), r#"{"persona_id":"tyr"}"#)
            .tags([Tag::parse(["d", d]).unwrap()])
            .custom_created_at(Timestamp::from(100u64))
            .sign_with_keys(owner)
            .unwrap()
    }

    #[test]
    fn persona_requires_unambiguous_older_assignment_from_expected_owner() {
        let keys = Keys::generate();
        let owner = keys.public_key();
        let agent = Keys::generate().public_key().to_hex();
        let event = projection(&keys, KIND_MANAGED_AGENT, &agent);
        let read = |rows, time| verified_head(rows, owner, KIND_MANAGED_AGENT, &agent, time);
        assert!(read(vec![event.clone()], 100).unwrap().is_none());
        assert!(read(vec![event.clone()], 99).unwrap().is_none());
        assert!(read(vec![event.clone(), event], 101).is_err());
        assert!(read(
            vec![projection(&Keys::generate(), KIND_MANAGED_AGENT, &agent)],
            101
        )
        .is_err());
        assert!(read(vec![projection(&keys, KIND_MANAGED_AGENT, "another")], 101).is_err());
    }

    #[tokio::test]
    async fn persona_capture_pins_both_owner_projections() {
        let keys = Keys::generate();
        let owner = keys.public_key();
        let agent = Keys::generate();
        let author = agent.public_key();
        let assignment = projection(&keys, KIND_MANAGED_AGENT, &author.to_hex());
        let definition = projection(&keys, KIND_PERSONA, "tyr");
        let expected = TurnPersona {
            owner,
            persona_id: "tyr".into(),
            assignment_event: assignment.id,
            definition_event: Some(definition.id),
        };
        let app = Router::new().route(
            "/query",
            post(move |Json(filters): Json<Value>| {
                let assignment = assignment.clone();
                let definition = definition.clone();
                async move {
                    let filter = &filters[0];
                    assert_eq!(filter["authors"], json!([owner.to_hex()]));
                    if filter["kinds"] == json!([KIND_MANAGED_AGENT]) {
                        assert_eq!(filter["#d"], json!([author.to_hex()]));
                        Json(vec![assignment])
                    } else {
                        assert_eq!(filter["kinds"], json!([KIND_PERSONA]));
                        assert_eq!(filter["#d"], json!(["tyr"]));
                        Json(vec![definition])
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rest = RestClient {
            http: reqwest::Client::new(),
            base_url: format!("http://{}", listener.local_addr().unwrap()),
            keys: agent,
            auth_tag_json: None,
        };
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        assert_eq!(
            capture(&rest, owner, author, 101).await.unwrap(),
            Some(expected)
        );
        task.abort();
    }
}
