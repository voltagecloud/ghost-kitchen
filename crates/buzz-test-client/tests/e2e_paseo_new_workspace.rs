//! End-to-end test of Ghost Kitchen Setup's New workspace flow against a real relay.
//!
//! Every test runs the built `buzz` binary with throwaway keys, using the
//! commands and arguments `voltage/paseo-setup/server/new-workspace.ts` runs,
//! in its order: create the owner's channel with a channel ID chosen before
//! the first attempt, create the workspace with the gateway, then set the
//! agents private and shared. A failure is injected after the channel is
//! created, and the retry with the same ID must reuse that channel.
//!
//! # Running
//!
//! Start the relay (`./scripts/start-relay-for-tests.sh`), build the CLI,
//! then run:
//!
//! ```text
//! cargo build -p buzz-cli
//! BUZZ_CLI_BIN=$PWD/target/debug/buzz RELAY_URL=ws://localhost:3000 \
//!   cargo test -p buzz-test-client --test e2e_paseo_new_workspace -- --ignored
//! ```

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use buzz_sdk::gateway::Delegation;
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

/// Run `buzz --format json <args>` as `keys`, optionally as a delegated key
/// with `auth_tag`, and return its exit code, stdout JSON and stderr.
async fn buzz_as(
    keys: &Keys,
    auth_tag: Option<&str>,
    args: &[&str],
    stdin: &str,
) -> (i32, Value, String) {
    let home = std::env::temp_dir().join(format!("buzz-e2e-new-workspace-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&home).expect("create CLI home");
    let mut command = tokio::process::Command::new(cli_bin());
    command
        .args(["--format", "json"])
        .args(args)
        .env_clear()
        .env("HOME", &home)
        .env("BUZZ_RELAY_URL", relay_http_url())
        .env("BUZZ_PRIVATE_KEY", keys.secret_key().to_secret_hex())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(tag) = auth_tag {
        command.env("BUZZ_AUTH_TAG", tag);
    }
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
    std::fs::remove_dir_all(&home).ok();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
    (output.status.code().unwrap_or(-1), value, stderr)
}

async fn buzz(keys: &Keys, args: &[&str]) -> (i32, Value, String) {
    buzz_as(keys, None, args, "").await
}

fn assert_channel_failure(stderr: &str, outcome: Value) {
    let record: Value = serde_json::from_str(stderr.lines().last().expect("CLI error record"))
        .expect("final error is JSON");
    assert_eq!(record["channel_create"], outcome, "{record}");
    assert_eq!(record["retryable"], false);
}

/// Run a command that must succeed and return its JSON.
async fn ok(keys: &Keys, args: &[&str]) -> Value {
    let (code, value, stderr) = buzz(keys, args).await;
    assert_eq!(code, 0, "buzz {args:?} failed: {value} {stderr}");
    value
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
        Ok(body) => (
            false,
            body["message"]
                .as_str()
                .or_else(|| body["error"].as_str())
                .unwrap_or(&text)
                .to_owned(),
        ),
        Err(_) => (false, text),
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

/// A raw kind:9007, bypassing the CLI's checks.
fn create_event(creator: &Keys, id: &str, name: &str, visibility: &str) -> Event {
    EventBuilder::new(Kind::Custom(9007), "")
        .tags(tags(&[
            &["h", id],
            &["name", name],
            &["channel_type", "stream"],
            &["visibility", visibility],
        ]))
        .sign_with_keys(creator)
        .unwrap()
}

/// A gateway delegation, as daemon setup leaves one for Ghost Kitchen Setup.
async fn delegate(owner: &Keys, gateway: &Keys) {
    let now = Timestamp::now().as_secs();
    accepted(
        Delegation::grant(gateway.public_key(), now + 86_400, now)
            .unwrap()
            .sign_with_keys(owner)
            .unwrap(),
        "gateway delegation",
    )
    .await;
}

/// An agent whose profile attests `owner`, listed by the owner, and linked by
/// one NIP-OA sign-in.
async fn owned_agent(owner: &Keys, name: &str) -> Keys {
    let agent = Keys::generate();
    let auth = buzz_sdk::nip_oa::compute_auth_tag(owner, &agent.public_key(), "").unwrap();
    let parts: Vec<String> = serde_json::from_str(&auth).unwrap();
    let profile = EventBuilder::new(Kind::Metadata, json!({ "name": name }).to_string())
        .tags([Tag::parse(parts.iter().map(String::as_str)).unwrap()])
        .sign_with_keys(&agent)
        .unwrap();
    accepted(profile, "agent profile").await;
    let listing = EventBuilder::new(
        Kind::Custom(30177),
        json!({ "name": name, "runtime": "test" }).to_string(),
    )
    .tags(tags(&[&["d", &agent.public_key().to_hex()]]))
    .sign_with_keys(owner)
    .unwrap();
    accepted(listing, "agent listing").await;
    let mut client = BuzzTestClient::connect_unauthenticated(&relay_url())
        .await
        .expect("connect agent");
    client
        .authenticate_with_nip_oa(&agent, &buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap())
        .await
        .expect("agent NIP-OA sign-in");
    client.disconnect().await.ok();
    agent
}

/// The role `key` holds in the channel's relay-signed roster, if listed.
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

/// IDs of the channels `owner` belongs to that are named `name`.
async fn member_channels_named(owner: &Keys, name: &str) -> Vec<String> {
    ok(owner, &["channels", "list", "--member"])
        .await
        .as_array()
        .expect("channel list is an array")
        .iter()
        .filter(|channel| channel["name"] == name)
        .map(|channel| channel["channel_id"].as_str().unwrap().to_owned())
        .collect()
}

/// Step 1, as the plugin runs it.
async fn create_channel(
    owner: &Keys,
    id: &str,
    name: &str,
    visibility: &str,
) -> (i32, Value, String) {
    buzz(
        owner,
        &[
            "paseo",
            "channel",
            "create",
            &format!("--id={id}"),
            &format!("--name={name}"),
            &format!("--visibility={visibility}"),
            "--description=New workspace e2e",
        ],
    )
    .await
}

/// Step 2, as the plugin runs it.
async fn create_workspace(
    owner: &Keys,
    slug: &str,
    channel: &str,
    gateway: &PublicKey,
) -> (i32, Value, String) {
    buzz(
        owner,
        &[
            "paseo",
            "workspace",
            "create",
            &format!("--slug={slug}"),
            "--name=New Workspace E2E",
            &format!("--channel={channel}"),
            &format!("--gateway={}", gateway.to_hex()),
            "--source=https://github.com/voltagecloud/ghost-kitchen",
        ],
    )
    .await
}

/// The whole flow: channel, workspace with the gateway, agents private and
/// shared, with a failure after the channel and a retry that reuses it.
#[tokio::test]
#[ignore]
async fn a_failure_after_the_channel_retries_with_the_same_channel() {
    let owner = Keys::generate();
    let gateway = Keys::generate();
    let ada = owned_agent(&owner, "Ada").await;
    let bea = owned_agent(&owner, "Bea").await;
    let id = Uuid::new_v4().to_string();
    let name = format!(
        "new-workspace-e2e-{}",
        &Uuid::new_v4().simple().to_string()[..10]
    );
    let slug = format!("nw-{}", &Uuid::new_v4().simple().to_string()[..12]);

    // Step 1: the owner's private channel, owned by the owner.
    let (code, created, stderr) = create_channel(&owner, &id, &name, "private").await;
    assert_eq!(code, 0, "{created} {stderr}");
    assert_eq!(created["channel_id"], id.as_str());
    assert_eq!(created["created"], true);
    assert_eq!(created["owner"], true);
    assert_eq!(created["visibility"], "private");
    assert_eq!(created["name"], name.as_str());
    assert_eq!(created["description"], "New workspace e2e");
    assert_eq!(
        role(&owner, &id, &owner.public_key()).await.as_deref(),
        Some("owner")
    );

    // Injected failure after the channel: the gateway has no delegation yet,
    // so step 2 is refused before anything is written.
    let (code, value, stderr) = create_workspace(&owner, &slug, &id, &gateway.public_key()).await;
    assert_ne!(
        code, 0,
        "workspace create must fail without a delegation: {value}"
    );
    assert!(
        stderr.contains("the gateway has no active delegation"),
        "{stderr}"
    );
    let workspaces = ok(&owner, &["paseo", "workspace", "list"]).await;
    assert!(
        !workspaces
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["slug"] == slug.as_str()),
        "a refused workspace create writes nothing: {workspaces}"
    );
    assert_eq!(role(&owner, &id, &gateway.public_key()).await, None);

    // Daemon setup delegates the gateway; the retry starts again at step 1
    // with the same channel ID and finds the channel instead of creating one.
    delegate(&owner, &gateway).await;
    let (code, again, stderr) = create_channel(&owner, &id, &name, "private").await;
    assert_eq!(code, 0, "{again} {stderr}");
    assert_eq!(again["channel_id"], id.as_str());
    assert_eq!(again["created"], false, "the retry must reuse the channel");
    assert_eq!(member_channels_named(&owner, &name).await, vec![id.clone()]);
    // A retry that asks for other settings never adopts the existing channel.
    let (code, value, stderr) = create_channel(&owner, &id, &name, "open").await;
    assert_eq!(code, 5, "{value} {stderr}");
    assert!(stderr.contains("channel_differs"), "{stderr}");
    assert_channel_failure(&stderr, json!({"outcome":"differs"}));
    assert_eq!(member_channels_named(&owner, &name).await, vec![id.clone()]);

    // Step 2: the workspace, with the gateway added and confirmed.
    let (code, workspace, stderr) =
        create_workspace(&owner, &slug, &id, &gateway.public_key()).await;
    assert_eq!(code, 0, "{workspace} {stderr}");
    assert_eq!(workspace["accepted"], true);
    assert_eq!(
        role(&owner, &id, &gateway.public_key()).await.as_deref(),
        Some("member")
    );
    let listed = ok(&owner, &["paseo", "workspace", "list"]).await;
    let entry = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["slug"] == slug.as_str())
        .unwrap_or_else(|| panic!("workspace not listed: {listed}"));
    assert_eq!(entry["channel"], id.as_str());
    assert_eq!(
        entry["sources"],
        json!(["https://github.com/voltagecloud/ghost-kitchen"])
    );
    // A step whose reply was lost is rerun unchanged.
    let (code, rerun, stderr) = create_workspace(&owner, &slug, &id, &gateway.public_key()).await;
    assert_eq!(code, 0, "{rerun} {stderr}");
    assert_eq!(rerun["unchanged"], true);

    // Step 3: one agent private, one shared, confirmed by the set's re-read
    // and by a fresh show.
    let changes = json!({ "changes": [
        { "channel_id": id, "agent": ada.public_key().to_hex(), "state": "private" },
        { "channel_id": id, "agent": bea.public_key().to_hex(), "state": "shared" },
    ]});
    let (code, report, stderr) = buzz_as(
        &owner,
        None,
        &["paseo", "channel-agents", "set"],
        &changes.to_string(),
    )
    .await;
    assert_eq!(code, 0, "{report} {stderr}");
    let results = report["results"].as_array().unwrap();
    assert!(results.iter().all(|r| r["ok"] == true), "{report}");
    assert_eq!(results[0]["confirmed"], "private");
    assert_eq!(results[1]["confirmed"], "shared");
    let show = ok(&owner, &["paseo", "channel-agents", "show"]).await;
    let state = |agent: &Keys| {
        show["pairs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["channel_id"] == id.as_str() && p["agent"] == agent.public_key().to_hex())
            .map(|p| p["state"].clone())
    };
    assert_eq!(state(&ada), Some(json!("private")), "{show}");
    assert_eq!(state(&bea), Some(json!("shared")), "{show}");
    assert!(show["channels"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["channel_id"] == id.as_str() && c["private"] == true));

    // Still one channel with this name after the whole flow.
    assert_eq!(member_channels_named(&owner, &name).await, vec![id]);
}

/// Names follow the relay's rule: open names are unique ignoring case and are
/// checked before writing; private names may repeat. The relay texts the CLI
/// classifies are pinned here, and only the owner's direct key may create.
#[tokio::test]
#[ignore]
async fn channel_names_follow_the_relay_rule_and_refusals_write_nothing() {
    let owner = Keys::generate();
    let other = Keys::generate();
    let name = format!("nw-taken-{}", &Uuid::new_v4().simple().to_string()[..10]);
    let upper = name.to_uppercase();
    accepted(
        create_event(&other, &Uuid::new_v4().to_string(), &name, "open"),
        "other's open channel",
    )
    .await;

    // The check reads the relay's rule without writing.
    let check = |visibility: &'static str| {
        let owner = owner.clone();
        let upper = upper.clone();
        async move {
            ok(
                &owner,
                &[
                    "paseo",
                    "channel",
                    "create",
                    "--check",
                    &format!("--name={upper}"),
                    &format!("--visibility={visibility}"),
                ],
            )
            .await
        }
    };
    assert_eq!(check("open").await["taken"], true);
    assert_eq!(check("private").await["taken"], false);

    // A taken open name is refused before anything is written.
    let id = Uuid::new_v4().to_string();
    let (code, value, stderr) = create_channel(&owner, &id, &upper, "open").await;
    assert_eq!(code, 5, "{value} {stderr}");
    assert!(stderr.contains("channel_name_taken"), "{stderr}");
    assert_channel_failure(&stderr, json!({"outcome":"refused","code":"name_taken"}));
    assert!(member_channels_named(&owner, &upper).await.is_empty());
    assert_eq!(role(&owner, &id, &owner.public_key()).await, None);

    // The relay's own refusals, which `paseo channel create` classifies when a
    // name is taken between its check and its write, or an ID is reused.
    let (taken, message) = submit(&create_event(&owner, &id, &upper, "open")).await;
    println!("relay refused a taken name: {message}");
    assert!(
        !taken && message.starts_with("invalid:") && message.contains("already exists"),
        "{message}"
    );
    let private = Uuid::new_v4().to_string();
    accepted(
        create_event(&owner, &private, &name, "private"),
        "private channel with a repeated name",
    )
    .await;
    let (reused, message) =
        submit(&create_event(&owner, &private, "another-name", "private")).await;
    println!("relay refused a reused ID: {message}");
    assert!(
        !reused && message == "duplicate: channel already exists",
        "{message}"
    );

    // Private names may repeat, through the CLI too.
    let (code, value, stderr) =
        create_channel(&owner, &Uuid::new_v4().to_string(), &name, "private").await;
    assert_eq!(code, 0, "{value} {stderr}");
    assert_eq!(value["created"], true);
    assert_eq!(member_channels_named(&owner, &name).await.len(), 2);

    // An ID that names a channel someone else owns is never adopted.
    let foreign = Uuid::new_v4().to_string();
    let foreign_name = format!("foreign-{foreign}");
    accepted(
        create_event(&other, &foreign, &foreign_name, "open"),
        "other's channel",
    )
    .await;
    let (code, value, stderr) = create_channel(&owner, &foreign, &foreign_name, "open").await;
    assert_ne!(code, 0, "{value}");
    assert!(stderr.contains("channel_id_taken"), "{stderr}");
    assert_channel_failure(&stderr, json!({"outcome":"id_taken"}));

    // A delegated key cannot create the owner's channel.
    let agent = Keys::generate();
    let auth = buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap();
    let delegated = Uuid::new_v4().to_string();
    let (code, value, stderr) = buzz_as(
        &agent,
        Some(&auth),
        &[
            "paseo",
            "channel",
            "create",
            &format!("--id={delegated}"),
            "--name=delegated",
            "--visibility=private",
        ],
        "",
    )
    .await;
    assert_eq!(code, 3, "{value} {stderr}");
    assert!(stderr.contains("owner's direct signing key"), "{stderr}");
    assert_channel_failure(
        &stderr,
        json!({"outcome":"refused","code":"owner_key_required"}),
    );
    assert_eq!(role(&owner, &delegated, &agent.public_key()).await, None);
}
