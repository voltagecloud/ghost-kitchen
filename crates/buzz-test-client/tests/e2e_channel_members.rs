//! End-to-end tests for `buzz paseo channel-members show` and `set` against
//! a real relay.
//!
//! Every test runs the built `buzz` binary with throwaway keys. People join
//! the relay's community through a real invite claim, so the relay itself
//! publishes the signed community member list the CLI reads. Each refusal is
//! checked twice where the relay decides it: the reason code the CLI
//! reports, and the relay text it was derived from, so a change to either
//! side fails here.
//!
//! # Running
//!
//! Start the relay (`./scripts/start-relay-for-tests.sh`), build the CLI,
//! then run:
//!
//! ```text
//! cargo build -p buzz-cli
//! BUZZ_CLI_BIN=$PWD/target/debug/buzz RELAY_URL=ws://localhost:3000 \
//!   cargo test -p buzz-test-client --test e2e_channel_members -- --ignored
//! ```
//!
//! Seeding the relay owner that mints invites needs the relay's database
//! (`DATABASE_URL`, default `postgres://buzz:buzz_dev@localhost:5432/buzz`).

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use buzz_sdk::gateway::Delegation;
use buzz_test_client::BuzzTestClient;
use nostr::{
    Alphabet, Event, EventBuilder, Filter, Keys, Kind, PublicKey, SingleLetterTag, Tag, Timestamp,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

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

/// Run `buzz --format json paseo channel-members <args>` as `owner` with
/// only the variables it needs, and return its exit status and stdout JSON.
async fn cli(owner: &Keys, args: &[&str], stdin: Option<&Value>) -> (bool, Value, String) {
    let home = std::env::temp_dir().join(format!("buzz-e2e-channel-members-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&home).expect("create CLI home");
    let mut command = tokio::process::Command::new(cli_bin());
    command
        .args(["--format", "json", "paseo", "channel-members"])
        .args(args)
        .env_clear()
        .env("HOME", &home)
        .env("BUZZ_RELAY_URL", relay_http_url())
        .env("BUZZ_PRIVATE_KEY", owner.secret_key().to_secret_hex())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().unwrap_or_else(|e| {
        panic!(
            "run {} (build buzz-cli or set BUZZ_CLI_BIN): {e}",
            cli_bin().display()
        )
    });
    let input = stdin.map(Value::to_string).unwrap_or_default();
    let mut pipe = child.stdin.take().expect("CLI stdin");
    tokio::io::AsyncWriteExt::write_all(&mut pipe, input.as_bytes())
        .await
        .expect("write CLI stdin");
    drop(pipe);
    let output = tokio::time::timeout(Duration::from_secs(60), child.wait_with_output())
        .await
        .expect("CLI finished within 60 s")
        .expect("CLI output");
    std::fs::remove_dir_all(&home).ok();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("CLI stdout is not JSON ({e}): {stdout}\nstderr: {stderr}"));
    (output.status.success(), value, stderr)
}

async fn show(owner: &Keys) -> Value {
    let (ok, snapshot, stderr) = cli(owner, &["show"], None).await;
    assert!(ok, "show failed: {stderr}");
    snapshot
}

/// Apply one change and return its result.
async fn set_one(owner: &Keys, channel: &str, key: &PublicKey, role: &str) -> Value {
    let input = json!({"changes": [{"channel_id": channel, "pubkey": key.to_hex(), "role": role}]});
    let (ok, report, stderr) = cli(owner, &["set"], Some(&input)).await;
    let result = report["results"]
        .as_array()
        .and_then(|results| results.first())
        .unwrap_or_else(|| panic!("set report without results: {report}\nstderr: {stderr}"))
        .clone();
    assert_eq!(
        ok, result["ok"],
        "exit status must match the result: {report}"
    );
    result
}

/// Assert that a change reached `role` with exactly this write.
fn assert_done(result: &Value, role: &str, write: Option<&str>) {
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["confirmed"], role, "{result}");
    assert_eq!(result["write"], json!(write), "{result}");
    assert_eq!(result["reason"], Value::Null, "{result}");
}

/// Assert that the CLI refused a change without sending anything.
fn assert_refused_locally(result: &Value, reason: &str) {
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(result["reason"], reason, "{result}");
    assert_eq!(
        result["write"],
        Value::Null,
        "nothing may be sent: {result}"
    );
}

/// Assert that the relay refused a sent write with `reason`, and that the
/// relay's own text, which the CLI reports as `detail`, contains `relay_text`.
fn assert_refused_by_relay(result: &Value, reason: &str, relay_text: &str) {
    println!("refused as {}: {}", result["reason"], result["detail"]);
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(result["reason"], reason, "{result}");
    assert!(result["write"].is_string(), "a write was sent: {result}");
    assert!(
        result["detail"]
            .as_str()
            .is_some_and(|d| d.contains(relay_text)),
        "relay text {relay_text:?} missing: {result}"
    );
}

/// Submit through the HTTP bridge and return the relay's (accepted, message).
async fn submit(event: &Event) -> (bool, String) {
    let response = reqwest::Client::new()
        .post(format!("{}/events", relay_http_url()))
        .header("X-Pubkey", event.pubkey.to_hex())
        .header("Content-Type", "application/json")
        .body(serde_json::to_string(event).unwrap())
        .send()
        .await
        .expect("submit event");
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    match serde_json::from_str::<Value>(&text) {
        Ok(body) if status.is_success() => (
            body["accepted"].as_bool().unwrap_or(false),
            body["message"].as_str().unwrap_or_default().to_owned(),
        ),
        _ => (false, text),
    }
}

async fn accepted(event: Event, what: &str) {
    let (ok, message) = submit(&event).await;
    assert!(ok && !message.starts_with("duplicate"), "{what}: {message}");
}

/// The relay's text for an event this host never sends on a fresh read,
/// submitted directly.
async fn refusal_text(event: Event) -> String {
    let (ok, message) = submit(&event).await;
    println!("relay refused kind {}: {message}", event.kind.as_u16());
    assert!(!ok, "the relay accepted an event it must refuse: {message}");
    message
}

fn tags(values: &[&[&str]]) -> Vec<Tag> {
    values
        .iter()
        .map(|tag| Tag::parse(tag.iter().copied()).unwrap())
        .collect()
}

fn nonce() -> String {
    Uuid::new_v4().to_string()
}

/// Create a stream channel owned by `creator` and return its ID.
async fn create_channel(creator: &Keys, visibility: &str) -> String {
    let id = Uuid::new_v4().to_string();
    let event = EventBuilder::new(Kind::Custom(9007), "")
        .tags(tags(&[
            &["h", &id],
            &["name", &format!("channel-members-e2e-{id}")],
            &["channel_type", "stream"],
            &["visibility", visibility],
        ]))
        .sign_with_keys(creator)
        .unwrap();
    accepted(event, "create channel").await;
    id
}

fn put_event(signer: &Keys, channel: &str, member: &PublicKey, role: &str) -> Event {
    EventBuilder::new(Kind::Custom(9000), "")
        .allow_self_tagging()
        .tags(tags(&[
            &["h", channel],
            &["p", &member.to_hex()],
            &["role", role],
            &["nonce", &nonce()],
        ]))
        .sign_with_keys(signer)
        .unwrap()
}

async fn put_member(signer: &Keys, channel: &str, member: &PublicKey, role: &str) {
    accepted(put_event(signer, channel, member, role), "add member").await;
}

async fn archive(owner: &Keys, channel: &str) {
    accepted(
        buzz_sdk::build_archive(channel.parse().unwrap())
            .unwrap()
            .sign_with_keys(owner)
            .unwrap(),
        "archive channel",
    )
    .await;
}

async fn profile(keys: &Keys, name: &str) {
    let event = EventBuilder::new(Kind::Metadata, json!({ "name": name }).to_string())
        .sign_with_keys(keys)
        .unwrap();
    accepted(event, "profile").await;
}

/// A key whose kind:0 attests `owner`, as a running agent's does.
async fn agent_of(owner: &Keys, name: &str) -> Keys {
    let agent = Keys::generate();
    let auth = buzz_sdk::nip_oa::compute_auth_tag(owner, &agent.public_key(), "").unwrap();
    let auth: Vec<String> = serde_json::from_str(&auth).unwrap();
    let event = EventBuilder::new(Kind::Metadata, json!({ "name": name }).to_string())
        .tags([Tag::parse(auth.iter().map(String::as_str)).unwrap()])
        .sign_with_keys(&agent)
        .unwrap();
    accepted(event, "agent profile").await;
    agent
}

/// A gateway `owner` delegated to. It has a plain profile, like a daemon's.
async fn gateway_of(owner: &Keys, name: &str) -> Keys {
    let gateway = Keys::generate();
    profile(&gateway, name).await;
    let now = Timestamp::now().as_secs();
    accepted(
        Delegation::grant(gateway.public_key(), now + 86_400, now)
            .unwrap()
            .sign_with_keys(owner)
            .unwrap(),
        "gateway delegation",
    )
    .await;
    gateway
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn nip98_post_header(keys: &Keys, url: &str, body: &str) -> String {
    let event = EventBuilder::new(Kind::Custom(27_235), "")
        .tags(tags(&[
            &["u", url],
            &["method", "POST"],
            &["payload", &sha256_hex(body.as_bytes())],
            &["nonce", &nonce()],
        ]))
        .sign_with_keys(keys)
        .unwrap();
    format!(
        "Nostr {}",
        BASE64.encode(serde_json::to_string(&event).unwrap())
    )
}

async fn invite_post(keys: &Keys, path: &str, body: &str) -> Value {
    let url = format!("{}{}", relay_http_url(), path);
    let response = reqwest::Client::new()
        .post(&url)
        .header("Authorization", nip98_post_header(keys, &url, body))
        .header("Content-Type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .unwrap_or_else(|e| panic!("POST {path}: {e}"));
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    assert!(status.is_success(), "POST {path}: {status} {text}");
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("POST {path} JSON ({e}): {text}"))
}

/// A relay owner who mints invites, seeded the way `e2e_relay` seeds one.
async fn relay_owner() -> Keys {
    let keys = Keys::generate();
    let url = url::Url::parse(&relay_http_url()).unwrap();
    let host = &url[url::Position::BeforeHost..url::Position::AfterPort];
    let database_url = std::env::var("DATABASE_URL").unwrap_or_else(|_| {
        "postgres://buzz:buzz_dev@localhost:5432/buzz".to_string() // sadscan:disable np.postgres.1
    });
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await
        .expect("connect to e2e Postgres");
    sqlx::query(
        "INSERT INTO relay_members (community_id, pubkey, role, added_by) \
         SELECT id, $2, 'owner', NULL FROM communities WHERE lower(host) = lower($1) \
         ON CONFLICT (community_id, pubkey) DO UPDATE SET role = 'owner', updated_at = now()",
    )
    .bind(host)
    .bind(keys.public_key().to_hex())
    .execute(&pool)
    .await
    .expect("seed relay owner");
    keys
}

/// Admit `keys` to the community through a real invite claim, which makes
/// the relay rewrite its signed community member list.
async fn admit(inviter: &Keys, keys: &Keys) {
    let code = invite_post(inviter, "/api/invites", "{}").await["code"]
        .as_str()
        .expect("invite code")
        .to_owned();
    let claim = invite_post(
        keys,
        "/api/invites/claim",
        &json!({ "code": code }).to_string(),
    )
    .await;
    assert_eq!(claim["status"], "joined", "{claim}");
}

/// A person with a plain profile, admitted to the community.
async fn person(inviter: &Keys, name: &str) -> Keys {
    let keys = Keys::generate();
    admit(inviter, &keys).await;
    profile(&keys, name).await;
    keys
}

/// The roles the relay-signed roster of `channel` gives each key, read
/// without the CLI.
async fn roster(reader: &Keys, channel: &str) -> Vec<(String, String)> {
    let mut ws = BuzzTestClient::connect(&relay_url(), reader)
        .await
        .expect("connect reader");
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
        .map(|event| {
            event
                .tags
                .iter()
                .filter_map(|tag| {
                    let tag = tag.as_slice();
                    (tag.len() >= 4 && tag[0] == "p").then(|| (tag[1].clone(), tag[3].clone()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn role_of(roster: &[(String, String)], key: &PublicKey) -> Option<String> {
    roster
        .iter()
        .find(|(member, _)| *member == key.to_hex())
        .map(|(_, role)| role.clone())
}

/// The kind:9 messages `reader` can read in `channel`.
async fn readable_messages(reader: &Keys, channel: &str) -> Vec<String> {
    let mut ws = BuzzTestClient::connect(&relay_url(), reader)
        .await
        .expect("connect reader");
    let sid = format!("messages-{}", Uuid::new_v4());
    ws.subscribe(
        &sid,
        vec![Filter::new()
            .kind(Kind::Custom(9))
            .custom_tags(SingleLetterTag::lowercase(Alphabet::H), [channel])],
    )
    .await
    .expect("subscribe messages");
    let messages = ws
        .collect_until_eose(&sid, Duration::from_secs(5))
        .await
        .unwrap_or_default();
    ws.disconnect().await.ok();
    messages.into_iter().map(|event| event.content).collect()
}

fn identity<'a>(snapshot: &'a Value, key: &PublicKey) -> &'a Value {
    snapshot["identities"]
        .as_array()
        .and_then(|all| all.iter().find(|i| i["pubkey"] == json!(key.to_hex())))
        .unwrap_or_else(|| panic!("no identity for {}: {snapshot}", key.to_hex()))
}

fn channel_view<'a>(snapshot: &'a Value, channel: &str) -> &'a Value {
    snapshot["channels"]
        .as_array()
        .and_then(|all| all.iter().find(|c| c["channel_id"] == channel))
        .unwrap_or_else(|| panic!("channel {channel} not listed: {snapshot}"))
}

fn in_community(snapshot: &Value, key: &PublicKey) -> bool {
    assert_eq!(snapshot["community_known"], true, "{snapshot}");
    identity(snapshot, key)["community"] == true
}

/// `show` groups a channel's members by what they are, labels other owners'
/// agents and gateways with their owner, and lists two people who share a
/// name as two keys.
#[tokio::test]
#[ignore]
async fn show_classes_every_member_and_keeps_same_named_people_apart() {
    let inviter = relay_owner().await;
    let owner = person(&inviter, "Owner").await;
    let other = person(&inviter, "Other owner").await;
    let alice = person(&inviter, "Alice").await;
    let brokkr_one = person(&inviter, "Brokkr").await;
    let brokkr_two = person(&inviter, "Brokkr").await;
    let own_agent = agent_of(&owner, "Own agent").await;
    let own_gateway = gateway_of(&owner, "Own gateway").await;
    let their_agent = agent_of(&other, "Their agent").await;
    let their_gateway = gateway_of(&other, "Their gateway").await;
    // An agent admitted to the community is still an agent.
    admit(&inviter, &their_agent).await;

    let team = create_channel(&owner, "private").await;
    let ops = create_channel(&owner, "open").await;
    for (key, role) in [
        (alice.public_key(), "member"),
        (brokkr_one.public_key(), "admin"),
        (own_agent.public_key(), "member"),
        (own_gateway.public_key(), "member"),
        (their_agent.public_key(), "member"),
        (their_gateway.public_key(), "member"),
    ] {
        put_member(&owner, &team, &key, role).await;
    }
    put_member(&owner, &ops, &brokkr_two.public_key(), "member").await;

    let snapshot = show(&owner).await;
    assert_eq!(snapshot["owner"], json!(owner.public_key().to_hex()));
    let view = channel_view(&snapshot, &team);
    assert_eq!(view["role"], "owner");
    assert_eq!(view["private"], true);
    let mut members: Vec<(String, String)> = view["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["pubkey"].as_str().unwrap().to_owned(),
                m["role"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    members.sort();
    let mut expected: Vec<(String, String)> = [
        (owner.public_key(), "owner"),
        (alice.public_key(), "member"),
        (brokkr_one.public_key(), "admin"),
        (own_agent.public_key(), "member"),
        (own_gateway.public_key(), "member"),
        (their_agent.public_key(), "member"),
        (their_gateway.public_key(), "member"),
    ]
    .iter()
    .map(|(key, role)| (key.to_hex(), (*role).to_owned()))
    .collect();
    expected.sort();
    assert_eq!(members, expected, "{snapshot}");

    for (key, class, owned_by) in [
        (owner.public_key(), "self", None),
        (alice.public_key(), "person", None),
        (
            own_agent.public_key(),
            "own_agent",
            Some(owner.public_key()),
        ),
        (
            own_gateway.public_key(),
            "own_gateway",
            Some(owner.public_key()),
        ),
        (their_agent.public_key(), "agent", Some(other.public_key())),
        (
            their_gateway.public_key(),
            "gateway",
            Some(other.public_key()),
        ),
    ] {
        let found = identity(&snapshot, &key);
        assert_eq!(found["class"], class, "{found}");
        match owned_by {
            Some(owner) => assert_eq!(found["owner"], json!(owner.to_hex()), "{found}"),
            None => assert!(found.get("owner").is_none(), "{found}"),
        }
    }
    assert_eq!(
        identity(&snapshot, &other.public_key())["name"],
        "Other owner"
    );

    // Two people named Brokkr: two identities, two keys, both candidates,
    // told apart by the channels they are already in.
    let one = identity(&snapshot, &brokkr_one.public_key());
    let two = identity(&snapshot, &brokkr_two.public_key());
    assert_eq!(
        (&one["name"], &two["name"]),
        (&json!("Brokkr"), &json!("Brokkr"))
    );
    assert_eq!(
        (&one["class"], &two["class"]),
        (&json!("person"), &json!("person"))
    );
    assert!(
        in_community(&snapshot, &brokkr_one.public_key()),
        "{snapshot}"
    );
    assert!(
        in_community(&snapshot, &brokkr_two.public_key()),
        "{snapshot}"
    );
    let ops_members = channel_view(&snapshot, &ops)["members"].to_string();
    assert!(ops_members.contains(&brokkr_two.public_key().to_hex()));
    assert!(!ops_members.contains(&brokkr_one.public_key().to_hex()));
    assert!(in_community(&snapshot, &their_agent.public_key()));

    // A channel where the owner is only a guest is not listed.
    let guest_only = create_channel(&other, "open").await;
    put_member(&other, &guest_only, &owner.public_key(), "guest").await;
    let snapshot = show(&owner).await;
    assert!(
        !snapshot["channels"].to_string().contains(&guest_only),
        "{snapshot}"
    );
}

/// Add, promote, demote and remove one person, each confirmed by the relay's
/// roster, and only the person named by key when two share a name. A person
/// added to a private channel reads its earlier messages.
#[tokio::test]
#[ignore]
async fn add_promote_demote_and_remove_a_person() {
    let inviter = relay_owner().await;
    let owner = person(&inviter, "Owner").await;
    let brokkr_one = person(&inviter, "Brokkr").await;
    let brokkr_two = person(&inviter, "Brokkr").await;
    let team = create_channel(&owner, "private").await;
    let earlier = format!("before Brokkr joined {}", nonce());
    accepted(
        EventBuilder::new(Kind::Custom(9), &earlier)
            .tags(tags(&[&["h", &team]]))
            .sign_with_keys(&owner)
            .unwrap(),
        "earlier message",
    )
    .await;
    assert!(
        !readable_messages(&brokkr_one, &team)
            .await
            .contains(&earlier),
        "a non-member reads a private channel"
    );

    let one = brokkr_one.public_key();
    let result = set_one(&owner, &team, &one, "member").await;
    assert_done(&result, "member", Some("member"));
    let roster_now = roster(&owner, &team).await;
    assert_eq!(role_of(&roster_now, &one).as_deref(), Some("member"));
    assert_eq!(role_of(&roster_now, &brokkr_two.public_key()), None);
    assert!(
        readable_messages(&brokkr_one, &team)
            .await
            .contains(&earlier),
        "the relay hides a private channel's earlier messages from a new member"
    );

    assert_done(
        &set_one(&owner, &team, &one, "admin").await,
        "admin",
        Some("admin"),
    );
    assert_eq!(
        role_of(&roster(&owner, &team).await, &one).as_deref(),
        Some("admin")
    );
    assert_done(
        &set_one(&owner, &team, &one, "member").await,
        "member",
        Some("member"),
    );
    assert_eq!(
        role_of(&roster(&owner, &team).await, &one).as_deref(),
        Some("member")
    );
    // Asking for the role a person holds sends nothing.
    assert_done(
        &set_one(&owner, &team, &one, "member").await,
        "member",
        None,
    );
    assert_done(
        &set_one(&owner, &team, &one, "absent").await,
        "absent",
        Some("remove"),
    );
    assert_eq!(role_of(&roster(&owner, &team).await, &one), None);

    // A channel admin can do the same.
    let admin = person(&inviter, "Admin").await;
    put_member(&owner, &team, &admin.public_key(), "admin").await;
    let two = brokkr_two.public_key();
    assert_done(
        &set_one(&admin, &team, &two, "member").await,
        "member",
        Some("member"),
    );
    assert_done(
        &set_one(&admin, &team, &two, "admin").await,
        "admin",
        Some("admin"),
    );
    assert_done(
        &set_one(&admin, &team, &two, "absent").await,
        "absent",
        Some("remove"),
    );
}

/// Every refusal maps to a fixed reason: the relay's for what it decides,
/// this host's for what it never sends.
#[tokio::test]
#[ignore]
async fn refusals_map_to_fixed_reasons() {
    let inviter = relay_owner().await;
    let owner = person(&inviter, "Owner").await;
    let other = person(&inviter, "Other owner").await;
    let alice = person(&inviter, "Alice").await;

    // Not allowed: in another person's channel the owner is a plain member,
    // so the relay refuses removals and role changes.
    let theirs = create_channel(&other, "private").await;
    put_member(&other, &theirs, &owner.public_key(), "member").await;
    put_member(&other, &theirs, &alice.public_key(), "member").await;
    let result = set_one(&owner, &theirs, &alice.public_key(), "absent").await;
    assert_refused_by_relay(&result, "not_allowed", "actor not authorized");
    let result = set_one(&owner, &theirs, &alice.public_key(), "admin").await;
    assert_refused_by_relay(
        &result,
        "not_allowed",
        "only owners/admins may change an active member's role",
    );
    assert_eq!(
        role_of(&roster(&other, &theirs).await, &alice.public_key()).as_deref(),
        Some("member")
    );
    // A guest cannot add anyone; the relay's text maps to the same reason.
    let guest = person(&inviter, "Guest").await;
    put_member(&other, &theirs, &guest.public_key(), "guest").await;
    let text = refusal_text(put_event(&guest, &theirs, &inviter.public_key(), "member")).await;
    assert!(text.contains("only members can add people"), "{text}");

    // Last owner and owner role: the owner is an admin of a channel whose
    // only owner is someone else.
    put_member(&other, &theirs, &owner.public_key(), "admin").await;
    let result = set_one(&owner, &theirs, &other.public_key(), "absent").await;
    assert_refused_locally(&result, "last_owner");
    let result = set_one(&owner, &theirs, &other.public_key(), "member").await;
    assert_refused_locally(&result, "owner_role");
    // Nobody removes or demotes themselves here.
    let result = set_one(&owner, &theirs, &owner.public_key(), "member").await;
    assert_refused_locally(&result, "own_key");

    // The person's own add policy refuses additions by others.
    let carol = person(&inviter, "Carol").await;
    accepted(
        EventBuilder::new(
            Kind::Custom(10100),
            json!({ "channel_add_policy": "nobody" }).to_string(),
        )
        .sign_with_keys(&carol)
        .unwrap(),
        "add policy",
    )
    .await;
    let mine = create_channel(&owner, "private").await;
    let result = set_one(&owner, &mine, &carol.public_key(), "member").await;
    assert_refused_by_relay(&result, "person_refuses_additions", "policy:nobody");

    // Not a community member: this host refuses before writing. The relay
    // itself would accept the add, which is why the guard is here.
    let dave = Keys::generate();
    profile(&dave, "Dave").await;
    let result = set_one(&owner, &mine, &dave.public_key(), "member").await;
    assert_refused_locally(&result, "not_community_member");
    assert_eq!(
        role_of(&roster(&owner, &mine).await, &dave.public_key()),
        None
    );
    let (relay_ok, message) = submit(&put_event(&owner, &mine, &dave.public_key(), "member")).await;
    println!("relay answered an add of a non-community key: {relay_ok} {message}");
    assert!(
        relay_ok,
        "the relay now refuses non-community keys: {message}"
    );

    // Archived: still listed, marked archived with its members, and
    // nothing changes there.
    let archived = create_channel(&owner, "private").await;
    let listed = |show: &Value| {
        show["channels"]
            .as_array()
            .unwrap()
            .iter()
            .find(|channel| channel["channel_id"] == archived.as_str())
            .cloned()
    };
    assert_eq!(listed(&show(&owner).await).unwrap()["archived"], false);
    archive(&owner, &archived).await;
    let result = set_one(&owner, &archived, &alice.public_key(), "member").await;
    assert_refused_locally(&result, "channel_archived");
    let text = refusal_text(put_event(&owner, &archived, &alice.public_key(), "member")).await;
    assert!(text.contains("channel is archived"), "{text}");
    let view = listed(&show(&owner).await).expect("an archived channel stays listed");
    assert_eq!(view["archived"], true);
    assert!(view["members"]
        .to_string()
        .contains(&owner.public_key().to_hex()));
}

/// No agent, gateway or bot, the owner's or anyone else's, is ever added,
/// removed or changed through this path, even one admitted to the community.
#[tokio::test]
#[ignore]
async fn agents_gateways_and_bots_are_never_written() {
    let inviter = relay_owner().await;
    let owner = person(&inviter, "Owner").await;
    let other = person(&inviter, "Other owner").await;
    let own_agent = agent_of(&owner, "Own agent").await;
    let own_gateway = gateway_of(&owner, "Own gateway").await;
    let their_agent = agent_of(&other, "Their agent").await;
    let their_gateway = gateway_of(&other, "Their gateway").await;
    let bot = person(&inviter, "Bot").await;
    for keys in [&own_agent, &own_gateway, &their_agent, &their_gateway] {
        admit(&inviter, keys).await;
    }

    let team = create_channel(&owner, "private").await;
    let empty = create_channel(&owner, "private").await;
    for keys in [&own_agent, &own_gateway, &their_agent, &their_gateway] {
        put_member(&owner, &team, &keys.public_key(), "member").await;
    }
    put_member(&owner, &team, &bot.public_key(), "bot").await;
    let before = roster(&owner, &team).await;

    for keys in [&own_agent, &own_gateway, &their_agent, &their_gateway, &bot] {
        let key = keys.public_key();
        for role in ["absent", "admin", "member"] {
            let result = set_one(&owner, &team, &key, role).await;
            assert_refused_locally(&result, "not_a_person");
        }
    }
    for keys in [&own_agent, &own_gateway, &their_agent, &their_gateway] {
        let result = set_one(&owner, &empty, &keys.public_key(), "member").await;
        assert_refused_locally(&result, "not_a_person");
    }
    let mut after = roster(&owner, &team).await;
    let mut before = before;
    before.sort();
    after.sort();
    assert_eq!(after, before, "the roster changed");
    assert_eq!(roster(&owner, &empty).await.len(), 1, "only the owner");
}

/// A gateway whose own profile names `owner` (`buzz-gateway`), delegated live
/// by `owner`: the relay judges it as acting for `owner`.
async fn bound_gateway_of(owner: &Keys, name: &str) -> Keys {
    let gateway = Keys::generate();
    let event = EventBuilder::new(Kind::Metadata, json!({ "name": name }).to_string())
        .tags(tags(&[&[
            buzz_sdk::gateway::GATEWAY_PROFILE_TAG,
            &owner.public_key().to_hex(),
        ]]))
        .sign_with_keys(&gateway)
        .unwrap();
    accepted(event, "gateway profile").await;
    let now = Timestamp::now().as_secs();
    accepted(
        Delegation::grant(gateway.public_key(), now + 86_400, now)
            .unwrap()
            .sign_with_keys(owner)
            .unwrap(),
        "gateway delegation",
    )
    .await;
    gateway
}

fn message(signer: &Keys, channel: &str, text: &str) -> Event {
    EventBuilder::new(Kind::Custom(9), text)
        .tags(tags(&[&["h", channel]]))
        .sign_with_keys(signer)
        .unwrap()
}

/// A post signed by a live gateway also needs its owner's posting right:
/// a guest's gateway cannot post for them, whether the gateway is a member
/// or posts into an open channel as a non-member. A permitted owner's gateway
/// posts, and a revoked gateway speaks for nobody.
#[tokio::test]
#[ignore]
async fn a_gateway_posts_only_where_its_owner_may_post() {
    let admin = Keys::generate();
    profile(&admin, "Admin").await;

    // Case 1: the owner is a guest, the gateway a member, in a private channel.
    let guest = Keys::generate();
    profile(&guest, "Guest owner").await;
    let guest_gateway = bound_gateway_of(&guest, "Guest gateway").await;
    let private = create_channel(&admin, "private").await;
    put_member(&admin, &private, &guest.public_key(), "guest").await;
    put_member(&admin, &private, &guest_gateway.public_key(), "member").await;
    let text = refusal_text(message(&guest_gateway, &private, "as a guest")).await;
    assert!(text.contains("read-only in this channel"), "{text}");

    // Case 2: the owner is a guest member of an open channel, and the gateway
    // posts there as a non-member, which an open member-join channel allows.
    let open = create_channel(&admin, "open").await;
    put_member(&admin, &open, &guest.public_key(), "guest").await;
    let text = refusal_text(message(&guest_gateway, &open, "as a guest, not joined")).await;
    assert!(text.contains("read-only in this channel"), "{text}");

    // Permitted: a member owner's gateway posts in both channels.
    let member = Keys::generate();
    profile(&member, "Member owner").await;
    let member_gateway = bound_gateway_of(&member, "Member gateway").await;
    put_member(&admin, &private, &member.public_key(), "member").await;
    put_member(&admin, &private, &member_gateway.public_key(), "member").await;
    accepted(
        message(&member_gateway, &private, "as a member"),
        "member gateway post",
    )
    .await;
    put_member(&admin, &open, &member.public_key(), "member").await;
    accepted(
        message(&member_gateway, &open, "open, not joined"),
        "open gateway post",
    )
    .await;

    // Revoked membership: once the owner is removed, the gateway cannot post.
    let removal =
        buzz_sdk::build_remove_member(private.parse().unwrap(), &member.public_key().to_hex())
            .unwrap()
            .tag(Tag::parse(["nonce", &nonce()]).unwrap())
            .sign_with_keys(&admin)
            .unwrap();
    accepted(removal, "remove owner").await;
    let text = refusal_text(message(&member_gateway, &private, "owner removed")).await;
    assert!(text.contains("read-only in this channel"), "{text}");

    // Revoked delegation: the gateway speaks for nobody, member or not.
    let now = Timestamp::now().as_secs();
    accepted(
        Delegation::revoke(member_gateway.public_key(), now + 1)
            .unwrap()
            .sign_with_keys(&member)
            .unwrap(),
        "revoke gateway",
    )
    .await;
    let text = refusal_text(message(&member_gateway, &open, "revoked")).await;
    assert!(text.contains("not delegated live"), "{text}");

    // A key that is not a gateway is judged by its own role only.
    accepted(message(&admin, &private, "plain member"), "plain post").await;
}
