//! End-to-end tests for repeated membership and channel-setting writes
//! through the `buzz` CLI.
//!
//! The SDK builders sign the same event for the same change in the same
//! second, and the relay answers an event ID it has stored as `duplicate:`
//! without applying it again. Each test makes the same change twice within
//! one second, with the opposite change between, and checks the
//! relay-signed roster or channel metadata afterwards.
//!
//! # Running
//!
//! Start the relay (`./scripts/start-relay-for-tests.sh`), build the CLI,
//! then run:
//!
//! ```text
//! cargo build -p buzz-cli
//! BUZZ_CLI_BIN=$PWD/target/debug/buzz RELAY_URL=ws://localhost:3000 \
//!   cargo test -p buzz-test-client --test e2e_membership_writes -- --ignored
//! ```

use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use buzz_sdk::gateway::Delegation;
use buzz_test_client::BuzzTestClient;
use nostr::{
    Alphabet, Event, EventBuilder, EventId, Filter, Keys, Kind, PublicKey, SingleLetterTag, Tag,
    Timestamp,
};
use serde_json::{json, Value};
use uuid::Uuid;

/// Attempts at fitting one scenario into a single second. Each attempt
/// needs three CLI runs within about 980 ms, so allow for a loaded runner.
const ATTEMPTS: usize = 8;

fn relay_url() -> String {
    std::env::var("RELAY_URL").unwrap_or_else(|_| "ws://localhost:3000".to_string())
}

fn relay_http_url() -> String {
    std::env::var("RELAY_HTTP_URL").unwrap_or_else(|_| "http://localhost:3000".to_string())
}

/// The built CLI. Defaults to the workspace debug build; CI sets
/// `BUZZ_CLI_BIN` to its own profile's binary.
fn cli_bin() -> PathBuf {
    if let Ok(path) = std::env::var("BUZZ_CLI_BIN") {
        return PathBuf::from(path);
    }
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.pop();
    path.pop();
    path.push("target/debug/buzz");
    path
}

/// Run `buzz --format json <args>` as `keys` with only the variables it
/// needs, and return its exit status, stdout JSON and stderr.
async fn buzz(keys: &Keys, args: &[&str]) -> (bool, Value, String) {
    let home = std::env::temp_dir().join(format!("buzz-e2e-membership-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&home).expect("create CLI home");
    let output = tokio::time::timeout(
        Duration::from_secs(60),
        tokio::process::Command::new(cli_bin())
            .args(["--format", "json"])
            .args(args)
            .env_clear()
            .env("HOME", &home)
            .env("BUZZ_RELAY_URL", relay_http_url())
            .env("BUZZ_PRIVATE_KEY", keys.secret_key().to_secret_hex())
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("CLI finished within 60 s")
    .unwrap_or_else(|e| {
        panic!(
            "run {} (build buzz-cli or set BUZZ_CLI_BIN): {e}",
            cli_bin().display()
        )
    });
    std::fs::remove_dir_all(&home).ok();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value = serde_json::from_str(&stdout).unwrap_or(Value::Null);
    (output.status.success(), value, stderr)
}

/// Run a write command that must succeed, and return the event ID it reports.
async fn write(keys: &Keys, args: &[&str]) -> Option<EventId> {
    let (ok, value, stderr) = buzz(keys, args).await;
    assert!(ok, "buzz {args:?} failed: {value} {stderr}");
    value["event_id"]
        .as_str()
        .map(|id| EventId::from_hex(id).expect("event ID"))
}

/// Wait until just after the next second boundary, so a short sequence of
/// commands runs within one second.
async fn start_of_second() {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let left = Duration::from_secs(1) - Duration::from_nanos(u64::from(now.subsec_nanos()));
    tokio::time::sleep(left + Duration::from_millis(20)).await;
}

/// The `created_at` of each stored event, read back from the relay.
async fn created_at(reader: &Keys, ids: &[EventId]) -> Vec<u64> {
    let mut ws = BuzzTestClient::connect(&relay_url(), reader)
        .await
        .expect("connect");
    let sid = format!("membership-{}", Uuid::new_v4());
    ws.subscribe(
        &sid,
        vec![Filter::new()
            .kinds([9000, 9001, 9002, 9021, 9022].map(Kind::Custom))
            .ids(ids.iter().copied())],
    )
    .await
    .expect("subscribe");
    let events = ws
        .collect_until_eose(&sid, Duration::from_secs(5))
        .await
        .expect("EOSE");
    ws.disconnect().await.ok();
    ids.iter()
        .map(|id| {
            events
                .iter()
                .find(|event| event.id == *id)
                .unwrap_or_else(|| panic!("event {id} is not stored"))
                .created_at
                .as_secs()
        })
        .collect()
}

/// The role `key` holds in the relay-signed roster, if it is listed.
async fn role(reader: &Keys, channel: &str, key: &PublicKey) -> Option<String> {
    let mut ws = BuzzTestClient::connect(&relay_url(), reader)
        .await
        .expect("connect");
    let sid = format!("roster-{}", Uuid::new_v4());
    ws.subscribe(
        &sid,
        vec![Filter::new()
            .kind(Kind::Custom(39002))
            .custom_tags(SingleLetterTag::lowercase(Alphabet::D), [channel])],
    )
    .await
    .expect("subscribe roster");
    let rosters = ws
        .collect_until_eose(&sid, Duration::from_secs(5))
        .await
        .expect("roster EOSE");
    ws.disconnect().await.ok();
    rosters
        .iter()
        .max_by_key(|event| event.created_at)
        .and_then(|event| {
            event.tags.iter().find_map(|tag| {
                let tag = tag.as_slice();
                (tag.len() >= 4 && tag[0] == "p" && tag[1] == key.to_hex()).then(|| tag[3].clone())
            })
        })
}

/// Run `scenario` from the start of a second until its writes land in one
/// second, and return their event IDs. Each attempt must leave the same
/// state behind, so a retry starts where the last attempt ended.
async fn in_one_second<F, Fut>(reader: &Keys, mut scenario: F) -> Vec<EventId>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Vec<EventId>>,
{
    for _ in 0..ATTEMPTS {
        start_of_second().await;
        let ids = scenario().await;
        let seconds = created_at(reader, &ids).await;
        if seconds.iter().all(|second| *second == seconds[0]) {
            return ids;
        }
    }
    panic!("the writes never fit in one second in {ATTEMPTS} attempts");
}

fn assert_distinct(ids: &[EventId]) {
    let mut unique = ids.to_vec();
    unique.sort();
    unique.dedup();
    assert_eq!(
        unique.len(),
        ids.len(),
        "every write is a new event: {ids:?}"
    );
}

async fn create_channel(owner: &Keys) -> String {
    let (ok, value, stderr) = buzz(
        owner,
        &[
            "channels",
            "create",
            "--name",
            &format!("membership-e2e-{}", Uuid::new_v4()),
            "--type",
            "stream",
            "--visibility",
            "open",
        ],
    )
    .await;
    assert!(ok, "create channel: {value} {stderr}");
    value["channel_id"]
        .as_str()
        .or_else(|| value["id"].as_str())
        .unwrap_or_else(|| panic!("no channel ID: {value}"))
        .to_owned()
}

/// `channels add-member`, `remove-member`, `add-member` in one second leaves
/// the member in the channel, and the reverse leaves it out.
#[tokio::test]
#[ignore]
async fn channels_add_and_remove_repeated_within_one_second_apply() {
    let owner = Keys::generate();
    let member = Keys::generate().public_key().to_hex();
    let channel = create_channel(&owner).await;
    let add: &[&str] = &[
        "channels",
        "add-member",
        "--channel",
        &channel,
        "--pubkey",
        &member,
    ];
    let remove: &[&str] = &[
        "channels",
        "remove-member",
        "--channel",
        &channel,
        "--pubkey",
        &member,
    ];
    let signer = &owner;

    let ids = in_one_second(signer, || async move {
        let first = write(signer, add).await.expect("add event");
        let second = write(signer, remove).await.expect("remove event");
        let third = write(signer, add).await.expect("add event");
        vec![first, second, third]
    })
    .await;
    assert_distinct(&ids);
    let key = PublicKey::from_hex(&member).unwrap();
    assert_eq!(
        role(&owner, &channel, &key).await.as_deref(),
        Some("member")
    );

    let ids = in_one_second(signer, || async move {
        let first = write(signer, remove).await.expect("remove event");
        let second = write(signer, add).await.expect("add event");
        let third = write(signer, remove).await.expect("remove event");
        vec![first, second, third]
    })
    .await;
    assert_distinct(&ids);
    assert_eq!(role(&owner, &channel, &key).await, None);
}

/// `channels join`, `leave`, `join` in one second leaves the person in the
/// channel, and the reverse leaves them out.
#[tokio::test]
#[ignore]
async fn channels_join_and_leave_repeated_within_one_second_apply() {
    let owner = Keys::generate();
    let person = Keys::generate();
    let channel = create_channel(&owner).await;
    let join: &[&str] = &["channels", "join", "--channel", &channel];
    let leave: &[&str] = &["channels", "leave", "--channel", &channel];
    let signer = &person;

    let ids = in_one_second(signer, || async move {
        let first = write(signer, join).await.expect("join event");
        let second = write(signer, leave).await.expect("leave event");
        let third = write(signer, join).await.expect("join event");
        vec![first, second, third]
    })
    .await;
    assert_distinct(&ids);
    let key = person.public_key();
    assert!(role(&owner, &channel, &key).await.is_some(), "joined");

    let ids = in_one_second(signer, || async move {
        let first = write(signer, leave).await.expect("leave event");
        let second = write(signer, join).await.expect("join event");
        let third = write(signer, leave).await.expect("leave event");
        vec![first, second, third]
    })
    .await;
    assert_distinct(&ids);
    assert_eq!(role(&owner, &channel, &key).await, None);
}

/// The newest relay-signed kind:39000 metadata of `channel`.
async fn metadata(reader: &Keys, channel: &str) -> Event {
    let mut ws = BuzzTestClient::connect(&relay_url(), reader)
        .await
        .expect("connect");
    let sid = format!("metadata-{}", Uuid::new_v4());
    ws.subscribe(
        &sid,
        vec![Filter::new()
            .kind(Kind::Custom(39000))
            .custom_tags(SingleLetterTag::lowercase(Alphabet::D), [channel])],
    )
    .await
    .expect("subscribe metadata");
    let events = ws
        .collect_until_eose(&sid, Duration::from_secs(5))
        .await
        .expect("metadata EOSE");
    ws.disconnect().await.ok();
    events
        .into_iter()
        .max_by_key(|event| event.created_at)
        .expect("channel metadata")
}

async fn archived(reader: &Keys, channel: &str) -> bool {
    metadata(reader, channel)
        .await
        .tags
        .iter()
        .any(|tag| tag.as_slice() == ["archived", "true"])
}

async fn channel_name(reader: &Keys, channel: &str) -> String {
    metadata(reader, channel)
        .await
        .tags
        .iter()
        .find_map(|tag| {
            let tag = tag.as_slice();
            (tag.len() >= 2 && tag[0] == "name").then(|| tag[1].clone())
        })
        .expect("channel name")
}

/// Run three writes from the start of a second until they land in one
/// second, and return their event IDs. `reset` restores the starting state
/// after an attempt that spread over two seconds.
async fn three_in_one_second(signer: &Keys, writes: [&[&str]; 3], reset: &[&str]) -> Vec<EventId> {
    for attempt in 1..=ATTEMPTS {
        start_of_second().await;
        let mut ids = Vec::new();
        for args in writes {
            ids.push(write(signer, args).await.expect("event ID"));
        }
        let seconds = created_at(signer, &ids).await;
        if seconds.iter().all(|second| *second == seconds[0]) {
            return ids;
        }
        assert!(attempt < ATTEMPTS, "the writes never fit in one second");
        write(signer, reset).await;
    }
    unreachable!()
}

/// `channels archive`, `unarchive`, `archive` in one second leaves the
/// channel archived, and the reverse leaves it unarchived.
#[tokio::test]
#[ignore]
async fn channels_archive_and_unarchive_repeated_within_one_second_apply() {
    let owner = Keys::generate();
    let channel = create_channel(&owner).await;
    let archive: &[&str] = &["channels", "archive", "--channel", &channel];
    let unarchive: &[&str] = &["channels", "unarchive", "--channel", &channel];

    let ids = three_in_one_second(&owner, [archive, unarchive, archive], unarchive).await;
    assert_distinct(&ids);
    assert!(archived(&owner, &channel).await, "archived");

    let ids = three_in_one_second(&owner, [unarchive, archive, unarchive], archive).await;
    assert_distinct(&ids);
    assert!(!archived(&owner, &channel).await, "unarchived");
}

/// `channels update --name` back and forth in one second leaves the last
/// name.
#[tokio::test]
#[ignore]
async fn channels_rename_repeated_within_one_second_applies() {
    let owner = Keys::generate();
    let channel = create_channel(&owner).await;
    let suffix = Uuid::new_v4().simple().to_string();
    let (first, second) = (format!("first-{suffix}"), format!("second-{suffix}"));
    let rename = |name: &str| {
        vec![
            "channels".to_owned(),
            "update".to_owned(),
            "--channel".to_owned(),
            channel.clone(),
            "--name".to_owned(),
            name.to_owned(),
        ]
    };
    let (to_first, to_second) = (rename(&first), rename(&second));
    let to_first: Vec<&str> = to_first.iter().map(String::as_str).collect();
    let to_second: Vec<&str> = to_second.iter().map(String::as_str).collect();
    write(&owner, &to_first).await;

    let ids = three_in_one_second(&owner, [&to_second, &to_first, &to_second], &to_first).await;
    assert_distinct(&ids);
    assert_eq!(channel_name(&owner, &channel).await, second);
}

/// Submit through the HTTP bridge; the relay must accept it.
async fn accepted(event: Event, what: &str) {
    let response = reqwest::Client::new()
        .post(format!("{}/events", relay_http_url()))
        .header("X-Pubkey", event.pubkey.to_hex())
        .header("Content-Type", "application/json")
        .body(serde_json::to_string(&event).unwrap())
        .send()
        .await
        .expect("submit event");
    let body: Value = response.json().await.unwrap_or(Value::Null);
    assert!(
        body["accepted"] == true
            && !body["message"]
                .as_str()
                .unwrap_or_default()
                .starts_with("duplicate"),
        "{what}: {body}"
    );
}

/// The owner's kind:9000 events that add `key`, newest first.
async fn adds(owner: &Keys, key: &PublicKey) -> Vec<Event> {
    let mut ws = BuzzTestClient::connect(&relay_url(), owner)
        .await
        .expect("connect");
    let sid = format!("adds-{}", Uuid::new_v4());
    ws.subscribe(
        &sid,
        vec![Filter::new()
            .kind(Kind::Custom(9000))
            .author(owner.public_key())
            .custom_tags(SingleLetterTag::lowercase(Alphabet::P), [key.to_hex()])],
    )
    .await
    .expect("subscribe adds");
    let mut events = ws
        .collect_until_eose(&sid, Duration::from_secs(5))
        .await
        .expect("adds EOSE");
    ws.disconnect().await.ok();
    events.sort_by_key(|event| std::cmp::Reverse(event.created_at));
    events
}

/// Prepare workspace adds the agent again after a removal, even when the
/// earlier add was in the same second.
#[tokio::test]
#[ignore]
async fn workspace_prepare_adds_again_after_a_removal_in_the_same_second() {
    let owner = Keys::generate();
    let agent = Keys::generate();
    let gateway = Keys::generate();
    let auth: Vec<String> = serde_json::from_str(
        &buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap(),
    )
    .unwrap();
    accepted(
        EventBuilder::new(Kind::Metadata, json!({"name": "Prepared"}).to_string())
            .tags([Tag::parse(auth.iter().map(String::as_str)).unwrap()])
            .sign_with_keys(&agent)
            .unwrap(),
        "agent profile",
    )
    .await;
    let now = Timestamp::now().as_secs();
    accepted(
        Delegation::grant(gateway.public_key(), now + 86_400, now)
            .unwrap()
            .sign_with_keys(&owner)
            .unwrap(),
        "gateway delegation",
    )
    .await;
    let channel = create_channel(&owner).await;
    let (agent_hex, gateway_hex) = (agent.public_key().to_hex(), gateway.public_key().to_hex());
    let slug = format!("ws-{}", &Uuid::new_v4().simple().to_string()[..8]);
    let (ok, value, stderr) = buzz(
        &owner,
        &[
            "paseo",
            "workspace",
            "create",
            "--slug",
            &slug,
            "--channel",
            &channel,
            "--gateway",
            &gateway_hex,
            "--agent",
            &agent_hex,
        ],
    )
    .await;
    assert!(ok, "workspace create: {value} {stderr}");
    let key = agent.public_key();
    assert_eq!(
        role(&owner, &channel, &key).await.as_deref(),
        Some("member")
    );
    let prepare = [
        "paseo",
        "workspace",
        "prepare",
        "--slug",
        &slug,
        "--channel",
        &channel,
        "--gateway",
        &gateway_hex,
        "--agent",
        &agent_hex,
    ];
    let remove = [
        "channels",
        "remove-member",
        "--channel",
        &channel,
        "--pubkey",
        &agent_hex,
    ];
    write(&owner, &remove).await;

    // Prepare adds it, a removal follows, and prepare adds it again: both
    // adds in one second.
    for attempt in 1..=ATTEMPTS {
        start_of_second().await;
        let (ok, value, stderr) = buzz(&owner, &prepare).await;
        assert!(ok, "first prepare: {value} {stderr}");
        write(&owner, &remove).await;
        let (ok, value, stderr) = buzz(&owner, &prepare).await;
        assert!(ok, "prepare after a removal: {value} {stderr}");
        assert_eq!(
            role(&owner, &channel, &key).await.as_deref(),
            Some("member")
        );
        let latest = adds(&owner, &key).await;
        assert!(latest.len() >= 2, "both adds are stored: {latest:?}");
        if latest[0].created_at == latest[1].created_at {
            assert_ne!(latest[0].id, latest[1].id);
            return;
        }
        assert!(attempt < ATTEMPTS, "the adds never fit in one second");
        write(&owner, &remove).await;
    }
}
