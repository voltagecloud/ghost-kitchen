//! End-to-end tests for `buzz paseo channel-agents show` and `set` against a
//! real relay.
//!
//! Every test runs the built `buzz` binary with throwaway keys: an owner, the
//! owner's attested agents, a gateway the owner delegated to, and a second
//! person who creates channels the owner joins as a plain member. Each
//! refusal is checked twice: the reason code the CLI reports, and the relay
//! text it was derived from, so a change to either side fails here.
//!
//! # Running
//!
//! Start the relay (`./scripts/start-relay-for-tests.sh`), build the CLI,
//! then run:
//!
//! ```text
//! cargo build -p buzz-cli
//! BUZZ_CLI_BIN=$PWD/target/debug/buzz RELAY_URL=ws://localhost:3000 \
//!   cargo test -p buzz-test-client --test e2e_channel_agents -- --ignored
//! ```

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use buzz_sdk::{gateway::Delegation, sharing::Grant};
use buzz_test_client::BuzzTestClient;
use nostr::{
    Alphabet, Event, EventBuilder, Filter, Keys, Kind, PublicKey, SingleLetterTag, Tag, Timestamp,
};
use serde_json::{json, Value};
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

/// Run `buzz --format json paseo channel-agents <args>` as `owner` with only
/// the variables it needs, and return its exit status and stdout JSON.
async fn cli(owner: &Keys, args: &[&str], stdin: Option<&Value>) -> (bool, Value, String) {
    let home = std::env::temp_dir().join(format!("buzz-e2e-channel-agents-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&home).expect("create CLI home");
    let mut command = tokio::process::Command::new(cli_bin());
    command
        .args(["--format", "json", "paseo", "channel-agents"])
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

/// Apply `changes` (channel, agent, state) and return the per-pair results.
async fn set(owner: &Keys, changes: &[(&str, &PublicKey, &str)]) -> Vec<Value> {
    let changes: Vec<Value> = changes
        .iter()
        .map(|(channel, agent, state)| {
            json!({"channel_id": channel, "agent": agent.to_hex(), "state": state})
        })
        .collect();
    let (ok, report, stderr) = cli(owner, &["set"], Some(&json!({ "changes": changes }))).await;
    let results = report["results"]
        .as_array()
        .unwrap_or_else(|| panic!("set report without results: {report}\nstderr: {stderr}"))
        .clone();
    assert_eq!(
        ok,
        results.iter().all(|result| result["ok"] == true),
        "exit status must match the results: {report}"
    );
    results
}

/// Apply one change and return its result.
async fn set_one(owner: &Keys, channel: &str, agent: &PublicKey, state: &str) -> Value {
    set(owner, &[(channel, agent, state)]).await.remove(0)
}

/// Assert that a change reached its state, with exactly these writes.
fn assert_done(result: &Value, state: &str, steps: &[&str]) {
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["confirmed"], state, "{result}");
    assert_eq!(result["steps"], json!(steps), "{result}");
    assert_eq!(result["completed"], json!(steps), "{result}");
    assert_eq!(result["reason"], Value::Null, "{result}");
}

/// Assert that a change was refused with `reason`, and that the relay's own
/// text, which the CLI reports as `detail`, contains `relay_text`.
fn assert_refused(result: &Value, reason: &str, relay_text: Option<&str>) {
    println!("refused as {}: {}", result["reason"], result["detail"]);
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(result["reason"], reason, "{result}");
    match relay_text {
        Some(text) => assert!(
            result["detail"].as_str().is_some_and(|d| d.contains(text)),
            "relay text {text:?} missing: {result}"
        ),
        None => assert_eq!(result["completed"], json!([]), "{result}"),
    }
}

fn pair<'a>(snapshot: &'a Value, channel: &str, agent: &PublicKey) -> Option<&'a Value> {
    snapshot["pairs"].as_array().and_then(|pairs| {
        pairs
            .iter()
            .find(|pair| pair["channel_id"] == channel && pair["agent"] == json!(agent.to_hex()))
    })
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

fn tags(values: &[&[&str]]) -> Vec<Tag> {
    values
        .iter()
        .map(|tag| Tag::parse(tag.iter().copied()).unwrap())
        .collect()
}

/// Create a stream channel owned by `creator` and return its ID.
async fn create_channel(creator: &Keys, visibility: &str) -> String {
    let id = Uuid::new_v4().to_string();
    let event = EventBuilder::new(Kind::Custom(9007), "")
        .tags(tags(&[
            &["h", &id],
            &["name", &format!("channel-agents-e2e-{id}")],
            &["channel_type", "stream"],
            &["visibility", visibility],
        ]))
        .sign_with_keys(creator)
        .unwrap();
    accepted(event, "create channel").await;
    id
}

/// A nonce tag. The same membership change within one second would
/// otherwise sign the same event, which the relay drops as a duplicate.
fn nonce() -> String {
    Uuid::new_v4().to_string()
}

async fn put_member(signer: &Keys, channel: &str, member: &PublicKey, role: &str) {
    let event = EventBuilder::new(Kind::Custom(9000), "")
        .allow_self_tagging()
        .tags(tags(&[
            &["h", channel],
            &["p", &member.to_hex()],
            &["role", role],
            &["nonce", &nonce()],
        ]))
        .sign_with_keys(signer)
        .unwrap();
    accepted(event, "add member").await;
}

async fn remove_member(signer: &Keys, channel: &str, member: &PublicKey) {
    let event = EventBuilder::new(Kind::Custom(9001), "")
        .tags(tags(&[
            &["h", channel],
            &["p", &member.to_hex()],
            &["nonce", &nonce()],
        ]))
        .sign_with_keys(signer)
        .unwrap();
    accepted(event, "remove member").await;
}

/// An agent the owner lists (kind:30177) and whose kind:0 attests the owner.
/// With `link`, the agent also signs in once with that attestation, as a
/// running agent does, so the relay records the owner.
async fn owned_agent(owner: &Keys, name: &str, link: bool) -> Keys {
    let agent = Keys::generate();
    let auth = buzz_sdk::nip_oa::compute_auth_tag(owner, &agent.public_key(), "").unwrap();
    let auth: Vec<String> = serde_json::from_str(&auth).unwrap();
    let profile = EventBuilder::new(Kind::Metadata, json!({ "name": name }).to_string())
        .tags([Tag::parse(auth.iter().map(String::as_str)).unwrap()])
        .sign_with_keys(&agent)
        .unwrap();
    accepted(profile, "agent profile").await;
    list(owner, &agent.public_key(), name).await;
    if link {
        let tag = buzz_sdk::nip_oa::parse_auth_tag(
            &buzz_sdk::nip_oa::compute_auth_tag(owner, &agent.public_key(), "").unwrap(),
        )
        .unwrap();
        let mut client = BuzzTestClient::connect_unauthenticated(&relay_url())
            .await
            .expect("connect agent");
        client
            .authenticate_with_nip_oa(&agent, &tag)
            .await
            .expect("agent NIP-OA sign-in");
        client.disconnect().await.ok();
    }
    agent
}

/// The owner's kind:30177 listing for `agent`.
async fn list(owner: &Keys, agent: &PublicKey, name: &str) {
    let listing = EventBuilder::new(
        Kind::Custom(30177),
        json!({ "name": name, "runtime": "test" }).to_string(),
    )
    .tags(tags(&[&["d", &agent.to_hex()]]))
    .sign_with_keys(owner)
    .unwrap();
    accepted(listing, "agent listing").await;
}

/// The agent's own kind:10100 channel-add policy.
async fn add_policy(agent: &Keys, policy: &str) {
    let event = EventBuilder::new(
        Kind::Custom(10100),
        json!({ "channel_add_policy": policy }).to_string(),
    )
    .sign_with_keys(agent)
    .unwrap();
    accepted(event, "agent add policy").await;
}

/// The relay's own view of one pair, read without the CLI: the agent's role
/// in the relay-signed roster and whether the owner's grant head is enabled.
async fn relay_pair(owner: &Keys, channel: &str, agent: &PublicKey) -> (Option<String>, bool) {
    let mut ws = BuzzTestClient::connect(&relay_url(), owner)
        .await
        .expect("connect owner");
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
    let role = rosters
        .iter()
        .max_by_key(|event| event.created_at)
        .and_then(|event| {
            event.tags.iter().find_map(|tag| {
                let tag = tag.as_slice();
                (tag.len() >= 4 && tag[0] == "p" && tag[1] == agent.to_hex())
                    .then(|| tag[3].clone())
            })
        });
    let sid = format!("grant-{}", Uuid::new_v4());
    ws.subscribe(
        &sid,
        vec![Filter::new()
            .kind(Kind::Custom(30180))
            .author(owner.public_key())
            .custom_tags(
                SingleLetterTag::lowercase(Alphabet::D),
                [format!("{}:{channel}", agent.to_hex())],
            )],
    )
    .await
    .expect("subscribe grant");
    let grants = ws
        .collect_until_eose(&sid, Duration::from_secs(5))
        .await
        .expect("grant EOSE");
    ws.disconnect().await.ok();
    let enabled = grants
        .iter()
        .max_by_key(|event| event.created_at)
        .and_then(|event| Grant::parse(event).ok())
        .is_some_and(|grant| grant.enabled);
    (role, enabled)
}

/// The relay's text for an event a racing `set` could send, submitted
/// directly. `set` never sends these on a fresh read, so the reason codes
/// that depend on them can only be checked against the relay this way.
async fn refusal_text(event: Event) -> String {
    let (ok, message) = submit(&event).await;
    println!("relay refused kind {}: {message}", event.kind.as_u16());
    assert!(!ok, "the relay accepted an event it must refuse: {message}");
    message
}

/// `show` lists only active channels the owner posts in, and only agents the
/// owner lists whose profile attests the owner. Everything else is refused
/// before any write.
#[tokio::test]
#[ignore]
async fn show_lists_only_attested_agents_and_active_channels() {
    let owner = Keys::generate();
    let other = Keys::generate();
    let agent = owned_agent(&owner, "Attested", true).await;

    // A listing for the owner's own key and one for a gateway the owner
    // delegated to are never candidates.
    let gateway = Keys::generate();
    let now = Timestamp::now().as_secs();
    accepted(
        Delegation::grant(gateway.public_key(), now + 86_400, now)
            .unwrap()
            .sign_with_keys(&owner)
            .unwrap(),
        "gateway delegation",
    )
    .await;
    list(&owner, &gateway.public_key(), "Gateway").await;
    list(&owner, &owner.public_key(), "Owner").await;
    // A listing whose profile attests someone else, and one with no profile.
    let unattested = owned_agent(&other, "Someone else's", true).await;
    list(&owner, &unattested.public_key(), "Unattested").await;
    let profileless = Keys::generate();
    list(&owner, &profileless.public_key(), "No profile").await;

    let active = create_channel(&owner, "open").await;
    let archived = create_channel(&owner, "open").await;
    put_member(&owner, &archived, &agent.public_key(), "member").await;
    put_member(&owner, &active, &other.public_key(), "member").await;
    accepted(
        buzz_sdk::build_archive(archived.parse().unwrap())
            .unwrap()
            .sign_with_keys(&owner)
            .unwrap(),
        "archive channel",
    )
    .await;
    // A channel where the owner is only a guest is not listed either.
    let guest_only = create_channel(&other, "open").await;
    put_member(&other, &guest_only, &owner.public_key(), "guest").await;

    let snapshot = show(&owner).await;
    assert_eq!(snapshot["owner"], json!(owner.public_key().to_hex()));
    let agents: Vec<&str> = snapshot["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["pubkey"].as_str().unwrap())
        .collect();
    assert_eq!(agents, [agent.public_key().to_hex()], "{snapshot}");
    assert_eq!(snapshot["agents"][0]["name"], "Attested");
    assert_eq!(snapshot["agents"][0]["channels"], 1, "{snapshot}");
    let mut excluded: Vec<(String, String)> = snapshot["excluded_agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["pubkey"].as_str().unwrap().to_owned(),
                e["reason"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    excluded.sort();
    let mut expected = vec![
        (unattested.public_key().to_hex(), "not_attested".to_owned()),
        (profileless.public_key().to_hex(), "no_profile".to_owned()),
    ];
    expected.sort();
    assert_eq!(excluded, expected, "{snapshot}");
    let channels: Vec<&str> = snapshot["channels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["channel_id"].as_str().unwrap())
        .collect();
    assert_eq!(channels, [active.as_str()], "{snapshot}");
    // The archived channel is named apart, never offered for changes.
    let archived_channels: Vec<&str> = snapshot["archived_channels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["channel_id"].as_str().unwrap())
        .collect();
    assert_eq!(archived_channels, [archived.as_str()], "{snapshot}");
    assert!(pair(&snapshot, &active, &agent.public_key()).is_none());

    for key in [
        gateway.public_key(),
        owner.public_key(),
        other.public_key(),
        unattested.public_key(),
        profileless.public_key(),
    ] {
        let result = set_one(&owner, &active, &key, "private").await;
        assert_refused(&result, "ineligible_agent", None);
    }
    for channel in [&archived, &guest_only] {
        let result = set_one(&owner, channel, &agent.public_key(), "absent").await;
        assert_refused(&result, "ineligible_channel", None);
    }
    // Nothing was written.
    assert_eq!(
        relay_pair(&owner, &active, &gateway.public_key()).await,
        (None, false)
    );
    assert_eq!(
        relay_pair(&owner, &archived, &agent.public_key()).await,
        (Some("member".into()), false)
    );

    // The relay's text for a write a racing `set` could send to an archived
    // channel. `refusal()` maps it to channel_archived.
    let text = refusal_text(
        buzz_sdk::build_remove_member(archived.parse().unwrap(), &agent.public_key().to_hex())
            .unwrap()
            .sign_with_keys(&owner)
            .unwrap(),
    )
    .await;
    assert!(text.contains("channel is archived"), "{text}");
    let text = refusal_text(
        buzz_sdk::build_add_member(
            archived.parse().unwrap(),
            &Keys::generate().public_key().to_hex(),
            Some(buzz_sdk::MemberRole::Member),
        )
        .unwrap()
        .sign_with_keys(&owner)
        .unwrap(),
    )
    .await;
    assert!(text.contains("channel is archived"), "{text}");
}

/// An agent the relay has archived (NIP-IA) is left out of `show`'s agents
/// and listed as excluded by name, while `set` can still reach it.
#[tokio::test]
#[ignore]
async fn show_leaves_archived_agents_out_but_set_reaches_them() {
    let owner = Keys::generate();
    let kept = owned_agent(&owner, "Kept", true).await;
    let retired = owned_agent(&owner, "Retired", true).await;
    let channel = create_channel(&owner, "open").await;
    put_member(&owner, &channel, &retired.public_key(), "member").await;
    let auth: Vec<String> = serde_json::from_str(
        &buzz_sdk::nip_oa::compute_auth_tag(&owner, &retired.public_key(), "").unwrap(),
    )
    .unwrap();
    let auth: [String; 4] = auth.try_into().unwrap();
    accepted(
        buzz_sdk::build_archive_identity_request(
            &retired.public_key().to_hex(),
            "",
            None,
            None,
            Some(&auth),
        )
        .unwrap()
        .sign_with_keys(&owner)
        .unwrap(),
        "owner archives its agent",
    )
    .await;

    let snapshot = show(&owner).await;
    let agents: Vec<&Value> = snapshot["agents"].as_array().unwrap().iter().collect();
    assert_eq!(agents.len(), 1, "{snapshot}");
    assert_eq!(agents[0]["pubkey"], json!(kept.public_key().to_hex()));
    // No manager is configured here, so registration is unknown.
    assert_eq!(agents[0]["registered"], Value::Null);
    assert_eq!(
        snapshot["excluded_agents"],
        json!([{
            "pubkey": retired.public_key().to_hex(), "reason": "archived",
            "name": "Retired", "channels": 1,
        }]),
        "{snapshot}"
    );
    assert!(pair(&snapshot, &channel, &retired.public_key()).is_none());
    assert_eq!(snapshot["warnings"], json!([]), "{snapshot}");
    assert_done(
        &set_one(&owner, &channel, &retired.public_key(), "absent").await,
        "absent",
        &["remove"],
    );
}

/// Add, share, unshare and remove in the planned order. Removal disables the
/// grant, so a later add is private.
#[tokio::test]
#[ignore]
async fn set_adds_shares_unshares_and_removes_in_order() {
    let owner = Keys::generate();
    let agent = owned_agent(&owner, "Walker", true).await;
    let channel = create_channel(&owner, "open").await;
    let key = agent.public_key();

    // A first private choice is recorded as a disabled grant.
    assert_done(
        &set_one(&owner, &channel, &key, "private").await,
        "private",
        &["add", "unshare"],
    );
    assert_eq!(
        relay_pair(&owner, &channel, &key).await,
        (Some("member".into()), false)
    );

    assert_done(
        &set_one(&owner, &channel, &key, "shared").await,
        "shared",
        &["share"],
    );
    assert_eq!(
        relay_pair(&owner, &channel, &key).await,
        (Some("member".into()), true)
    );

    assert_done(
        &set_one(&owner, &channel, &key, "private").await,
        "private",
        &["unshare"],
    );
    assert_eq!(
        relay_pair(&owner, &channel, &key).await,
        (Some("member".into()), false)
    );

    // Absent to shared is add then share; a no-op change writes nothing.
    assert_done(
        &set_one(&owner, &channel, &key, "absent").await,
        "absent",
        &["remove"],
    );
    assert_done(
        &set_one(&owner, &channel, &key, "shared").await,
        "shared",
        &["add", "share"],
    );
    assert_done(
        &set_one(&owner, &channel, &key, "shared").await,
        "shared",
        &[],
    );

    // Removing a shared agent unshares first, so the grant is off.
    assert_done(
        &set_one(&owner, &channel, &key, "absent").await,
        "absent",
        &["unshare", "remove"],
    );
    assert_eq!(relay_pair(&owner, &channel, &key).await, (None, false));
    let snapshot = show(&owner).await;
    assert!(pair(&snapshot, &channel, &key).is_none(), "{snapshot}");

    // Adding it back keeps it private.
    assert_done(
        &set_one(&owner, &channel, &key, "private").await,
        "private",
        &["add"],
    );
    assert_eq!(
        relay_pair(&owner, &channel, &key).await,
        (Some("member".into()), false)
    );
    let snapshot = show(&owner).await;
    let view = pair(&snapshot, &channel, &key).expect("listed pair");
    assert_eq!(view["state"], "private", "{snapshot}");
    assert_eq!(view["shared"], false, "{snapshot}");

    // Several pairs in one apply.
    let second = owned_agent(&owner, "Second", true).await;
    let results = set(
        &owner,
        &[
            (&channel, &key, "shared"),
            (&channel, &second.public_key(), "shared"),
        ],
    )
    .await;
    assert_done(&results[0], "shared", &["share"]);
    assert_done(&results[1], "shared", &["add", "share"]);
}

/// A grant left enabled after someone else removed the agent, and a guest
/// roster entry, are both rewritten rather than trusted.
#[tokio::test]
#[ignore]
async fn set_rewrites_stale_grants_and_guest_entries() {
    let owner = Keys::generate();
    let admin = Keys::generate();
    let agent = owned_agent(&owner, "Stale", true).await;
    let key = agent.public_key();
    let channel = create_channel(&admin, "open").await;
    put_member(&admin, &channel, &owner.public_key(), "member").await;

    // Shared, then the channel owner removes the agent directly: the grant
    // stays enabled while the agent is absent.
    assert_done(
        &set_one(&owner, &channel, &key, "shared").await,
        "shared",
        &["add", "share"],
    );
    remove_member(&admin, &channel, &key).await;
    assert_eq!(relay_pair(&owner, &channel, &key).await, (None, true));
    let snapshot = show(&owner).await;
    let view = pair(&snapshot, &channel, &key).expect("a stale grant is listed");
    assert_eq!(
        (
            view["state"].clone(),
            view["listed"].clone(),
            view["shared"].clone()
        ),
        (json!("absent"), json!(false), json!(true)),
        "{snapshot}"
    );
    // To private: unshare before adding, so it does not come back shared.
    assert_done(
        &set_one(&owner, &channel, &key, "private").await,
        "private",
        &["unshare", "add"],
    );
    assert_eq!(
        relay_pair(&owner, &channel, &key).await,
        (Some("member".into()), false)
    );

    // Stale again, then to absent: only the grant changes.
    assert_done(
        &set_one(&owner, &channel, &key, "shared").await,
        "shared",
        &["share"],
    );
    remove_member(&admin, &channel, &key).await;
    assert_done(
        &set_one(&owner, &channel, &key, "absent").await,
        "absent",
        &["unshare"],
    );
    assert_eq!(relay_pair(&owner, &channel, &key).await, (None, false));
    let snapshot = show(&owner).await;
    assert!(pair(&snapshot, &channel, &key).is_none(), "{snapshot}");

    // A guest entry is listed but cannot post: it reads as absent.
    let guest = owned_agent(&owner, "Guest", true).await;
    let guest_key = guest.public_key();
    put_member(&admin, &channel, &guest_key, "guest").await;
    let snapshot = show(&owner).await;
    let view = pair(&snapshot, &channel, &guest_key).expect("a guest entry is listed");
    assert_eq!(
        (
            view["state"].clone(),
            view["listed"].clone(),
            view["member"].clone()
        ),
        (json!("absent"), json!(true), json!(false)),
        "{snapshot}"
    );
    // A member may raise a guest to member; the choice is recorded.
    assert_done(
        &set_one(&owner, &channel, &guest_key, "private").await,
        "private",
        &["add", "unshare"],
    );
    assert_eq!(
        relay_pair(&owner, &channel, &guest_key).await,
        (Some("member".into()), false)
    );
    // Back to guest; "absent" removes the entry instead of leaving it.
    put_member(&admin, &channel, &guest_key, "guest").await;
    let result = set_one(&owner, &channel, &guest_key, "absent").await;
    assert_done(&result, "absent", &["remove"]);
    assert_eq!(
        relay_pair(&owner, &channel, &guest_key).await,
        (None, false)
    );
}

/// Refusals from the relay carry the reason code that matches its text.
#[tokio::test]
#[ignore]
async fn set_reports_relay_refusals_with_matching_reasons() {
    let owner = Keys::generate();
    let admin = Keys::generate();
    // The owner is a plain member of the admin's channel.
    let channel = create_channel(&admin, "private").await;
    put_member(&admin, &channel, &owner.public_key(), "member").await;

    // Removing an agent the relay knows the owner owns needs no admin role.
    let linked = owned_agent(&owner, "Linked", true).await;
    put_member(&admin, &channel, &linked.public_key(), "member").await;
    assert_done(
        &set_one(&owner, &channel, &linked.public_key(), "absent").await,
        "absent",
        &["remove"],
    );

    // An agent that never signed in with its attestation is not linked to
    // the owner on the relay, so only a channel owner or admin may remove it.
    let unlinked = owned_agent(&owner, "Unlinked", false).await;
    put_member(&admin, &channel, &unlinked.public_key(), "member").await;
    let result = set_one(&owner, &channel, &unlinked.public_key(), "absent").await;
    assert_refused(&result, "not_channel_admin", Some("actor not authorized"));
    assert_eq!(result["confirmed"], "private", "{result}");
    assert_eq!(
        relay_pair(&owner, &channel, &unlinked.public_key()).await,
        (Some("member".into()), false)
    );
    // Its grant is still disabled first, so a refused removal never leaves
    // it shared.
    assert_done(
        &set_one(&owner, &channel, &unlinked.public_key(), "shared").await,
        "shared",
        &["share"],
    );
    let result = set_one(&owner, &channel, &unlinked.public_key(), "absent").await;
    assert_refused(&result, "not_channel_admin", Some("actor not authorized"));
    assert_eq!(result["completed"], json!(["unshare"]), "{result}");
    assert_eq!(result["confirmed"], "private", "{result}");

    // An agent whose policy refuses additions by anyone.
    let closed = owned_agent(&owner, "Closed", true).await;
    add_policy(&closed, "nobody").await;
    let result = set_one(&owner, &channel, &closed.public_key(), "shared").await;
    assert_refused(&result, "agent_refuses_additions", Some("policy:nobody"));
    assert_eq!(result["completed"], json!([]), "{result}");
    assert_eq!(result["confirmed"], "absent", "{result}");

    // owner_only allows the relay-recorded owner, and refuses an agent the
    // relay has no owner for.
    add_policy(&linked, "owner_only").await;
    assert_done(
        &set_one(&owner, &channel, &linked.public_key(), "private").await,
        "private",
        &["add", "unshare"],
    );
    let fresh = owned_agent(&owner, "Fresh", false).await;
    add_policy(&fresh, "owner_only").await;
    let result = set_one(&owner, &channel, &fresh.public_key(), "private").await;
    assert_refused(
        &result,
        "agent_refuses_additions",
        Some("policy:owner_only"),
    );

    // A partial apply reports each pair on its own.
    let results = set(
        &owner,
        &[
            (&channel, &linked.public_key(), "shared"),
            (&channel, &closed.public_key(), "private"),
        ],
    )
    .await;
    assert_done(&results[0], "shared", &["share"]);
    assert_refused(
        &results[1],
        "agent_refuses_additions",
        Some("policy:nobody"),
    );

    // An agent that is a channel's only owner: an admin cannot remove an owner
    // (refused by the relay), and `set` also refuses before writing with last_owner.
    let founder = owned_agent(&owner, "Founder", true).await;
    let founded = create_channel(&founder, "open").await;
    put_member(&founder, &founded, &owner.public_key(), "admin").await;
    let removal =
        buzz_sdk::build_remove_member(founded.parse().unwrap(), &founder.public_key().to_hex())
            .unwrap()
            .tag(Tag::parse(["nonce", &nonce()]).unwrap())
            .sign_with_keys(&owner)
            .unwrap();
    let (removal_accepted, err_body) = submit(&removal).await;
    assert!(
        !removal_accepted,
        "an admin must not be allowed to remove an owner"
    );
    assert!(
        err_body.contains("actor not authorized"),
        "expected actor not authorized, got: {err_body}"
    );
    assert_eq!(
        relay_pair(&owner, &founded, &founder.public_key()).await,
        (Some("owner".into()), false),
        "keeps its only owner"
    );
    let result = set_one(&owner, &founded, &founder.public_key(), "absent").await;
    assert_refused(&result, "last_owner", None);
    assert_eq!(result["confirmed"], "private", "{result}");

    // The relay's text for an add a racing `set` could send after the owner
    // became a guest. `refusal()` maps it to owner_cannot_add.
    let guest = Keys::generate();
    put_member(&founder, &founded, &guest.public_key(), "guest").await;
    let text = refusal_text(
        buzz_sdk::build_add_member(
            founded.parse().unwrap(),
            &Keys::generate().public_key().to_hex(),
            Some(buzz_sdk::MemberRole::Member),
        )
        .unwrap()
        .sign_with_keys(&guest)
        .unwrap(),
    )
    .await;
    assert!(text.contains("only members can add"), "{text}");

    // The relay's text for a grant a racing `set` could send after the agent
    // left. `refusal()` maps it to grant_needs_membership.
    let absent = owned_agent(&owner, "Absent", true).await;
    let text = refusal_text(
        Grant::builder(absent.public_key(), channel.parse().unwrap(), true)
            .unwrap()
            .sign_with_keys(&owner)
            .unwrap(),
    )
    .await;
    assert!(
        text.contains("owner and agent must be channel members"),
        "{text}"
    );

    // Grants for an agent whose profile no longer attests the owner, or that
    // has no profile at all.
    let moved = owned_agent(&owner, "Moved", true).await;
    put_member(&admin, &channel, &moved.public_key(), "member").await;
    let other_auth: Vec<String> = serde_json::from_str(
        &buzz_sdk::nip_oa::compute_auth_tag(&admin, &moved.public_key(), "").unwrap(),
    )
    .unwrap();
    accepted(
        EventBuilder::new(Kind::Metadata, json!({"name": "Moved"}).to_string())
            .tags([Tag::parse(other_auth.iter().map(String::as_str)).unwrap()])
            .custom_created_at(Timestamp::from(Timestamp::now().as_secs() + 1))
            .sign_with_keys(&moved)
            .unwrap(),
        "re-attested profile",
    )
    .await;
    // `refusal()` maps both to ineligible_agent; `set` itself refuses first.
    for enabled in [true, false] {
        let text = refusal_text(
            Grant::builder(moved.public_key(), channel.parse().unwrap(), enabled)
                .unwrap()
                .sign_with_keys(&owner)
                .unwrap(),
        )
        .await;
        assert!(text.contains("agent's verified owner"), "{text}");
    }
    let result = set_one(&owner, &channel, &moved.public_key(), "shared").await;
    assert_refused(&result, "ineligible_agent", None);
    let text = refusal_text(
        Grant::builder(
            Keys::generate().public_key(),
            channel.parse().unwrap(),
            false,
        )
        .unwrap()
        .sign_with_keys(&owner)
        .unwrap(),
    )
    .await;
    assert!(text.contains("agent has no current profile"), "{text}");
}
