//! End-to-end tests of hosted channel management against a real relay
//! (`docs/hosted-channel-management.md`).
//!
//! The hosted daemon holds only its gateway key. Every test runs the built
//! `buzz` binary as that key, with the commands the hosted Paseo plugin runs,
//! while the owner's key stays offline after setup. The relay decides each
//! request against the owner's live grant, its permission tags and the
//! owner's current channel role, so refusals are also checked with raw
//! gateway-signed requests that bypass the CLI's own planning.
//!
//! # Running
//!
//! Start the relay (`./scripts/start-relay-for-tests.sh`), build the CLI,
//! then run:
//!
//! ```text
//! cargo build -p buzz-cli
//! BUZZ_CLI_BIN=$PWD/target/debug/buzz RELAY_URL=ws://localhost:3000 \
//!   cargo test -p buzz-test-client --test e2e_paseo_delegated_channels -- --ignored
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

/// `KIND_PASEO_DELEGATED_CHANNEL_ACTION`.
const DELEGATED: u16 = 40720;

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

/// Run `buzz --format json <args>` as `keys` and return its exit code,
/// stdout JSON (`Null` when there is none) and stderr.
async fn buzz(keys: &Keys, args: &[&str], stdin: &str) -> (i32, Value, String) {
    let home = std::env::temp_dir().join(format!("buzz-e2e-delegated-{}", Uuid::new_v4()));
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

/// Run a command that must succeed and return its JSON.
async fn ok(keys: &Keys, args: &[&str]) -> Value {
    let (code, value, stderr) = buzz(keys, args, "").await;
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
        _ => (false, text),
    }
}

async fn accepted(event: Event, what: &str) {
    let (ok, message) = submit(&event).await;
    assert!(ok && !message.starts_with("duplicate"), "{what}: {message}");
}

/// Submit an event the relay must refuse and return its text.
async fn refused(event: Event, text: &str) {
    let (ok, message) = submit(&event).await;
    println!("relay refused kind {}: {message}", event.kind.as_u16());
    assert!(!ok, "the relay accepted an event it must refuse: {message}");
    assert!(message.contains(text), "expected {text:?}: {message}");
}

fn tags(values: &[&[&str]]) -> Vec<Tag> {
    values
        .iter()
        .map(|tag| Tag::parse(tag.iter().copied()).unwrap())
        .collect()
}

/// A raw gateway-signed membership request, as `delegated.rs` builds it.
fn member_request(
    gateway: &Keys,
    owner: &PublicKey,
    channel: &str,
    person: &PublicKey,
    change: &str,
) -> Event {
    EventBuilder::new(
        Kind::Custom(DELEGATED),
        json!({"owner": owner, "action": {"member": {
            "channel": channel, "pubkey": person, "change": change,
        }}})
        .to_string(),
    )
    .tags(tags(&[&["h", channel], &["nonce", &nonce()]]))
    .sign_with_keys(gateway)
    .unwrap()
}

/// Publish the owner's grant to `gateway` with exactly `permissions`, as
/// `buzz gateway grant` and Ghost Kitchen Setup sign it.
async fn grant(owner: &Keys, gateway: &Keys, permissions: &[&str]) -> Value {
    let mut args = vec![
        "gateway".to_owned(),
        "grant".to_owned(),
        gateway.public_key().to_hex(),
    ];
    for permission in permissions {
        args.push(format!("--permission={permission}"));
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    ok(owner, &args).await
}

/// An installation from before this change: a grant without permission tags.
async fn legacy_grant(owner: &Keys, gateway: &Keys) {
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

/// `buzz paseo delegation`, as the hosted Setup screen reads it.
async fn delegation(gateway: &Keys, owner: &Keys) -> Value {
    ok(
        gateway,
        &[
            "paseo",
            "delegation",
            &format!("--owner={}", owner.public_key().to_hex()),
        ],
    )
    .await
}

/// `workspace create-for-owner`, as the hosted New workspace form runs it.
async fn create_for_owner(
    gateway: &Keys,
    owner: &Keys,
    request: &str,
    created_at: u64,
    name: &str,
) -> (i32, Value, String) {
    buzz(
        gateway,
        &[
            "paseo",
            "workspace",
            "create-for-owner",
            &format!("--owner={}", owner.public_key().to_hex()),
            &format!("--request={request}"),
            &format!("--created-at={created_at}"),
        ],
        name,
    )
    .await
}

/// `channel-members set --owner` with one change; returns its result.
async fn set_one(
    gateway: &Keys,
    owner: &Keys,
    channel: &str,
    key: &PublicKey,
    role: &str,
) -> Value {
    let input = json!({"changes": [{"channel_id": channel, "pubkey": key.to_hex(), "role": role}]});
    let (code, report, stderr) = buzz(
        gateway,
        &[
            "paseo",
            "channel-members",
            "set",
            &format!("--owner={}", owner.public_key().to_hex()),
        ],
        &input.to_string(),
    )
    .await;
    let result = report["results"]
        .as_array()
        .and_then(|results| results.first())
        .unwrap_or_else(|| panic!("set report without results: {report}\nstderr: {stderr}"))
        .clone();
    assert_eq!(code == 0, result["ok"], "exit status matches: {report}");
    result
}

fn assert_done(result: &Value, role: &str) {
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["confirmed"], role, "{result}");
}

fn assert_refused_locally(result: &Value, reason: &str) {
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(result["reason"], reason, "{result}");
    assert_eq!(result["write"], Value::Null, "nothing sent: {result}");
}

fn nonce() -> String {
    Uuid::new_v4().to_string()
}

/// A stream channel `creator` owns.
async fn create_channel(creator: &Keys, visibility: &str) -> String {
    let id = Uuid::new_v4().to_string();
    let event = EventBuilder::new(Kind::Custom(9007), "")
        .tags(tags(&[
            &["h", &id],
            &["name", &format!("delegated-e2e-{id}")],
            &["channel_type", "stream"],
            &["visibility", visibility],
        ]))
        .sign_with_keys(creator)
        .unwrap();
    accepted(event, "create channel").await;
    id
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
    accepted(event, "put member").await;
}

async fn profile(keys: &Keys, name: &str) {
    let event = EventBuilder::new(Kind::Metadata, json!({ "name": name }).to_string())
        .sign_with_keys(keys)
        .unwrap();
    accepted(event, "profile").await;
}

/// An agent whose profile attests `owner`, listed by the owner, and linked by
/// one NIP-OA sign-in, so the relay records it as the owner's agent.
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

fn nip98_post_header(keys: &Keys, url: &str, body: &str) -> String {
    let event = EventBuilder::new(Kind::Custom(27_235), "")
        .tags(tags(&[
            &["u", url],
            &["method", "POST"],
            &["payload", &hex::encode(Sha256::digest(body.as_bytes()))],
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

/// A person with a plain profile, admitted to the community through a real
/// invite claim.
async fn person(inviter: &Keys, name: &str) -> Keys {
    let keys = Keys::generate();
    let code = invite_post(inviter, "/api/invites", "{}").await["code"]
        .as_str()
        .expect("invite code")
        .to_owned();
    let claim = invite_post(
        &keys,
        "/api/invites/claim",
        &json!({ "code": code }).to_string(),
    )
    .await;
    assert_eq!(claim["status"], "joined", "{claim}");
    profile(&keys, name).await;
    keys
}

/// The roles in the relay-signed roster of `channel`, read without the CLI.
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

async fn role(reader: &Keys, channel: &str, key: &PublicKey) -> Option<String> {
    roster(reader, channel)
        .await
        .into_iter()
        .find(|(member, _)| *member == key.to_hex())
        .map(|(_, role)| role)
}

/// The single-element tags of the channel's relay-signed kind 39000.
async fn metadata_tags(reader: &Keys, channel: &str) -> Vec<String> {
    let mut ws = BuzzTestClient::connect(&relay_url(), reader)
        .await
        .expect("connect reader");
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
        .iter()
        .max_by_key(|event| event.created_at)
        .map(|event| {
            event
                .tags
                .iter()
                .filter_map(|tag| match tag.as_slice() {
                    [name] => Some(name.clone()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The workspaces `reader` lists for `owner`.
async fn workspaces(reader: &Keys, owner: &Keys) -> Vec<Value> {
    let mut args = vec!["paseo", "workspace", "list"];
    let flag = format!("--owner={}", owner.public_key().to_hex());
    if reader.public_key() != owner.public_key() {
        args.push(&flag);
    }
    ok(reader, &args)
        .await
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn slug_of(name: &str) -> String {
    name.to_lowercase().replace(' ', "-")
}

/// A delegate without the permission is denied and nothing is written; the
/// owner upgrades the existing installation once, renewal keeps the choice,
/// the first request retried with the same ID then commits, and revocation
/// denies again.
#[tokio::test]
#[ignore]
async fn create_is_denied_without_the_permission_and_allowed_after_upgrade() {
    let inviter = relay_owner().await;
    let owner = person(&inviter, "Owner").await;
    let gateway = Keys::generate();
    profile(&gateway, "Hosted daemon").await;
    let request = Uuid::new_v4().to_string();
    let created_at = Timestamp::now().as_secs();
    let name = format!("Hosted {}", &Uuid::new_v4().simple().to_string()[..8]);

    // No grant at all.
    let (code, value, stderr) =
        create_for_owner(&gateway, &owner, &request, created_at, &name).await;
    assert_ne!(code, 0, "{value}");
    assert!(stderr.contains("no active delegation"), "{stderr}");

    // An existing installation: a live grant without permission tags.
    legacy_grant(&owner, &gateway).await;
    let status = delegation(&gateway, &owner).await;
    assert_eq!(status["active"], true, "{status}");
    assert_eq!(status["permissions"], json!([]), "{status}");
    let (code, value, stderr) =
        create_for_owner(&gateway, &owner, &request, created_at, &name).await;
    assert_ne!(code, 0, "{value}");
    assert!(
        stderr.contains("does not include the channel-create permission"),
        "{stderr}"
    );
    let (code, _, stderr) = buzz(
        &gateway,
        &[
            "paseo",
            "channel-members",
            "show",
            &format!("--owner={}", owner.public_key().to_hex()),
        ],
        "",
    )
    .await;
    assert_ne!(code, 0);
    assert!(stderr.contains("Manage channel members"), "{stderr}");
    // Nothing was written by the refused attempts.
    assert!(workspaces(&owner, &owner).await.is_empty());
    assert_eq!(role(&owner, &request, &owner.public_key()).await, None);

    // Upgrade once from the owner's key, as Ghost Kitchen Setup does on renewal.
    grant(&owner, &gateway, &["channel-create"]).await;
    // A later renewal without a choice keeps the permission.
    grant(&owner, &gateway, &[]).await;
    let status = delegation(&gateway, &owner).await;
    assert_eq!(status["permissions"], json!(["channel-create"]), "{status}");
    // Ghost Kitchen Setup on the personal host shows the current grant from here.
    let onboarding = ok(
        &owner,
        &[
            "paseo",
            "onboarding",
            &format!("--manager={}", Keys::generate().public_key().to_hex()),
            &format!("--gateway={}", gateway.public_key().to_hex()),
        ],
    )
    .await;
    assert_eq!(
        onboarding["gateway_permissions"],
        json!(["channel-create"]),
        "{onboarding}"
    );

    // The refused request, retried with the same ID and signing time, commits.
    let (code, created, stderr) =
        create_for_owner(&gateway, &owner, &request, created_at, &name).await;
    assert_eq!(code, 0, "{created} {stderr}");
    assert_eq!(created["channel"], request.as_str());
    assert_eq!(
        role(&owner, &request, &owner.public_key()).await.as_deref(),
        Some("owner")
    );

    // Revocation denies the next request.
    ok(
        &owner,
        &["gateway", "revoke", &gateway.public_key().to_hex()],
    )
    .await;
    let (code, value, stderr) = create_for_owner(
        &gateway,
        &owner,
        &Uuid::new_v4().to_string(),
        Timestamp::now().as_secs(),
        &format!("{name} two"),
    )
    .await;
    assert_ne!(code, 0, "{value}");
    assert!(stderr.contains("no active delegation"), "{stderr}");
    // The owner still lists the workspace the revoked gateway created.
    let listed = workspaces(&owner, &owner).await;
    let [workspace] = listed.as_slice() else {
        panic!("one workspace expected after revocation: {listed:?}");
    };
    assert_eq!(workspace["channel"], request.as_str());
    assert_eq!(workspace["signer"], gateway.public_key().to_hex());
}

/// A delegated create makes a private channel the owner owns, with the
/// gateway as a member and the owner's agents enrolled, and a workspace both
/// keys list. A lost reply is retried exactly; another request reusing the ID
/// is refused and changes nothing.
#[tokio::test]
#[ignore]
async fn delegated_create_is_owned_by_the_owner_and_retries_exactly() {
    let inviter = relay_owner().await;
    let owner = person(&inviter, "Owner").await;
    let agent = owned_agent(&owner, "Ada").await;
    let gateway = Keys::generate();
    profile(&gateway, "Hosted daemon").await;
    grant(&owner, &gateway, &["channel-create"]).await;
    let request = Uuid::new_v4().to_string();
    let created_at = Timestamp::now().as_secs();
    let name = format!("Hosted {}", &Uuid::new_v4().simple().to_string()[..8]);

    let (code, created, stderr) =
        create_for_owner(&gateway, &owner, &request, created_at, &name).await;
    assert_eq!(code, 0, "{created} {stderr}");
    assert_eq!(created["accepted"], true);
    assert_eq!(created["slug"], slug_of(&name));
    let roster_now = roster(&owner, &request).await;
    let role_in = |key: &PublicKey| {
        roster_now
            .iter()
            .find(|(member, _)| *member == key.to_hex())
            .map(|(_, role)| role.clone())
    };
    assert_eq!(role_in(&owner.public_key()).as_deref(), Some("owner"));
    assert_eq!(role_in(&gateway.public_key()).as_deref(), Some("member"));
    assert!(role_in(&agent.public_key()).is_some(), "{roster_now:?}");
    assert!(
        metadata_tags(&owner, &request)
            .await
            .contains(&"private".to_owned()),
        "a delegated create is private"
    );

    for reader in [&owner, &gateway] {
        let listed = workspaces(reader, &owner).await;
        let [workspace] = listed.as_slice() else {
            panic!("one workspace expected: {listed:?}");
        };
        assert_eq!(workspace["channel"], request.as_str());
        assert_eq!(workspace["owner"], owner.public_key().to_hex());
        assert_eq!(workspace["signer"], gateway.public_key().to_hex());
    }

    // The reply was lost: the exact retry returns the committed result.
    let (code, again, stderr) =
        create_for_owner(&gateway, &owner, &request, created_at, &name).await;
    assert_eq!(code, 0, "{again} {stderr}");
    assert_eq!(again["channel"], request.as_str());
    assert_eq!(workspaces(&owner, &owner).await.len(), 1);

    // Another request with the same ID is refused and writes nothing.
    let other = format!("{name} other");
    let (code, value, stderr) =
        create_for_owner(&gateway, &owner, &request, created_at, &other).await;
    assert_ne!(code, 0, "{value}");
    assert!(stderr.contains("already exists"), "{stderr}");
    assert_eq!(workspaces(&owner, &owner).await.len(), 1);
}

/// `create-for-owner` with an explicit agent selection, as the hosted team
/// form runs it.
async fn create_selecting(
    gateway: &Keys,
    owner: &Keys,
    request: &str,
    created_at: u64,
    name: &str,
    agents: &[&Keys],
) -> (i32, Value, String) {
    let keys: Vec<String> = agents
        .iter()
        .map(|agent| agent.public_key().to_hex())
        .collect();
    let selection = if keys.is_empty() {
        "--agents".to_owned()
    } else {
        format!("--agents={}", keys.join(","))
    };
    buzz(
        gateway,
        &[
            "paseo",
            "workspace",
            "create-for-owner",
            &format!("--owner={}", owner.public_key().to_hex()),
            &format!("--request={request}"),
            &format!("--created-at={created_at}"),
            &selection,
        ],
        name,
    )
    .await
}

/// The hosted team form for two people: of the owner's two agents only the
/// chosen one joins, the teammate joins through the member permission, and a
/// retry after a lost reply changes nothing. A solo create with no agent
/// selected adds no agent, and a key the owner does not own is refused.
#[tokio::test]
#[ignore]
async fn team_create_enrolls_only_the_chosen_agents_and_people() {
    let inviter = relay_owner().await;
    let owner = person(&inviter, "Owner").await;
    let teammate = person(&inviter, "Graham").await;
    let ada = owned_agent(&owner, "Ada").await;
    let bo = owned_agent(&owner, "Bo").await;
    let gateway = Keys::generate();
    profile(&gateway, "Hosted daemon").await;
    grant(&owner, &gateway, &["channel-create", "channel-members"]).await;

    // The form loads every agent the owner lists, attests and has not archived.
    let listed = ok(
        &gateway,
        &[
            "paseo",
            "workspace",
            "owner-agents",
            &format!("--owner={}", owner.public_key().to_hex()),
        ],
    )
    .await;
    let mut names: Vec<&str> = listed["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|agent| agent["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["Ada", "Bo"], "{listed}");

    let request = Uuid::new_v4().to_string();
    let created_at = Timestamp::now().as_secs();
    let name = format!("Team {}", &Uuid::new_v4().simple().to_string()[..8]);
    let (code, created, stderr) =
        create_selecting(&gateway, &owner, &request, created_at, &name, &[&ada]).await;
    assert_eq!(code, 0, "{created} {stderr}");
    assert_eq!(
        created["agents"]["joined"],
        json!([ada.public_key().to_hex()])
    );
    assert_eq!(created["agents"]["not_joined"], json!([]));
    assert_eq!(
        set_one(&gateway, &owner, &request, &teammate.public_key(), "member").await["ok"],
        true
    );

    let mut members = roster(&owner, &request).await;
    members.sort();
    let mut expected = vec![
        (owner.public_key().to_hex(), "owner".to_owned()),
        (gateway.public_key().to_hex(), "member".to_owned()),
        (ada.public_key().to_hex(), "member".to_owned()),
        (teammate.public_key().to_hex(), "member".to_owned()),
    ];
    expected.sort();
    assert_eq!(members, expected, "exactly the reviewed people and agents");
    assert_eq!(role(&owner, &request, &bo.public_key()).await, None);
    assert!(metadata_tags(&owner, &request)
        .await
        .contains(&"private".to_owned()));

    // A lost reply: the same request and selection, then the same add.
    let (code, again, stderr) =
        create_selecting(&gateway, &owner, &request, created_at, &name, &[&ada]).await;
    assert_eq!(code, 0, "{again} {stderr}");
    assert_eq!(
        again["agents"]["joined"],
        json!([ada.public_key().to_hex()])
    );
    assert_eq!(
        set_one(&gateway, &owner, &request, &teammate.public_key(), "member").await["ok"],
        true
    );
    assert_eq!(roster(&owner, &request).await.len(), 4);
    assert_eq!(workspaces(&owner, &owner).await.len(), 1);

    // Solo: no agent selected, nobody else added.
    let solo = Uuid::new_v4().to_string();
    let solo_name = format!("Solo {}", &Uuid::new_v4().simple().to_string()[..8]);
    let (code, created, stderr) =
        create_selecting(&gateway, &owner, &solo, created_at, &solo_name, &[]).await;
    assert_eq!(code, 0, "{created} {stderr}");
    assert_eq!(created["agents"]["joined"], json!([]));
    let mut members = roster(&owner, &solo).await;
    members.sort();
    let mut expected = vec![
        (owner.public_key().to_hex(), "owner".to_owned()),
        (gateway.public_key().to_hex(), "member".to_owned()),
    ];
    expected.sort();
    assert_eq!(members, expected);

    // A key the owner does not own never joins as an agent; nothing is written.
    let foreign = Uuid::new_v4().to_string();
    let (code, value, stderr) = create_selecting(
        &gateway,
        &owner,
        &foreign,
        created_at,
        &format!("{name} foreign"),
        &[&ada, &teammate],
    )
    .await;
    assert_ne!(code, 0, "{value}");
    assert!(stderr.contains("not one of the owner's agents"), "{stderr}");
    assert!(roster(&owner, &foreign).await.is_empty());
    assert_eq!(workspaces(&owner, &owner).await.len(), 2);
}

/// Without Manage channel members the team form cannot add a teammate: the
/// add is refused and the person stays out, so the owner adds them later.
#[tokio::test]
#[ignore]
async fn team_create_without_the_member_permission_leaves_teammates_to_the_owner() {
    let inviter = relay_owner().await;
    let owner = person(&inviter, "Owner").await;
    let teammate = person(&inviter, "Graham").await;
    let gateway = Keys::generate();
    profile(&gateway, "Hosted daemon").await;
    grant(&owner, &gateway, &["channel-create"]).await;
    assert_eq!(
        delegation(&gateway, &owner).await["permissions"],
        json!(["channel-create"])
    );

    let request = Uuid::new_v4().to_string();
    let name = format!("Team {}", &Uuid::new_v4().simple().to_string()[..8]);
    let (code, created, stderr) = create_selecting(
        &gateway,
        &owner,
        &request,
        Timestamp::now().as_secs(),
        &name,
        &[],
    )
    .await;
    assert_eq!(code, 0, "{created} {stderr}");
    let input = json!({"changes": [{"channel_id": request, "pubkey": teammate.public_key().to_hex(), "role": "member"}]});
    let (code, _, stderr) = buzz(
        &gateway,
        &[
            "paseo",
            "channel-members",
            "set",
            &format!("--owner={}", owner.public_key().to_hex()),
        ],
        &input.to_string(),
    )
    .await;
    assert_ne!(code, 0);
    assert!(
        stderr.contains("does not include Manage channel members"),
        "{stderr}"
    );
    assert_eq!(role(&owner, &request, &teammate.public_key()).await, None);
}

/// `--agents=<hex,…>`, bare `--agents` for none, or nothing (older clients).
fn agents_arg(agents: Option<&[&Keys]>) -> Option<String> {
    agents.map(|agents| {
        if agents.is_empty() {
            "--agents".to_owned()
        } else {
            let keys: Vec<String> = agents
                .iter()
                .map(|agent| agent.public_key().to_hex())
                .collect();
            format!("--agents={}", keys.join(","))
        }
    })
}

/// `workspace-request send`, as the hosted Request approval form runs it.
async fn send_request(gateway: &Keys, owner: &Keys, name: &str, agents: Option<&[&Keys]>) {
    let owner_arg = format!("--owner={}", owner.public_key().to_hex());
    let selection = agents_arg(agents);
    let mut args = vec!["paseo", "workspace-request", "send", owner_arg.as_str()];
    args.extend(selection.as_deref());
    let (code, value, stderr) = buzz(gateway, &args, name).await;
    assert_eq!(code, 0, "{value} {stderr}");
}

/// The owner's pending requests from `gateway`, as Workspace requests reads them.
async fn requests(owner: &Keys, gateway: &Keys) -> Vec<Value> {
    ok(
        owner,
        &[
            "paseo",
            "workspace-request",
            "list",
            &format!("--gateway={}", gateway.public_key().to_hex()),
        ],
    )
    .await["requests"]
        .as_array()
        .unwrap()
        .clone()
}

/// `workspace approve` into a new private channel, as Ghost Kitchen Setup runs it.
async fn approve(
    owner: &Keys,
    gateway: &Keys,
    channel: &str,
    name: &str,
    created_at: u64,
    teammate: Option<&Keys>,
    agents: Option<&[&Keys]>,
) -> (i32, Value, String) {
    let mut args = vec![
        "paseo".to_owned(),
        "workspace".to_owned(),
        "approve".to_owned(),
        format!("--name={name}"),
        format!("--channel={channel}"),
        format!("--gateway={}", gateway.public_key().to_hex()),
        format!("--created-at={created_at}"),
        format!("--new-channel={}", slug_of(name)),
    ];
    if let Some(teammate) = teammate {
        args.push(format!("--teammate={}", teammate.public_key().to_hex()));
    }
    args.extend(agents_arg(agents));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    buzz(owner, &args, "").await
}

fn sorted(mut members: Vec<(String, String)>) -> Vec<(String, String)> {
    members.sort();
    members
}

fn member(key: &Keys, role: &str) -> (String, String) {
    (key.public_key().to_hex(), role.to_owned())
}

/// Without the channel-create permission the hosted form asks for approval.
/// The request carries the chosen agents; the owner approves that subset and
/// the relay enrolls exactly it, also on a retry. An explicit empty choice
/// adds no agent; an older request without a choice keeps enrolling every
/// eligible agent; a key the owner does not own refuses the approval.
#[tokio::test]
#[ignore]
async fn a_request_carries_the_chosen_agents_into_the_owner_approval() {
    let inviter = relay_owner().await;
    let owner = person(&inviter, "Owner").await;
    let teammate = person(&inviter, "Graham").await;
    let ada = owned_agent(&owner, "Ada").await;
    let bo = owned_agent(&owner, "Bo").await;
    let gateway = Keys::generate();
    profile(&gateway, "Hosted daemon").await;
    grant(&owner, &gateway, &["none"]).await;
    let refused_name = format!("Direct {}", &Uuid::new_v4().simple().to_string()[..8]);
    let (code, _, stderr) = create_selecting(
        &gateway,
        &owner,
        &Uuid::new_v4().to_string(),
        Timestamp::now().as_secs(),
        &refused_name,
        &[&ada],
    )
    .await;
    assert_ne!(code, 0);
    assert!(stderr.contains("channel-create permission"), "{stderr}");

    // Two people, one of two agents.
    let name = format!("Team {}", &Uuid::new_v4().simple().to_string()[..8]);
    send_request(&gateway, &owner, &name, Some(&[&ada])).await;
    let pending = requests(&owner, &gateway).await;
    let request = pending
        .iter()
        .find(|request| request["name"] == name.as_str())
        .unwrap();
    assert_eq!(
        request["agents"],
        json!([ada.public_key().to_hex()]),
        "{request}"
    );

    let channel = Uuid::new_v4().to_string();
    let created_at = Timestamp::now().as_secs();
    let (code, approved, stderr) = approve(
        &owner,
        &gateway,
        &channel,
        &name,
        created_at,
        Some(&teammate),
        Some(&[&ada]),
    )
    .await;
    assert_eq!(code, 0, "{approved} {stderr}");
    assert_eq!(
        approved["agents"]["joined"],
        json!([ada.public_key().to_hex()])
    );
    let expected = sorted(vec![
        member(&owner, "owner"),
        member(&gateway, "member"),
        member(&teammate, "member"),
        member(&ada, "member"),
    ]);
    assert_eq!(
        sorted(roster(&owner, &channel).await),
        expected,
        "Bo stays out"
    );

    // The reply was lost: the same request and list again changes nothing.
    let (code, again, stderr) = approve(
        &owner,
        &gateway,
        &channel,
        &name,
        created_at,
        Some(&teammate),
        Some(&[&ada]),
    )
    .await;
    assert_eq!(code, 0, "{again} {stderr}");
    assert_eq!(
        again["agents"]["joined"],
        json!([ada.public_key().to_hex()])
    );
    assert_eq!(sorted(roster(&owner, &channel).await), expected);
    // A replay with a different list returns the committed result and still
    // enrolls nobody: the list is decided only when the workspace commits.
    let (code, other, stderr) = approve(
        &owner,
        &gateway,
        &channel,
        &name,
        created_at,
        Some(&teammate),
        Some(&[&ada, &bo]),
    )
    .await;
    assert_eq!(code, 0, "{other} {stderr}");
    assert_eq!(
        other["agents"]["not_joined"],
        json!([bo.public_key().to_hex()])
    );
    assert_eq!(sorted(roster(&owner, &channel).await), expected);

    // Solo: an explicit empty choice.
    let solo = format!("Solo {}", &Uuid::new_v4().simple().to_string()[..8]);
    send_request(&gateway, &owner, &solo, Some(&[])).await;
    let pending = requests(&owner, &gateway).await;
    let request = pending
        .iter()
        .find(|request| request["name"] == solo.as_str())
        .unwrap();
    assert_eq!(request["agents"], json!([]));
    let solo_channel = Uuid::new_v4().to_string();
    let (code, approved, stderr) = approve(
        &owner,
        &gateway,
        &solo_channel,
        &solo,
        created_at,
        None,
        Some(&[]),
    )
    .await;
    assert_eq!(code, 0, "{approved} {stderr}");
    assert_eq!(
        sorted(roster(&owner, &solo_channel).await),
        sorted(vec![member(&owner, "owner"), member(&gateway, "member")])
    );

    // An older request names no agents, and its approval enrolls every one.
    let older = format!("Older {}", &Uuid::new_v4().simple().to_string()[..8]);
    send_request(&gateway, &owner, &older, None).await;
    let pending = requests(&owner, &gateway).await;
    let request = pending
        .iter()
        .find(|request| request["name"] == older.as_str())
        .unwrap();
    assert_eq!(request["agents"], Value::Null);
    let older_channel = Uuid::new_v4().to_string();
    let (code, approved, stderr) = approve(
        &owner,
        &gateway,
        &older_channel,
        &older,
        created_at,
        None,
        None,
    )
    .await;
    assert_eq!(code, 0, "{approved} {stderr}");
    assert_eq!(approved["agents"], Value::Null);
    assert!(role(&owner, &older_channel, &ada.public_key())
        .await
        .is_some());
    assert!(role(&owner, &older_channel, &bo.public_key())
        .await
        .is_some());

    // A key the owner does not own refuses the whole approval.
    let foreign = format!("Foreign {}", &Uuid::new_v4().simple().to_string()[..8]);
    let foreign_channel = Uuid::new_v4().to_string();
    let (code, value, stderr) = approve(
        &owner,
        &gateway,
        &foreign_channel,
        &foreign,
        created_at,
        None,
        Some(&[&ada, &teammate]),
    )
    .await;
    assert_ne!(code, 0, "{value}");
    assert!(stderr.contains("not one of the owner's agents"), "{stderr}");
    assert!(roster(&owner, &foreign_channel).await.is_empty());
}

/// Members and admins: each transition needs its own permission and the
/// owner's current role, an admin is demoted before removal, protected keys
/// are refused, and an exact retry is a no-op.
#[tokio::test]
#[ignore]
async fn member_changes_hold_permission_and_role_boundaries() {
    let inviter = relay_owner().await;
    let owner = person(&inviter, "Owner").await;
    let ana = person(&inviter, "Ana").await;
    let agent = owned_agent(&owner, "Ada").await;
    let gateway = Keys::generate();
    profile(&gateway, "Hosted daemon").await;
    grant(&owner, &gateway, &["channel-members"]).await;
    let team = create_channel(&owner, "private").await;
    put_member(&owner, &team, &gateway.public_key(), "member").await;
    let ana_key = ana.public_key();

    // The hosted screen shows the owner's channel, role and permissions.
    let snapshot = ok(
        &gateway,
        &[
            "paseo",
            "channel-members",
            "show",
            &format!("--owner={}", owner.public_key().to_hex()),
        ],
    )
    .await;
    assert_eq!(snapshot["acting_as"], "gateway", "{snapshot}");
    assert_eq!(snapshot["permissions"], json!(["channel-members"]));
    assert!(
        snapshot["channels"]
            .as_array()
            .unwrap()
            .iter()
            .any(|channel| channel["channel_id"] == team.as_str() && channel["role"] == "owner"),
        "{snapshot}"
    );

    // Add, with an exact retry that changes nothing.
    assert_done(
        &set_one(&gateway, &owner, &team, &ana_key, "member").await,
        "member",
    );
    let remove = member_request(&gateway, &owner.public_key(), &team, &ana_key, "remove");
    accepted(remove.clone(), "delegated remove").await;
    let (retried, message) = submit(&remove).await;
    assert!(retried && message.starts_with("duplicate"), "{message}");
    assert_eq!(role(&owner, &team, &ana_key).await, None);
    // Without a nonce, a repeat of an earlier change would read as a replay.
    refused(
        EventBuilder::new(
            Kind::Custom(DELEGATED),
            json!({"owner": owner.public_key(), "action": {"member": {
                "channel": team, "pubkey": ana_key, "change": "add",
            }}})
            .to_string(),
        )
        .tags(tags(&[&["h", &team]]))
        .sign_with_keys(&gateway)
        .unwrap(),
        "a nonce",
    )
    .await;
    // The same change again, within the same second, is a new request.
    assert_done(
        &set_one(&gateway, &owner, &team, &ana_key, "member").await,
        "member",
    );
    assert_eq!(
        role(&owner, &team, &ana_key).await.as_deref(),
        Some("member")
    );

    // Promotion needs Manage channel admins.
    assert_refused_locally(
        &set_one(&gateway, &owner, &team, &ana_key, "admin").await,
        "permission_missing",
    );
    refused(
        member_request(&gateway, &owner.public_key(), &team, &ana_key, "promote"),
        "does not include the channel-admins permission",
    )
    .await;

    // An admin is demoted before removal.
    put_member(&owner, &team, &ana_key, "admin").await;
    assert_refused_locally(
        &set_one(&gateway, &owner, &team, &ana_key, "absent").await,
        "demote_first",
    );
    refused(
        member_request(&gateway, &owner.public_key(), &team, &ana_key, "remove"),
        "demote",
    )
    .await;

    // With Manage channel admins too: demote, then remove.
    grant(&owner, &gateway, &["channel-members", "channel-admins"]).await;
    assert_done(
        &set_one(&gateway, &owner, &team, &ana_key, "member").await,
        "member",
    );
    assert_done(
        &set_one(&gateway, &owner, &team, &ana_key, "admin").await,
        "admin",
    );
    assert_done(
        &set_one(&gateway, &owner, &team, &ana_key, "member").await,
        "member",
    );
    assert_done(
        &set_one(&gateway, &owner, &team, &ana_key, "absent").await,
        "absent",
    );
    assert_eq!(role(&owner, &team, &ana_key).await, None);

    // The owner, the gateway and the owner's agents are never changed.
    for (target, change, text) in [
        (
            owner.public_key(),
            "remove",
            "its owner's or its own membership",
        ),
        (
            gateway.public_key(),
            "remove",
            "its owner's or its own membership",
        ),
        (agent.public_key(), "add", "through agent sharing"),
    ] {
        refused(
            member_request(&gateway, &owner.public_key(), &team, &target, change),
            text,
        )
        .await;
    }
    assert_eq!(
        role(&owner, &team, &owner.public_key()).await.as_deref(),
        Some("owner")
    );

    // In someone else's channel where the owner is a plain member, the
    // gateway may add (posting rights) but not remove or promote.
    let host = person(&inviter, "Host").await;
    let bo = person(&inviter, "Bo").await;
    let theirs = create_channel(&host, "private").await;
    put_member(&host, &theirs, &owner.public_key(), "member").await;
    put_member(&host, &theirs, &gateway.public_key(), "member").await;
    put_member(&host, &theirs, &bo.public_key(), "member").await;
    assert_refused_locally(
        &set_one(&gateway, &owner, &theirs, &bo.public_key(), "absent").await,
        "not_allowed",
    );
    refused(
        member_request(
            &gateway,
            &owner.public_key(),
            &theirs,
            &bo.public_key(),
            "remove",
        ),
        "current channel role",
    )
    .await;
    refused(
        member_request(
            &gateway,
            &owner.public_key(),
            &theirs,
            &bo.public_key(),
            "promote",
        ),
        "current channel role",
    )
    .await;
    assert_done(
        &set_one(&gateway, &owner, &theirs, &ana_key, "member").await,
        "member",
    );
    assert_eq!(
        role(&host, &theirs, &bo.public_key()).await.as_deref(),
        Some("member")
    );

    // Revoked: every change is refused at commit.
    ok(
        &owner,
        &["gateway", "revoke", &gateway.public_key().to_hex()],
    )
    .await;
    refused(
        member_request(
            &gateway,
            &owner.public_key(),
            &team,
            &bo.public_key(),
            "add",
        ),
        "no active delegation",
    )
    .await;
}
