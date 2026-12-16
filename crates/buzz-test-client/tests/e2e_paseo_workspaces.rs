//! End-to-end tests for the `buzz paseo workspace` writes that Ghost Kitchen Setup
//! drives: create with sources, replace and clear sources, and delete,
//! against a real relay. They also pin the CLI refusals that the plugin maps
//! to fixed words (`voltage/paseo-setup/server/workspaces.ts`).
//!
//! # Running
//!
//! Start the relay (`./scripts/start-relay-for-tests.sh`), build the CLI,
//! then run:
//!
//! ```text
//! cargo build -p buzz-cli
//! BUZZ_CLI_BIN=$PWD/target/debug/buzz RELAY_URL=ws://localhost:3000 \
//!   cargo test -p buzz-test-client --test e2e_paseo_workspaces -- --ignored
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

/// Run `buzz --format json <args>` as `keys` with only the variables it
/// needs, and return its exit code, stdout JSON and stderr.
async fn buzz(keys: &Keys, args: &[&str]) -> (i32, Value, String) {
    let home = std::env::temp_dir().join(format!("buzz-e2e-workspaces-{}", Uuid::new_v4()));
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
    let value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
    (output.status.code().unwrap_or(-1), value, stderr)
}

/// Run a command that must succeed and return its JSON.
async fn ok(keys: &Keys, args: &[&str]) -> Value {
    let (code, value, stderr) = buzz(keys, args).await;
    assert_eq!(code, 0, "buzz {args:?} failed: {value} {stderr}");
    value
}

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
    assert!(body["accepted"] == true, "{what}: {body}");
}

async fn create_channel(owner: &Keys) -> String {
    let value = ok(
        owner,
        &[
            "channels",
            "create",
            "--name",
            &format!("workspaces-e2e-{}", Uuid::new_v4()),
            "--type",
            "stream",
            "--visibility",
            "open",
        ],
    )
    .await;
    value["channel_id"]
        .as_str()
        .or_else(|| value["id"].as_str())
        .unwrap_or_else(|| panic!("no channel ID: {value}"))
        .to_owned()
}

/// A delegated gateway, as setup leaves one for Ghost Kitchen Setup to pass with `--gateway`.
async fn gateway(owner: &Keys) -> Keys {
    let gateway = Keys::generate();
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

async fn list(owner: &Keys) -> Vec<Value> {
    ok(owner, &["paseo", "workspace", "list"])
        .await
        .as_array()
        .cloned()
        .expect("workspace list is an array")
}

fn slug() -> String {
    format!("ws-{}", &Uuid::new_v4().simple().to_string()[..12])
}

/// The writes behind Ghost Kitchen Setup's First workspace and Workspaces sections,
/// read back through `workspace list` after each one.
#[tokio::test]
#[ignore]
async fn create_with_sources_then_replace_clear_and_delete() {
    let owner = Keys::generate();
    let gateway = gateway(&owner).await;
    let channel = create_channel(&owner).await;
    let slug = slug();
    let (a, b, c) = (
        "https://github.com/voltagecloud/ghost-kitchen",
        "https://github.com/o/a",
        "https://github.com/o/c",
    );
    let create = [
        "paseo".to_owned(),
        "workspace".into(),
        "create".into(),
        format!("--slug={slug}"),
        "--name=Payments Review".into(),
        format!("--channel={channel}"),
        format!("--gateway={}", gateway.public_key().to_hex()),
        format!("--source={a}"),
        format!("--source={b}"),
    ];
    let create: Vec<&str> = create.iter().map(String::as_str).collect();
    let created = ok(&owner, &create).await;
    assert_eq!(created["accepted"], true);
    assert_eq!(created["slug"], slug.as_str());
    let listed = list(&owner).await;
    assert_eq!(
        listed,
        vec![json!({
            "owner": owner.public_key().to_hex(),
            "signer": owner.public_key().to_hex(),
            "slug": slug,
            "name": "Payments Review",
            "channel": channel,
            "sources": [b, a],
            "directory": slug,
            "created_at": listed[0]["created_at"],
            "activity": "private",
        })]
    );
    assert_eq!(
        role(&owner, &channel, &gateway.public_key())
            .await
            .as_deref(),
        Some("member"),
        "create adds the gateway to the channel"
    );

    // A create whose reply was lost is retried with the same arguments.
    assert_eq!(ok(&owner, &create).await["unchanged"], true);
    let mut different = create.clone();
    different.pop();
    let (code, _, stderr) = buzz(&owner, &different).await;
    assert_eq!(code, 5);
    assert!(
        stderr.contains("already exists with different metadata"),
        "{stderr}"
    );

    ok(
        &owner,
        &[
            "paseo",
            "workspace",
            "update",
            &format!("--slug={slug}"),
            &format!("--source={c}"),
        ],
    )
    .await;
    let listed = list(&owner).await;
    assert_eq!(listed[0]["sources"], json!([c]));
    assert_eq!(
        listed[0]["name"], "Payments Review",
        "replacing sources keeps the name"
    );

    ok(
        &owner,
        &[
            "paseo",
            "workspace",
            "update",
            &format!("--slug={slug}"),
            "--clear-sources",
        ],
    )
    .await;
    assert_eq!(list(&owner).await[0]["sources"], json!([]));

    ok(
        &owner,
        &["paseo", "workspace", "delete", &format!("--slug={slug}")],
    )
    .await;
    assert_eq!(list(&owner).await, Vec::<Value>::new());
    assert_eq!(
        role(&owner, &channel, &gateway.public_key())
            .await
            .as_deref(),
        Some("member"),
        "delete keeps channel memberships"
    );
    let (code, _, stderr) = buzz(
        &owner,
        &["paseo", "workspace", "delete", &format!("--slug={slug}")],
    )
    .await;
    assert_eq!(code, 1);
    assert!(stderr.contains(r#""error":"not_found""#), "{stderr}");

    // The deletion fences its own second: an immediate re-create may be
    // refused as a concurrent change, and succeeds once the clock moves on.
    let mut refusals = 0;
    loop {
        let (code, _, stderr) = buzz(&owner, &create).await;
        if code == 0 {
            break;
        }
        assert!(stderr.contains("changed concurrently"), "{stderr}");
        refusals += 1;
        assert!(refusals < 5, "re-create never succeeded: {stderr}");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert_eq!(list(&owner).await[0]["sources"], json!([b, a]));
}

/// The refusals Ghost Kitchen Setup cannot predict from the owner's workspace list.
#[tokio::test]
#[ignore]
async fn create_refuses_a_slug_another_project_uses_and_invalid_sources() {
    let owner = Keys::generate();
    let channel = create_channel(&owner).await;
    let slug = slug();
    accepted(
        EventBuilder::new(Kind::Custom(30621), "")
            .tags([
                Tag::parse(["d", slug.as_str()]).unwrap(),
                Tag::parse(["name", "A forge project"]).unwrap(),
            ])
            .sign_with_keys(&owner)
            .unwrap(),
        "unmarked project",
    )
    .await;
    let (code, _, stderr) = buzz(
        &owner,
        &[
            "paseo",
            "workspace",
            "create",
            &format!("--slug={slug}"),
            "--name=Mine",
            &format!("--channel={channel}"),
        ],
    )
    .await;
    assert_ne!(code, 0);
    assert!(
        stderr.contains("project is not a marked Paseo workspace"),
        "{stderr}"
    );
    assert_eq!(
        list(&owner).await,
        Vec::<Value>::new(),
        "an unmarked project is not a workspace"
    );

    let (code, _, stderr) = buzz(
        &owner,
        &[
            "paseo",
            "workspace",
            "create",
            "--slug=other",
            &format!("--channel={channel}"),
            "--source=http://github.com/o/r",
        ],
    )
    .await;
    assert_eq!(code, 1);
    assert!(
        stderr.contains("source must be https://github.com/<owner>/<repo>"),
        "{stderr}"
    );
}
