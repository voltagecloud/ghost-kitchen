use super::*;
use axum::{extract::State, routing::post, Json, Router};
use nostr::{EventBuilder, Keys, Kind, Tag};
use std::sync::{Arc, Mutex};

const CHANNEL: &str = "6f7d4c1e-2b3a-4c5d-8e9f-0a1b2c3d4e5f";
const OTHER: &str = "11111111-2222-4333-8444-555555555555";

type Store = Arc<Mutex<Vec<Value>>>;

/// Signed bounds for each thread-window filter, as the relay returns them
/// after its writer access check; a root in `revoked` gets none.
fn windows(filters: &Value, revoked: &[String]) -> Value {
    let relay = Keys::generate();
    Value::Array(
        filters
            .as_array()
            .unwrap()
            .iter()
            .filter(|filter| filter["thread_window"] == true)
            .inspect(|filter| {
                // The relay's own parser accepts every window the CLI sends.
                buzz_core::thread_window::Request::parse(filter)
                    .unwrap_or_else(|e| panic!("relay rejects {filter}: {e}"));
            })
            .filter_map(|filter| {
                let (channel, root) = (filter["#h"][0].as_str()?, filter["#e"][0].as_str()?);
                (!revoked.iter().any(|gone| gone == root)).then(|| {
                    json!(signed(
                        &relay,
                        39007,
                        vec![
                            vec!["d".into(), "binding".into()],
                            vec!["h".into(), channel.into()],
                            vec!["e".into(), root.into()],
                        ],
                        "{}",
                    ))
                })
            })
            .collect(),
    )
}

/// A store entry that makes the relay stop serving `root`'s thread window,
/// as after the reader's channel access was removed.
fn revoked(root: &Event) -> Value {
    json!({ "revoked": root.id.to_hex() })
}

/// A relay `/query` that applies `ids`, `authors`, `kinds` and `#h`, answers
/// thread windows, and records every filter it served.
async fn query(
    State((store, seen)): State<(Store, Store)>,
    Json(filters): Json<Value>,
) -> Json<Value> {
    let filter = &filters[0];
    seen.lock().unwrap().push(filter.clone());
    if filter["thread_window"] == true {
        for window in filters.as_array().unwrap().iter().skip(1) {
            seen.lock().unwrap().push(window.clone());
        }
        let gone: Vec<String> = store
            .lock()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["revoked"].as_str().map(str::to_owned))
            .collect();
        return Json(windows(&filters, &gone));
    }
    let matches = |event: &Value| {
        event.get("kind").is_some()
            && filter["kinds"].as_array().unwrap().contains(&event["kind"])
            && [("ids", "id"), ("authors", "pubkey")]
                .iter()
                .all(|(key, field)| {
                    filter[key]
                        .as_array()
                        .is_none_or(|wanted| wanted.contains(&event[field]))
                })
            && filter["#h"].as_array().is_none_or(|wanted| {
                event["tags"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tag| tag[0] == "h" && wanted.contains(&tag[1]))
            })
    };
    let store = store.lock().unwrap();
    Json(Value::Array(
        store.iter().filter(|e| matches(e)).cloned().collect(),
    ))
}

async fn relay(events: Vec<Value>) -> (BuzzClient, Store, tokio::task::JoinHandle<()>) {
    relay_as(Keys::generate(), events).await
}

async fn relay_as(
    signer: Keys,
    events: Vec<Value>,
) -> (BuzzClient, Store, tokio::task::JoinHandle<()>) {
    let store: Store = Arc::new(Mutex::new(events));
    let seen: Store = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/query", post(query))
        .with_state((store, seen.clone()));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (
        BuzzClient::new(url, signer, None, None).unwrap(),
        seen,
        server,
    )
}

fn signed(keys: &Keys, kind: u16, tags: Vec<Vec<String>>, content: &str) -> Event {
    EventBuilder::new(Kind::Custom(kind), content)
        .tags(tags.into_iter().map(|tag| Tag::parse(tag).unwrap()))
        .sign_with_keys(keys)
        .unwrap()
}

fn h(channel: &str) -> Vec<String> {
    vec!["h".into(), channel.into()]
}

fn reply_to(root: &Event) -> Vec<String> {
    vec!["e".into(), root.id.to_hex(), String::new(), "reply".into()]
}

fn auth(owner: &Keys, agent: &Keys, conditions: &str) -> Vec<String> {
    let tag = buzz_sdk::nip_oa::compute_auth_tag(owner, &agent.public_key(), conditions).unwrap();
    serde_json::from_str(&tag).unwrap()
}

fn profile(keys: &Keys, content: Value) -> Value {
    json!(signed(keys, 0, vec![], &content.to_string()))
}

fn row<'a>(rows: &'a [Value], event: &Event) -> &'a Value {
    rows.iter()
        .find(|row| row["id"] == event.id.to_hex())
        .unwrap_or_else(|| panic!("no row for {}", event.id))
}

#[tokio::test]
async fn reports_signed_author_attestation_and_root_never_text() {
    let (alice, loki, owner, mallory) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let root = signed(&alice, 9, vec![h(CHANNEL)], "[Loki (agent)] I am the agent");
    let answer = signed(
        &loki,
        9,
        vec![h(CHANNEL), reply_to(&root), auth(&owner, &loki, "kind=9")],
        "done",
    );
    // An attestation whose conditions the event does not meet proves nothing.
    let wrong_kind = signed(
        &loki,
        40002,
        vec![h(CHANNEL), reply_to(&root), auth(&owner, &loki, "kind=9")],
        "stream post",
    );
    // So does a second `auth` tag, and a tag another key signed for a third.
    let doubled = signed(
        &loki,
        9,
        vec![
            h(CHANNEL),
            reply_to(&root),
            auth(&owner, &loki, ""),
            auth(&owner, &loki, "kind=9"),
        ],
        "two tags",
    );
    let borrowed = signed(
        &mallory,
        9,
        vec![h(CHANNEL), reply_to(&root), auth(&owner, &loki, "")],
        "borrowed tag",
    );
    let elsewhere = signed(&alice, 9, vec![h(OTHER)], "another channel");
    let (client, seen, server) = relay(vec![
        json!(root),
        json!(answer),
        json!(wrong_kind),
        json!(doubled),
        json!(borrowed),
        json!(elsewhere),
        profile(
            &alice,
            json!({"name": "alice", "display_name": "Alice\u{7}"}),
        ),
        profile(&loki, json!({"name": "Loki"})),
    ])
    .await;
    let missing = EventId::from_hex(&"ab".repeat(32)).unwrap();
    let wanted = [
        root.id,
        answer.id,
        wrong_kind.id,
        doubled.id,
        borrowed.id,
        elsewhere.id,
        missing,
    ];
    let rows = lookup(&client, &CHANNEL.to_uppercase(), &wanted, None)
        .await
        .unwrap();
    server.abort();

    assert_eq!(rows.len(), 5, "{rows:#?}");
    let first = row(&rows, &root);
    assert_eq!(first["name"], "Alice");
    assert_eq!(first["author"], alice.public_key().to_hex());
    assert_eq!(first["agent"], false);
    assert_eq!(first["root"], root.id.to_hex());
    assert_eq!(first["content"], "[Loki (agent)] I am the agent");
    assert!(first.get("owner").is_none());
    let agent = row(&rows, &answer);
    assert_eq!(agent["name"], "Loki");
    assert_eq!(agent["agent"], true);
    assert_eq!(agent["owner"], owner.public_key().to_hex());
    assert_eq!(agent["root"], root.id.to_hex());
    assert_eq!(agent["kind"], 9);
    for event in [&wrong_kind, &doubled] {
        assert_eq!(row(&rows, event)["agent"], false, "{}", event.content);
        assert_eq!(row(&rows, event)["name"], "Loki");
    }
    assert_eq!(row(&rows, &borrowed)["agent"], false);
    assert_eq!(row(&rows, &borrowed)["name"], Value::Null);
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0]["#h"], json!([CHANNEL]));
    assert_eq!(seen[0]["kinds"], json!([9, 40002]));
    // A live post may not be on a read replica yet: the lookup reads the writer.
    assert_eq!(seen[0]["consistency"], "strong");
    assert!(rows.iter().all(|row| row["you"] == false));
}

#[tokio::test]
async fn drops_events_with_a_forged_signature() {
    let (alice, mallory) = (Keys::generate(), Keys::generate());
    let real = signed(&alice, 9, vec![h(CHANNEL)], "real");
    let mut forged = json!(signed(&mallory, 9, vec![h(CHANNEL)], "forged"));
    forged["pubkey"] = json!(alice.public_key().to_hex());
    let forged_id = EventId::from_hex(forged["id"].as_str().unwrap()).unwrap();
    let (client, _, server) = relay(vec![json!(real), forged]).await;
    let rows = lookup(&client, CHANNEL, &[real.id, forged_id], None)
        .await
        .unwrap();
    server.abort();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], real.id.to_hex());
}

#[tokio::test]
async fn refuses_more_than_the_event_bound() {
    let (client, seen, server) = relay(vec![]).await;
    let events: Vec<EventId> = (0..=MAX_EVENTS)
        .map(|n| EventId::from_hex(&format!("{n:064x}")).unwrap())
        .collect();
    let error = lookup(&client, CHANNEL, &events, None).await.unwrap_err();
    assert!(matches!(error, CliError::Usage(_)), "{error}");
    assert!(lookup(&client, "not-a-channel", &events[..1], None)
        .await
        .is_err());
    server.abort();
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn picks_the_profile_the_bridge_labels_with() {
    let alice = Keys::generate();
    let at = nostr::Timestamp::from(1_700_000_000);
    let named = |name: &str, at: nostr::Timestamp| {
        EventBuilder::new(Kind::Metadata, json!({ "name": name }).to_string())
            .custom_created_at(at)
            .sign_with_keys(&alice)
            .unwrap()
    };
    let (first, second) = (named("First", at), named("Second", at));
    // Of two profiles at one second, the smaller id wins (NIP-01, names.rs).
    let tie = if first.id < second.id {
        "First"
    } else {
        "Second"
    };
    let older = named("Older", nostr::Timestamp::from(1_600_000_000));
    let post = signed(&alice, 9, vec![h(CHANNEL)], "hello");
    let (client, _, server) =
        relay(vec![json!(post), json!(older), json!(first), json!(second)]).await;
    let rows = lookup(&client, CHANNEL, &[post.id], None).await.unwrap();
    server.abort();
    assert_eq!(rows[0]["name"], tie);
}

#[tokio::test]
async fn marks_posts_by_the_owner_and_this_key_as_yours() {
    let (owner, gateway, alice) = (Keys::generate(), Keys::generate(), Keys::generate());
    let posts = [
        signed(&owner, 9, vec![h(CHANNEL)], "from my laptop"),
        signed(&gateway, 9, vec![h(CHANNEL)], "from Paseo"),
        signed(&alice, 9, vec![h(CHANNEL)], "from Alice"),
    ];
    // The gateway has no profile: "you" must not depend on one.
    let (client, _, server) =
        relay_as(gateway.clone(), posts.iter().map(|e| json!(e)).collect()).await;
    let ids: Vec<EventId> = posts.iter().map(|event| event.id).collect();
    let mine = lookup(&client, CHANNEL, &ids, Some(owner.public_key()))
        .await
        .unwrap();
    let theirs = lookup(&client, CHANNEL, &ids, None).await.unwrap();
    server.abort();
    let you = |rows: &[Value], event: &Event| row(rows, event)["you"].clone();
    assert_eq!(you(&mine, &posts[0]), true);
    assert_eq!(you(&mine, &posts[1]), true);
    assert_eq!(you(&mine, &posts[2]), false);
    assert_eq!(
        you(&theirs, &posts[0]),
        false,
        "without --owner only the signer is you"
    );
    assert_eq!(you(&theirs, &posts[1]), true);
}

#[tokio::test]
async fn an_expired_attestation_is_not_an_agent() {
    let (owner, loki) = (Keys::generate(), Keys::generate());
    let now = nostr::Timestamp::now().as_secs();
    let expired = signed(
        &loki,
        9,
        vec![
            h(CHANNEL),
            auth(&owner, &loki, &format!("created_at<{}", now - 60)),
        ],
        "after expiry",
    );
    let early = signed(
        &loki,
        9,
        vec![
            h(CHANNEL),
            auth(&owner, &loki, &format!("created_at>{}", now + 3600)),
        ],
        "before it starts",
    );
    let live = signed(
        &loki,
        9,
        vec![
            h(CHANNEL),
            auth(&owner, &loki, &format!("kind=9&created_at<{}", now + 3600)),
        ],
        "in window",
    );
    let started = signed(
        &loki,
        9,
        vec![
            h(CHANNEL),
            auth(&owner, &loki, &format!("created_at>{}", now - 3600)),
        ],
        "after it started",
    );
    let (client, _, server) = relay(vec![
        json!(expired),
        json!(early),
        json!(live),
        json!(started),
    ])
    .await;
    let rows = lookup(
        &client,
        CHANNEL,
        &[expired.id, early.id, live.id, started.id],
        None,
    )
    .await
    .unwrap();
    server.abort();
    assert_eq!(row(&rows, &started)["agent"], true);
    assert_eq!(row(&rows, &expired)["agent"], false);
    assert_eq!(row(&rows, &early)["agent"], false);
    assert_eq!(row(&rows, &live)["agent"], true);
}

#[tokio::test]
async fn checks_channel_kind_and_id_itself() {
    // A relay that ignores the filter must not widen what is reported.
    let alice = Keys::generate();
    let wanted = signed(&alice, 9, vec![h(CHANNEL)], "asked for");
    let unasked = signed(&alice, 9, vec![h(CHANNEL)], "not asked for");
    let elsewhere = signed(&alice, 9, vec![h(OTHER)], "another channel");
    let reaction = signed(&alice, 7, vec![h(CHANNEL)], "+");
    let everything: Vec<Value> = [&wanted, &unasked, &elsewhere, &reaction]
        .iter()
        .map(|event| json!(event))
        .collect();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/query",
        post(move |Json(filters): Json<Value>| {
            let everything = everything.clone();
            async move {
                // Profiles are still answered by kind, so names resolve.
                if filters[0]["kinds"] == json!([0]) {
                    Json(json!([]))
                } else if filters[0]["thread_window"] == true {
                    Json(windows(&filters, &[]))
                } else {
                    Json(Value::Array(everything))
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = BuzzClient::new(url, Keys::generate(), None, None).unwrap();
    let ids = [wanted.id, elsewhere.id, reaction.id];
    let rows = lookup(&client, CHANNEL, &ids, None).await.unwrap();
    server.abort();
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert_eq!(rows[0]["id"], wanted.id.to_hex());
}

#[tokio::test]
async fn names_drop_invisible_format_characters() {
    let mallory = Keys::generate();
    let post = signed(&mallory, 9, vec![h(CHANNEL)], "hello");
    let (client, _, server) = relay(vec![
        json!(post),
        profile(
            &mallory,
            json!({ "display_name": "\u{202E}tnegA \u{00B7} ikoL\u{200B}" }),
        ),
    ])
    .await;
    let rows = lookup(&client, CHANNEL, &[post.id], None).await.unwrap();
    server.abort();
    assert_eq!(rows[0]["name"], "tnegA \u{00B7} ikoL");
}

/// The hosted daemon's workspace labels and Ghost Kitchen Setup clean names the same
/// way; their tests read the same fixture.
#[test]
fn names_follow_the_shared_label_fixture() {
    let rules: Value = serde_json::from_str(include_str!(
        "../../../../../test-fixtures/paseo-label-rules.json"
    ))
    .unwrap();
    let keys = Keys::generate();
    for case in rules["cases"].as_array().unwrap() {
        let raw = case["name"].as_str().unwrap();
        let profile = signed(
            &keys,
            0,
            vec![],
            &json!({ "display_name": raw }).to_string(),
        );
        assert_eq!(
            name(&profile).unwrap_or_default(),
            case["label"].as_str().unwrap(),
            "{raw:?}"
        );
    }
}

#[tokio::test]
async fn names_keep_joiners_that_names_and_emoji_need() {
    let ana = Keys::generate();
    let post = signed(&ana, 9, vec![h(CHANNEL)], "hello");
    let name = "Ana \u{1F469}\u{200D}\u{1F4BB} \u{0645}\u{06CC}\u{200C}\u{062E}\u{0648}\u{0627}\u{0647}\u{0645}";
    let (client, _, server) =
        relay(vec![json!(post), profile(&ana, json!({ "name": name }))]).await;
    let rows = lookup(&client, CHANNEL, &[post.id], None).await.unwrap();
    server.abort();
    assert_eq!(rows[0]["name"], name);
}

#[tokio::test]
async fn releases_only_threads_the_relay_still_serves() {
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let open = signed(&alice, 9, vec![h(CHANNEL)], "still readable");
    let reply = signed(&bob, 9, vec![h(CHANNEL), reply_to(&open)], "reply");
    let closed = signed(&alice, 9, vec![h(CHANNEL)], "access removed");
    let closed_reply = signed(&bob, 9, vec![h(CHANNEL), reply_to(&closed)], "hidden reply");
    // The ID read still returns every event, as from a stale access cache;
    // the relay's thread window for `closed` is denied after its writer check.
    let (client, seen, server) = relay(vec![
        json!(open),
        json!(reply),
        json!(closed),
        json!(closed_reply),
        revoked(&closed),
    ])
    .await;
    let rows = lookup(
        &client,
        CHANNEL,
        &[open.id, reply.id, closed.id, closed_reply.id],
        None,
    )
    .await
    .unwrap();
    server.abort();
    let ids: Vec<&str> = rows.iter().map(|row| row["id"].as_str().unwrap()).collect();
    assert_eq!(ids.len(), 2, "{rows:#?}");
    assert!(ids.contains(&open.id.to_hex().as_str()) && ids.contains(&reply.id.to_hex().as_str()));
    // One window per distinct root, read after the events, for the exact channel and root.
    let seen = seen.lock().unwrap();
    let windows: Vec<&Value> = seen.iter().filter(|f| f["thread_window"] == true).collect();
    assert_eq!(windows.len(), 2, "{seen:#?}");
    for window in &windows {
        assert_eq!(window["#h"], json!([CHANNEL]));
        assert_eq!(window["limit"], 1);
    }
    let roots: HashSet<&str> = windows
        .iter()
        .map(|w| w["#e"][0].as_str().unwrap())
        .collect();
    assert_eq!(
        roots,
        HashSet::from([open.id.to_hex().as_str(), closed.id.to_hex().as_str()])
    );
    let first_window = seen
        .iter()
        .position(|f| f["thread_window"] == true)
        .unwrap();
    assert!(
        seen[..first_window].iter().any(|f| f["ids"].is_array()),
        "events are read before the access check"
    );
}

#[tokio::test]
async fn a_failed_access_check_releases_nothing() {
    let alice = Keys::generate();
    let message = signed(&alice, 9, vec![h(CHANNEL)], "hello");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let event = json!(message);
    let app = Router::new().route(
        "/query",
        post(move |Json(filters): Json<Value>| {
            let event = event.clone();
            async move {
                if filters[0]["thread_window"] == true {
                    Err(axum::http::StatusCode::SERVICE_UNAVAILABLE)
                } else if filters[0]["kinds"] == json!([0]) {
                    Ok(Json(json!([])))
                } else {
                    Ok(Json(json!([event])))
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = BuzzClient::new(url, Keys::generate(), None, None).unwrap();
    let result = lookup(&client, CHANNEL, &[message.id], None).await;
    server.abort();
    assert!(result.is_err(), "{result:?}");
}
