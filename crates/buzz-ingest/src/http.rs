//! Signature verification, bounded admission, and webhook acknowledgements.

use crate::{
    config::{Config, Secrets},
    normalize, plan,
    relay::Relay,
};
use axum::{
    body::to_bytes,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

const MAX_BODY: usize = 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(4);
const BODY_DEADLINE: Duration = Duration::from_secs(1);
const RATE: usize = 20;
const AGE: u64 = 300;

type Error = (StatusCode, &'static str);
type Result<T> = std::result::Result<T, Error>;

struct Bucket {
    start: Instant,
    count: usize,
}
struct App {
    config: Config,
    secrets: Secrets,
    relay: Relay,
    pipeline: Semaphore,
    admission: Semaphore,
    readiness: Semaphore,
    rates: Mutex<[Bucket; 3]>,
}

pub(crate) fn router(config: Config, secrets: Secrets, relay: Relay) -> Router {
    let now = Instant::now();
    let app = Arc::new(App {
        config,
        secrets,
        relay,
        pipeline: Semaphore::new(1),
        admission: Semaphore::new(32),
        readiness: Semaphore::new(1),
        rates: Mutex::new(std::array::from_fn(|_| Bucket {
            start: now,
            count: 0,
        })),
    });
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/ready", get(ready))
        .route("/ingest/{provider}", post(deliver))
        .with_state(app)
}

async fn ready(State(app): State<Arc<App>>) -> StatusCode {
    let Ok(_permit) = app.readiness.try_acquire() else {
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    if app.relay.ready().await.is_ok() {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Result<&'a str> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .ok_or((StatusCode::UNAUTHORIZED, "missing signature metadata"))
}

fn signature_parts(secret: &str, parts: &[&[u8]], raw: &str) -> Result<()> {
    let supplied = hex::decode(raw).map_err(|_| (StatusCode::UNAUTHORIZED, "invalid signature"))?;
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "signature verifier unavailable",
        )
    })?;
    for part in parts {
        mac.update(part);
    }
    mac.verify_slice(&supplied)
        .map_err(|_| (StatusCode::UNAUTHORIZED, "invalid signature"))
}

struct Sha256Writer(Sha256);

impl std::io::Write for Sha256Writer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn hash_json_value(value: &Value) -> serde_json::Result<String> {
    let mut hasher = Sha256Writer(Sha256::new());
    serde_json::to_writer(&mut hasher, value)?;
    Ok(hex::encode(hasher.0.finalize()))
}

fn delivery_id(raw: &str) -> Result<&str> {
    if raw.is_empty()
        || raw.len() > 128
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err((StatusCode::BAD_REQUEST, "invalid delivery id"));
    }
    Ok(raw)
}

async fn deliver(
    State(app): State<Arc<App>>,
    Path(provider): Path<String>,
    request: Request,
) -> Response {
    let source = match provider.as_str() {
        "github" => 0,
        "linear" => 1,
        "slack" => 2,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let secret = match source {
        0 => app.secrets.github.as_deref(),
        1 => app.secrets.linear.as_deref(),
        _ => app.secrets.slack.as_deref(),
    };
    let Some(secret) = secret else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(_permit) = app.admission.try_acquire() else {
        return (StatusCode::TOO_MANY_REQUESTS, "ingestion busy; retry").into_response();
    };
    let result = tokio::time::timeout(DEADLINE, process(&app, source, secret, request)).await;
    match result {
        Ok(Ok(response)) => Json(response).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "ingestion deadline reached; retry",
        )
            .into_response(),
    }
}

/// Charge one authenticated delivery to its provider's per-second budget.
/// Unsigned requests never reach this, so they cannot exhaust the budget.
fn charge(app: &App, source: usize) -> Result<()> {
    let mut rates = app
        .rates
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let bucket = &mut rates[source];
    if bucket.start.elapsed() >= Duration::from_secs(1) {
        bucket.start = Instant::now();
        bucket.count = 0;
    }
    if bucket.count >= RATE {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            "provider rate exceeded; retry",
        ));
    }
    bucket.count += 1;
    Ok(())
}

async fn process(app: &App, source: usize, secret: &str, request: Request) -> Result<Value> {
    let (parts, body) = request.into_parts();
    // An unauthenticated sender holds an admission slot only for this read.
    let body = tokio::time::timeout(BODY_DEADLINE, to_bytes(body, MAX_BODY))
        .await
        .map_err(|_| (StatusCode::REQUEST_TIMEOUT, "body read deadline reached"))?
        .map_err(|_| (StatusCode::PAYLOAD_TOO_LARGE, "body exceeds 1 MiB"))?;
    let now = nostr::Timestamp::now().as_secs();
    match source {
        0 => signature_parts(
            secret,
            &[&body],
            header(&parts.headers, "x-hub-signature-256")?
                .strip_prefix("sha256=")
                .ok_or((StatusCode::UNAUTHORIZED, "invalid signature format"))?,
        )?,
        1 => signature_parts(
            secret,
            &[&body],
            header(&parts.headers, "linear-signature")?,
        )?,
        _ => {
            let raw_time = header(&parts.headers, "x-slack-request-timestamp")?;
            let time = raw_time
                .parse::<u64>()
                .map_err(|_| (StatusCode::UNAUTHORIZED, "invalid timestamp"))?;
            if now.abs_diff(time) > AGE {
                return Err((StatusCode::UNAUTHORIZED, "stale webhook"));
            }
            signature_parts(
                secret,
                &[b"v0:", raw_time.as_bytes(), b":", &body],
                header(&parts.headers, "x-slack-signature")?
                    .strip_prefix("v0=")
                    .ok_or((StatusCode::UNAUTHORIZED, "invalid signature format"))?,
            )?;
        }
    }
    let mut payload: Value =
        serde_json::from_slice(&body).map_err(|_| (StatusCode::BAD_REQUEST, "invalid JSON"))?;
    drop(body);
    if source == 1 {
        let time = payload
            .get("webhookTimestamp")
            .and_then(Value::as_u64)
            .ok_or((StatusCode::UNAUTHORIZED, "missing signed timestamp"))?
            / 1000;
        if now.abs_diff(time) > AGE {
            return Err((StatusCode::UNAUTHORIZED, "stale webhook"));
        }
    }
    // Charge only fresh authenticated deliveries, so neither unsigned requests
    // nor replays of a captured stale Linear body use up a provider's budget.
    charge(app, source)?;
    if source == 2 && payload.get("type").and_then(Value::as_str) == Some("url_verification") {
        let challenge = payload
            .get("challenge")
            .and_then(Value::as_str)
            .filter(|v| v.len() <= 256)
            .ok_or((StatusCode::BAD_REQUEST, "invalid challenge"))?;
        return Ok(json!({"challenge":challenge}));
    }
    let delivery = delivery_id(match source {
        0 => header(&parts.headers, "x-github-delivery")?,
        1 => header(&parts.headers, "linear-delivery")?,
        _ => payload
            .get("event_id")
            .and_then(Value::as_str)
            .ok_or((StatusCode::BAD_REQUEST, "missing Slack event_id"))?,
    })?;
    // Authenticate before waiting for the single plan writer, then hold it
    // from the saved-route read through publication. An overlapping delivery
    // can otherwise redirect the issue after an unmapped comment has read its
    // old route. The outer deadline bounds this wait and the publication.
    let _pipeline = app
        .pipeline
        .acquire()
        .await
        .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, "ingestion closing; retry"))?;
    let items = match source {
        0 => normalize::github(
            &app.config,
            &payload,
            delivery,
            header(&parts.headers, "x-github-event")?,
        ),
        1 => {
            let explicit = payload
                .pointer("/data/teamId")
                .and_then(Value::as_str)
                .is_some_and(|id| app.config.linear_teams.contains_key(id))
                || payload
                    .pointer("/data/projectId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| app.config.linear_projects.contains_key(id))
                || payload
                    .get("webhookId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| app.config.linear_webhooks.contains_key(id));
            let route = if !explicit {
                if let Some(issue) = normalize::linear_issue(&payload) {
                    match plan::linear_channel(&app.relay, issue, &app.config)
                        .await
                        .map_err(|_| {
                            (
                                StatusCode::SERVICE_UNAVAILABLE,
                                "issue route lookup failed; retry",
                            )
                        })? {
                        Some(plan::LinearRoute::Mapped(channel)) => Some(channel),
                        Some(plan::LinearRoute::Unmapped) => {
                            return Ok(json!({"accepted":true,"occurrences":0,"ignored":true}));
                        }
                        None => None,
                    }
                } else {
                    None
                }
            } else {
                None
            };
            normalize::linear(&app.config, &payload, delivery, route)
        }
        _ => normalize::slack(&app.config, &payload, delivery),
    }
    .map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            "unsupported or malformed mapped provider payload",
        )
    })?;
    // Extract Linear issue routing metadata before mutating and dropping the
    // owned payload for streaming identity hashing.
    let channel = items.first().map(|item| item.channel);
    let linear_route_update = if source == 1
        && payload.get("type").and_then(Value::as_str) == Some("Issue")
        && (channel.is_some()
            || payload.pointer("/data/teamId").is_some()
            || payload.pointer("/data/projectId").is_some())
    {
        let (issue, updated) = normalize::linear_version(&payload)
            .map_err(|_| (StatusCode::BAD_REQUEST, "malformed Linear issue version"))?;
        Some((
            issue.to_owned(),
            plan::Route {
                version: updated,
                channel,
            },
        ))
    } else {
        None
    };
    // Linear can refresh the signed transport timestamp on redelivery. It
    // must not create a second occurrence of the same authenticated payload.
    if source == 1 {
        if let Some(object) = payload.as_object_mut() {
            object.remove("webhookTimestamp");
        }
    }
    let body_hash = hash_json_value(&payload)
        .map_err(|_| (StatusCode::BAD_REQUEST, "invalid payload identity"))?;
    drop(payload);
    // Each Issue version decides where later comments without routing
    // metadata go: its mapped channel, or none once it left every mapped
    // scope. A partial update without team or project fields decides nothing.
    // Save the decision before acknowledging, so a failed write is retried.
    // Comments version only themselves and never change the route.
    if let Some((issue, route)) = linear_route_update {
        plan::route_linear_issue(&app.relay, &app.config, &issue, route)
            .await
            .map_err(|_| {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "issue route update incomplete; retry delivery",
                )
            })?;
    }
    // Each occurrence of one delivery is a distinct thread with its own
    // journal coordinates, so they publish concurrently. A retry then replays
    // finished targets alongside the remaining ones, not ahead of them.
    futures_util::future::try_join_all(
        items
            .iter()
            .map(|item| plan::publish(&app.relay, item, &body_hash)),
    )
    .await
    .map_err(|_| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "relay write incomplete; retry delivery",
        )
    })?;
    Ok(json!({"accepted":true,"occurrences":items.len(),"ignored":items.is_empty()}))
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn hash_json_value_matches_to_vec_sha256() {
        let value = json!({
            "action": "update",
            "data": {"id": "iss-1", "body": "quote \" \\ \n unicode 🚀"},
            "nested": [1, true, null, {"k": "v"}]
        });
        let expected = hex::encode(Sha256::digest(serde_json::to_vec(&value).unwrap()));
        assert_eq!(hash_json_value(&value).unwrap(), expected);
    }

    #[test]
    fn signature_parts_matches_contiguous_slack_hmac() {
        let secret = "test-secret";
        let raw_time = "1700000000";
        let body = br#"{"event_id":"Ev123","text":"hello"}"#;
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        let mut combined = format!("v0:{raw_time}:").into_bytes();
        combined.extend_from_slice(body);
        mac.update(&combined);
        let sig = hex::encode(mac.finalize().into_bytes());

        assert!(signature_parts(secret, &[b"v0:", raw_time.as_bytes(), b":", body], &sig).is_ok());
    }
}
