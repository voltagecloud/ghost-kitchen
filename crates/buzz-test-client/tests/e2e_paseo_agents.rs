//! End-to-end tests for `buzz paseo agent list`, `archive`, `unarchive` and
//! the checks `add` makes before its first write, against a real relay.
//!
//! Every test runs the built `buzz` binary with throwaway keys. Archive state
//! is confirmed twice: in the CLI's report and in the relay-signed kind:13535
//! list read without the CLI. Refusals are checked by their marker and by the
//! relay list staying unchanged. `add` cannot deploy here (the manager needs
//! a WSS relay), so its tests stop at the checks and assert that nothing was
//! written: the deploy path is covered by the CLI's unit tests against the
//! manager doubles of the team import.
//!
//! # Running
//!
//! Start the relay (`./scripts/start-relay-for-tests.sh`), build the CLI,
//! then run:
//!
//! ```text
//! cargo build -p buzz-cli
//! BUZZ_CLI_BIN=$PWD/target/debug/buzz RELAY_URL=ws://localhost:3000 \
//!   cargo test -p buzz-test-client --test e2e_paseo_agents -- --ignored
//! ```

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use buzz_sdk::gateway::Delegation;
use nostr::{EventBuilder, Keys, Kind, PublicKey, Tag, Timestamp};
use serde_json::{json, Value};
use uuid::Uuid;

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

struct Run {
    ok: bool,
    stdout: Value,
    stderr: String,
}

/// Run `buzz --format json paseo agent <args>` as `owner` in `home`, with
/// only the variables it needs.
async fn cli_in(home: &Path, owner: &Keys, args: &[&str], stdin: &str) -> Run {
    let mut command = tokio::process::Command::new(cli_bin());
    command
        .args(["--format", "json", "paseo", "agent"])
        .args(args)
        .env_clear()
        .env("HOME", home)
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
    let mut pipe = child.stdin.take().expect("CLI stdin");
    tokio::io::AsyncWriteExt::write_all(&mut pipe, stdin.as_bytes())
        .await
        .expect("write CLI stdin");
    drop(pipe);
    let output = tokio::time::timeout(Duration::from_secs(60), child.wait_with_output())
        .await
        .expect("CLI finished within 60 s")
        .expect("CLI output");
    let stdout = String::from_utf8_lossy(&output.stdout);
    Run {
        ok: output.status.success(),
        stdout: serde_json::from_str(&stdout).unwrap_or(Value::Null),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

async fn cli(owner: &Keys, args: &[&str]) -> Run {
    let home = std::env::temp_dir().join(format!("buzz-e2e-paseo-agents-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&home).expect("create CLI home");
    let run = cli_in(&home, owner, args, "").await;
    std::fs::remove_dir_all(&home).ok();
    run
}

fn refused(run: &Run, marker: &str) {
    assert!(!run.ok, "expected {marker}, got success: {}", run.stdout);
    assert!(
        run.stderr.contains(marker),
        "expected {marker} in stderr: {}",
        run.stderr
    );
}

/// Submit through the HTTP bridge and return the relay's (accepted, message).
async fn submit(event: &nostr::Event) -> (bool, String) {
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

async fn accepted(event: nostr::Event, what: &str) {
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
async fn create_channel(creator: &Keys) -> String {
    let id = Uuid::new_v4().to_string();
    let event = EventBuilder::new(Kind::Custom(9007), "")
        .tags(tags(&[
            &["h", &id],
            &["name", &format!("paseo-agents-e2e-{id}")],
            &["channel_type", "stream"],
            &["visibility", "open"],
        ]))
        .sign_with_keys(creator)
        .unwrap();
    accepted(event, "create channel").await;
    id
}

async fn put_member(signer: &Keys, channel: &str, member: &PublicKey) {
    let event = EventBuilder::new(Kind::Custom(9000), "")
        .allow_self_tagging()
        .tags(tags(&[
            &["h", channel],
            &["p", &member.to_hex()],
            &["role", "member"],
            &["nonce", &Uuid::new_v4().to_string()],
        ]))
        .sign_with_keys(signer)
        .unwrap();
    accepted(event, "add member").await;
}

/// An agent `owner` lists (kind:30177) whose kind:0 attests `attests`.
async fn agent(owner: &Keys, attests: &Keys, name: &str) -> Keys {
    let agent = Keys::generate();
    let auth = buzz_sdk::nip_oa::compute_auth_tag(attests, &agent.public_key(), "").unwrap();
    let auth: Vec<String> = serde_json::from_str(&auth).unwrap();
    let profile = EventBuilder::new(Kind::Metadata, json!({ "name": name }).to_string())
        .tags([Tag::parse(auth.iter().map(String::as_str)).unwrap()])
        .sign_with_keys(&agent)
        .unwrap();
    accepted(profile, "agent profile").await;
    list(owner, &agent.public_key(), name).await;
    agent
}

async fn list(owner: &Keys, key: &PublicKey, name: &str) {
    let listing = EventBuilder::new(
        Kind::Custom(30177),
        json!({ "name": name, "runtime": "test" }).to_string(),
    )
    .tags(tags(&[&["d", &key.to_hex()]]))
    .sign_with_keys(owner)
    .unwrap();
    accepted(listing, "agent listing").await;
}

/// Keys in the relay-signed archive list, read without the CLI.
async fn relay_archive() -> Vec<String> {
    let http = reqwest::Client::new();
    let info: Value = http
        .get(relay_http_url())
        .header("Accept", "application/nostr+json")
        .send()
        .await
        .expect("relay info")
        .json()
        .await
        .expect("relay info JSON");
    let relay = info["self"]
        .as_str()
        .expect("relay self key")
        .to_lowercase();
    let events: Vec<Value> = http
        .post(format!("{}/query", relay_http_url()))
        .header("X-Pubkey", Keys::generate().public_key().to_hex())
        .json(&json!([{"kinds": [13535], "authors": [relay], "limit": 1}]))
        .send()
        .await
        .expect("query archive")
        .json()
        .await
        .expect("archive JSON");
    let Some(list) = events.first() else {
        return Vec::new();
    };
    assert_eq!(list["pubkey"], json!(relay), "the list is relay-signed");
    list["tags"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|tag| tag[0] == "p")
        .map(|tag| tag[1].as_str().unwrap().to_owned())
        .collect()
}

fn listed<'a>(run: &'a Run, key: &PublicKey) -> &'a Value {
    run.stdout["agents"]
        .as_array()
        .unwrap_or_else(|| panic!("list without agents: {}", run.stdout))
        .iter()
        .find(|agent| agent["pubkey"] == json!(key.to_hex()))
        .unwrap_or_else(|| panic!("{} not listed: {}", key.to_hex(), run.stdout))
}

/// Archive and unarchive are confirmed in the relay's list, are idempotent,
/// and change nothing else: the archived agent keeps its channel and can
/// still post there.
#[tokio::test]
#[ignore]
async fn archive_and_unarchive_change_only_the_relay_archive_list() {
    let owner = Keys::generate();
    let ada = agent(&owner, &owner, "Ada").await;
    let channel = create_channel(&owner).await;
    put_member(&owner, &channel, &ada.public_key()).await;
    let key = ada.public_key().to_hex();

    let before = cli(&owner, &["list"]).await;
    assert!(before.ok, "{}", before.stderr);
    assert_eq!(
        listed(&before, &ada.public_key()),
        &json!({"pubkey": key, "name": "Ada", "channels": 1, "archived": false, "registered": null})
    );

    let archived = cli(&owner, &["archive", "--agent", &key]).await;
    assert!(archived.ok, "{}", archived.stderr);
    assert_eq!(
        archived.stdout,
        json!({"agent": key, "name": "Ada", "archived": true, "changed": true})
    );
    assert!(relay_archive().await.contains(&key));
    let again = cli(&owner, &["archive", "--agent", &key]).await;
    assert!(again.ok, "{}", again.stderr);
    assert_eq!(again.stdout["changed"], false);

    // Archived: still listed as the owner's agent, still in its channel,
    // and the relay still accepts its messages there.
    let during = cli(&owner, &["list"]).await;
    assert_eq!(listed(&during, &ada.public_key())["archived"], true);
    assert_eq!(listed(&during, &ada.public_key())["channels"], 1);
    let auth: Vec<String> = serde_json::from_str(
        &buzz_sdk::nip_oa::compute_auth_tag(&owner, &ada.public_key(), "").unwrap(),
    )
    .unwrap();
    let mut message_tags = tags(&[&["h", &channel]]);
    message_tags.push(Tag::parse(auth.iter().map(String::as_str)).unwrap());
    let message = EventBuilder::new(Kind::Custom(9), "still here")
        .tags(message_tags)
        .sign_with_keys(&ada)
        .unwrap();
    accepted(message, "an archived agent posts").await;

    let unarchived = cli(&owner, &["unarchive", "--agent", &key]).await;
    assert!(unarchived.ok, "{}", unarchived.stderr);
    assert_eq!(
        unarchived.stdout,
        json!({"agent": key, "name": "Ada", "archived": false, "changed": true})
    );
    assert!(!relay_archive().await.contains(&key));
    let after = cli(&owner, &["list"]).await;
    assert_eq!(listed(&after, &ada.public_key())["archived"], false);
    assert_eq!(listed(&after, &ada.public_key())["channels"], 1);
}

/// The owner's own key, a gateway, an agent whose profile names someone
/// else, a key without a profile, and an unlisted agent are all refused for
/// both actions, and the relay's list never changes.
#[tokio::test]
#[ignore]
async fn archive_refuses_keys_that_are_not_owned_agents() {
    let owner = Keys::generate();
    let other = Keys::generate();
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
    let foreign = agent(&owner, &other, "Someone else's").await;
    let profileless = Keys::generate();
    list(&owner, &profileless.public_key(), "No profile").await;
    let unlisted = agent(&other, &owner, "Unlisted").await;
    // Archived by its real owner, so an unarchive attempt has something to undo.
    let others = agent(&other, &other, "Other's agent").await;
    let theirs = cli(
        &other,
        &["archive", "--agent", &others.public_key().to_hex()],
    )
    .await;
    assert!(theirs.ok, "{}", theirs.stderr);

    let cases = [
        (owner.public_key(), "agent_is_owner"),
        (gateway.public_key(), "agent_is_gateway"),
        (foreign.public_key(), "agent_not_owned"),
        (profileless.public_key(), "agent_not_owned"),
        (unlisted.public_key(), "agent_not_owned"),
        (others.public_key(), "agent_not_owned"),
    ];
    for action in ["archive", "unarchive"] {
        for (key, marker) in &cases {
            // The list is community-wide and other tests change it, so only
            // the target's entry is compared.
            let key = key.to_hex();
            let before = relay_archive().await.contains(&key);
            refused(&cli(&owner, &[action, "--agent", &key]).await, marker);
            assert_eq!(
                relay_archive().await.contains(&key),
                before,
                "{action} {marker} wrote"
            );
        }
    }
    assert!(relay_archive()
        .await
        .contains(&others.public_key().to_hex()));
}

/// `add` refuses a duplicate live name and a channel the owner cannot use
/// before it mints an identity. A plan that passes stops at the manager
/// connection here, still without any write or journal.
#[tokio::test]
#[ignore]
async fn add_checks_names_and_channels_before_any_write() {
    let owner = Keys::generate();
    let stranger = Keys::generate();
    let reviewer = agent(&owner, &owner, "Reviewer").await;
    let channel = create_channel(&owner).await;
    let foreign_channel = create_channel(&stranger).await;
    let home = std::env::temp_dir().join(format!("buzz-e2e-paseo-add-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&home).unwrap();
    let journals = home.join(".config/buzz/paseo-teams");
    let manager = Keys::generate().public_key().to_hex();
    let add = |name: &str, channel: &str| {
        json!({"name": name, "instructions": "Review.", "harness": "codex", "channel_id": channel})
            .to_string()
    };
    let id = Uuid::new_v4().to_string();
    let args = ["add", "--id", id.as_str(), "--manager", manager.as_str()];
    let listings = || async {
        let events: Vec<Value> = reqwest::Client::new()
            .post(format!("{}/query", relay_http_url()))
            .header("X-Pubkey", owner.public_key().to_hex())
            .json(&json!([{"kinds": [30177], "authors": [owner.public_key().to_hex()]}]))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        events.len()
    };
    let listed_before = listings().await;

    refused(
        &cli_in(&home, &owner, &args, &add(" reviewer ", &channel)).await,
        "agent_name_taken",
    );
    refused(
        &cli_in(&home, &owner, &args, &add("Builder", &foreign_channel)).await,
        "agent_channel_ineligible",
    );
    accepted(
        buzz_sdk::build_archive(channel.parse().unwrap())
            .unwrap()
            .sign_with_keys(&owner)
            .unwrap(),
        "archive channel",
    )
    .await;
    refused(
        &cli_in(&home, &owner, &args, &add("Builder", &channel)).await,
        "agent_channel_ineligible",
    );

    // Archiving the old Reviewer frees its name; a usable channel then
    // passes every check, and only the manager connection stops the add.
    let archived = cli(
        &owner,
        &["archive", "--agent", &reviewer.public_key().to_hex()],
    )
    .await;
    assert!(archived.ok, "{}", archived.stderr);
    let usable = create_channel(&owner).await;
    let run = cli_in(&home, &owner, &args, &add("Reviewer", &usable)).await;
    assert!(!run.ok, "expected a WSS relay refusal, got {}", run.stdout);
    let error: Value = serde_json::from_str(
        run.stderr
            .trim_end()
            .lines()
            .next_back()
            .expect("CLI error record"),
    )
    .expect("final stderr line must be a JSON error");
    let message = error["message"].as_str().expect("CLI error message");
    assert!(message.contains("WSS relay"), "{message}");
    assert!(!message.contains("agent_"), "{message}");
    assert_eq!(error["error"], "user_error");
    assert_eq!(error["retryable"], false);
    assert_eq!(
        error["agent_add"],
        json!({"outcome": "before_write", "code": "invalid_manager"})
    );

    assert_eq!(listings().await, listed_before, "no listing was published");
    assert!(
        !journals.exists() || std::fs::read_dir(&journals).unwrap().next().is_none(),
        "no journal was written"
    );
    std::fs::remove_dir_all(&home).ok();
}
