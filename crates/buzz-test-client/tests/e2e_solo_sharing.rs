//! End-to-end tests for sharing a person's own agents in their solo channel,
//! against a real relay.
//!
//! A channel is solo when it is private and holds the owner and otherwise
//! only the owner's own agents and gateways. These tests check, with
//! throwaway keys:
//!
//! - owner-originated handoffs and returns work before sharing;
//! - enabling sharing does not invalidate an owner handoff on retry;
//! - `buzz paseo channel-agents share-solo`, the step the starter-team deploy
//!   and one-agent add run after their joins, shares a team built the way
//!   `buzz paseo import-team` builds it, and a retry writes nothing more;
//! - it writes nothing once another person is in the channel, or in an open
//!   channel, and `channel-members show` names exactly the agents shared;
//! - `paseo onboarding` reports each channel's `solo` and `people`, which
//!   Add one agent and the team channel step read.
//!
//! `import-team` itself cannot run here: its deploy needs the Sandbox manager
//! over a WSS relay. Its team channel, profiles, listings and joins are
//! built here with the same events.
//!
//! # Running
//!
//! Start the relay (`./scripts/start-relay-for-tests.sh`), build the CLI,
//! then run:
//!
//! ```text
//! cargo build -p buzz-cli
//! BUZZ_CLI_BIN=$PWD/target/debug/buzz RELAY_URL=ws://localhost:3000 \
//!   cargo test -p buzz-test-client --test e2e_solo_sharing -- --ignored
//! ```
//!
//! Seeding the relay owner that mints invites needs the relay's database
//! (`DATABASE_URL`, default `postgres://buzz:buzz_dev@localhost:5432/buzz`).

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use buzz_sdk::sharing::{policy, task, Grant};
use nostr::{Event, EventBuilder, Keys, Kind, PublicKey, Tag, Timestamp};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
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

/// Run `buzz --format json paseo <args>` as `owner` with only the variables
/// it needs, and return its exit status and stdout JSON.
async fn cli(owner: &Keys, args: &[&str]) -> (bool, Value, String) {
    let home = std::env::temp_dir().join(format!("buzz-e2e-solo-sharing-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&home).expect("create CLI home");
    let output = tokio::time::timeout(
        Duration::from_secs(60),
        tokio::process::Command::new(cli_bin())
            .args(["--format", "json", "paseo"])
            .args(args)
            .env_clear()
            .env("HOME", &home)
            .env("BUZZ_RELAY_URL", relay_http_url())
            .env("BUZZ_PRIVATE_KEY", owner.secret_key().to_secret_hex())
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
    let value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("CLI stdout is not JSON ({e}): {stdout}\nstderr: {stderr}"));
    (output.status.success(), value, stderr)
}

/// The deploy job's sharing step: `share-solo` for `agents` in `channel`.
async fn share_solo(owner: &Keys, channel: &str, agents: &[&PublicKey]) -> Value {
    let channel = format!("--channel={channel}");
    let agents: Vec<String> = agents
        .iter()
        .map(|agent| format!("--agent={}", agent.to_hex()))
        .collect();
    let mut args = vec!["channel-agents", "share-solo", channel.as_str()];
    args.extend(agents.iter().map(String::as_str));
    let (ok, report, stderr) = cli(owner, &args).await;
    println!("share-solo: {report}");
    assert_eq!(
        ok,
        report["results"]
            .as_array()
            .is_some_and(|results| results.iter().all(|result| result["ok"] == true)),
        "exit status must match the results: {report}\nstderr: {stderr}"
    );
    report
}

/// `buzz paseo onboarding`, the catalog Add one agent reads its channels from.
async fn onboarding(owner: &Keys) -> Value {
    let manager = Keys::generate().public_key().to_hex();
    let (ok, catalog, stderr) = cli(owner, &["onboarding", "--manager", &manager]).await;
    assert!(ok, "onboarding failed: {stderr}");
    catalog
}

fn field_of(show: &Value, channel: &str, field: &str) -> Value {
    show["channels"]
        .as_array()
        .and_then(|channels| channels.iter().find(|entry| entry["channel_id"] == channel))
        .unwrap_or_else(|| panic!("{channel} not listed: {show}"))[field]
        .clone()
}

fn solo_of(show: &Value, channel: &str) -> Value {
    show["channels"]
        .as_array()
        .and_then(|channels| channels.iter().find(|entry| entry["channel_id"] == channel))
        .unwrap_or_else(|| panic!("{channel} not listed: {show}"))["solo"]
        .clone()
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

/// Read as `reader` through the HTTP bridge, as the Sandbox manager reads
/// with the addressed agent's identity.
async fn query(reader: PublicKey, filter: Value) -> Result<Vec<Event>, ()> {
    let response = reqwest::Client::new()
        .post(format!("{}/query", relay_http_url()))
        .header("X-Pubkey", reader.to_hex())
        .header("Content-Type", "application/json")
        .body(json!([filter]).to_string())
        .send()
        .await
        .map_err(|_| ())?;
    if !response.status().is_success() {
        println!(
            "query {filter} refused: {}",
            response.text().await.unwrap_or_default()
        );
        return Err(());
    }
    response.json().await.map_err(|_| ())
}

async fn relay_key() -> PublicKey {
    let info: Value = reqwest::get(format!("{}/", relay_http_url()))
        .await
        .expect("relay info")
        .json()
        .await
        .expect("relay info JSON");
    PublicKey::parse(info["self"].as_str().expect("relay self key")).expect("relay key")
}

/// Run the sharing policy for `agent` on `event` against the relay, now.
async fn authorize(
    owner: &Keys,
    agent: &Keys,
    event: &Event,
) -> Result<policy::Task, policy::Error> {
    let reader = agent.public_key();
    policy::authorize(
        |filter| query(reader, filter),
        relay_key().await,
        owner.public_key(),
        reader,
        event,
        &[],
        Timestamp::now().as_secs(),
    )
    .await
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

/// A stream channel created by `creator`, as `import-team` creates its team channel.
async fn create_channel(creator: &Keys, visibility: &str) -> String {
    let id = Uuid::new_v4().to_string();
    let event = EventBuilder::new(Kind::Custom(9007), "")
        .tags(tags(&[
            &["h", &id],
            &["name", &format!("solo-sharing-e2e-{id}")],
            &["channel_type", "stream"],
            &["visibility", visibility],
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
            &["nonce", &nonce()],
        ]))
        .sign_with_keys(signer)
        .unwrap();
    accepted(event, "add member").await;
}

async fn profile(keys: &Keys, name: &str) {
    let event = EventBuilder::new(Kind::Metadata, json!({ "name": name }).to_string())
        .sign_with_keys(keys)
        .unwrap();
    accepted(event, "profile").await;
}

/// An agent the owner lists (kind:30177) and whose kind:0 attests the owner,
/// published the way `import-team` publishes each member.
async fn owned_agent(owner: &Keys, name: &str) -> Keys {
    let agent = Keys::generate();
    let auth = buzz_sdk::nip_oa::compute_auth_tag(owner, &agent.public_key(), "").unwrap();
    let auth: Vec<String> = serde_json::from_str(&auth).unwrap();
    let profile = EventBuilder::new(
        Kind::Metadata,
        json!({ "name": name, "display_name": name, "bot": true }).to_string(),
    )
    .tags([Tag::parse(auth.iter().map(String::as_str)).unwrap()])
    .sign_with_keys(&agent)
    .unwrap();
    accepted(profile, "agent profile").await;
    let listing = EventBuilder::new(
        Kind::Custom(30177),
        json!({ "parallelism": 1, "respond_to": "owner-only", "name": name }).to_string(),
    )
    .tags(tags(&[
        &["d", &agent.public_key().to_hex()],
        &["runtime", "voltage.remote-workspace/sandbox"],
    ]))
    .sign_with_keys(owner)
    .unwrap();
    accepted(listing, "agent listing").await;
    agent
}

/// The owner's current grant head for `agent` in `channel`, read without the CLI.
async fn grant_head(owner: &Keys, channel: &str, agent: &PublicKey) -> Option<Event> {
    let mut heads = query(
        owner.public_key(),
        json!({"kinds":[30180],"authors":[owner.public_key()],
            "#d":[format!("{}:{channel}", agent.to_hex())]}),
    )
    .await
    .expect("read grant");
    heads.sort_by_key(|event| event.created_at);
    heads.pop()
}

fn enabled(head: &Option<Event>) -> bool {
    head.as_ref()
        .and_then(|event| Grant::parse(event).ok())
        .is_some_and(|grant| grant.enabled)
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

async fn invite_post(keys: &Keys, path: &str, body: &str) -> Value {
    let url = format!("{}{}", relay_http_url(), path);
    let event = EventBuilder::new(Kind::Custom(27_235), "")
        .tags(tags(&[
            &["u", &url],
            &["method", "POST"],
            &["payload", &sha256_hex(body.as_bytes())],
            &["nonce", &nonce()],
        ]))
        .sign_with_keys(keys)
        .unwrap();
    let header = format!(
        "Nostr {}",
        BASE64.encode(serde_json::to_string(&event).unwrap())
    );
    let response = reqwest::Client::new()
        .post(&url)
        .header("Authorization", header)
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
/// invite claim, so the relay's signed member list names them.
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

/// An owner's private solo channel with `count` of their agents joined, as
/// `import-team` leaves its team channel before the deploys.
async fn solo_team(owner: &Keys, count: usize) -> (String, Vec<Keys>) {
    let channel = create_channel(owner, "private").await;
    let mut agents = Vec::new();
    for index in 0..count {
        let agent = owned_agent(owner, &format!("solo-e2e-agent-{index}")).await;
        put_member(owner, &channel, &agent.public_key()).await;
        agents.push(agent);
    }
    (channel, agents)
}

/// Read signed roots and both private agent profiles through the relay.
#[tokio::test]
#[ignore]
async fn private_siblings_can_delegate_and_return_before_sharing() {
    let inviter = relay_owner().await;
    let owner = person(&inviter, "Solo Owner").await;
    let (channel, agents) = solo_team(&owner, 2).await;
    let (planner, builder) = (&agents[0], &agents[1]);

    // Both are a few seconds old, so the grant written below is strictly newer.
    let now = Timestamp::now().as_secs();
    let request = EventBuilder::new(Kind::Custom(9), "plan this")
        .tags(tags(&[
            &["h", &channel],
            &["p", &planner.public_key().to_hex()],
        ]))
        .custom_created_at(Timestamp::from(now - 10))
        .sign_with_keys(&owner)
        .unwrap();
    accepted(request.clone(), "owner request").await;
    // The owner may always invoke their own private agent.
    let first = authorize(&owner, planner, &request).await;
    assert!(first.is_ok(), "owner request refused: {first:?}");

    let handoff = task::handoff(
        &request,
        planner.public_key(),
        builder.public_key(),
        "build it",
        now,
    )
    .unwrap()
    .custom_created_at(Timestamp::from(now - 5))
    .sign_with_keys(planner)
    .unwrap();
    accepted(handoff.clone(), "agent handoff").await;
    let delegated = authorize(&owner, builder, &handoff).await.unwrap();
    assert_eq!(delegated.human, owner.public_key());
    let result = task::complete(
        &handoff,
        builder.public_key(),
        "done",
        task::Completion::Reported,
        false,
        now,
    )
    .unwrap()
    .sign_with_keys(builder)
    .unwrap();
    accepted(result.clone(), "return").await;
    let back = authorize(&owner, planner, &result).await.unwrap();
    assert_eq!(back.origin.request, request.id);
    assert_eq!(back.requester, builder.public_key());
    for bot in [planner, builder] {
        assert!(grant_head(&owner, &channel, &bot.public_key())
            .await
            .is_none());
    }

    let report = share_solo(&owner, &channel, &[&builder.public_key()]).await;
    assert_eq!(report["solo"], true, "{report}");
    assert_eq!(report["results"][0]["confirmed"], "shared", "{report}");

    let retry = authorize(&owner, builder, &handoff).await.unwrap();
    assert_eq!(retry.trigger, delegated.trigger);
    let again = task::handoff(
        &request,
        planner.public_key(),
        builder.public_key(),
        "build it, now that you are shared",
        Timestamp::now().as_secs(),
    )
    .unwrap()
    .sign_with_keys(planner)
    .unwrap();
    accepted(again.clone(), "second handoff").await;
    let admitted = authorize(&owner, builder, &again)
        .await
        .expect("handoff admitted once shared");
    assert!(admitted.handoff);
    assert_eq!(admitted.requester, planner.public_key());
    assert_eq!(admitted.human, owner.public_key());
    assert_eq!(admitted.origin.request, request.id);
}

/// The starter deploy's sharing step: the whole team is shared, each pair
/// confirmed by the CLI's re-read and by the relay's grant heads, and a
/// retry writes no new grant.
#[tokio::test]
#[ignore]
async fn share_solo_shares_a_starter_team_and_a_retry_writes_nothing() {
    let owner = Keys::generate();
    profile(&owner, "Solo Owner").await;
    let (channel, agents) = solo_team(&owner, 3).await;
    let keys: Vec<PublicKey> = agents.iter().map(Keys::public_key).collect();

    let (ok, show, stderr) = cli(&owner, &["channel-agents", "show"]).await;
    assert!(ok, "show failed: {stderr}");
    assert_eq!(solo_of(&show, &channel), true, "{show}");
    // Add one agent's default comes from the onboarding catalog.
    assert_eq!(solo_of(&onboarding(&owner).await, &channel), true);

    let report = share_solo(&owner, &channel, &keys.iter().collect::<Vec<_>>()).await;
    assert_eq!(report["solo"], true);
    assert_eq!(report["channel_id"], channel);
    let results = report["results"].as_array().unwrap();
    assert_eq!(results.len(), 3, "{report}");
    for result in results {
        assert_eq!(result["confirmed"], "shared", "{result}");
        assert_eq!(result["steps"], json!(["share"]), "{result}");
    }
    let mut heads = Vec::new();
    for agent in &keys {
        let head = grant_head(&owner, &channel, agent).await;
        assert!(enabled(&head), "{agent} has no enabled grant");
        heads.push(head.unwrap().id);
    }

    // A retry, as a rerun of Deploy starter team does: no write, still shared.
    let again = share_solo(&owner, &channel, &keys.iter().collect::<Vec<_>>()).await;
    for result in again["results"].as_array().unwrap() {
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["steps"], json!([]), "{result}");
    }
    for (agent, id) in keys.iter().zip(&heads) {
        assert_eq!(
            grant_head(&owner, &channel, agent)
                .await
                .map(|head| head.id),
            Some(*id),
            "a retry wrote a new grant for {agent}"
        );
    }

    // Your own gateway keeps the channel solo.
    let gateway = Keys::generate();
    let now = Timestamp::now().as_secs();
    let delegation = buzz_sdk::gateway::Delegation::grant(gateway.public_key(), now + 3600, now)
        .unwrap()
        .sign_with_keys(&owner)
        .unwrap();
    accepted(delegation, "gateway delegation").await;
    put_member(&owner, &channel, &gateway.public_key()).await;
    let (_, show, _) = cli(&owner, &["channel-agents", "show"]).await;
    assert_eq!(solo_of(&show, &channel), true, "{show}");
}

/// Once another person is in the channel, or the channel is open, nothing
/// is shared, and People in channels names exactly the agents shared.
#[tokio::test]
#[ignore]
async fn share_solo_writes_nothing_where_other_people_can_be() {
    let inviter = relay_owner().await;
    let owner = person(&inviter, "Solo Owner").await;
    let (channel, agents) = solo_team(&owner, 2).await;
    let (shared, private) = (agents[0].public_key(), agents[1].public_key());
    assert_eq!(share_solo(&owner, &channel, &[&shared]).await["solo"], true);

    let teammate = person(&inviter, "Teammate").await;
    put_member(&owner, &channel, &teammate.public_key()).await;
    let (_, show, _) = cli(&owner, &["channel-agents", "show"]).await;
    assert_eq!(solo_of(&show, &channel), false, "{show}");
    let report = share_solo(&owner, &channel, &[&private]).await;
    assert_eq!(report["solo"], false, "{report}");
    assert_eq!(report["results"], json!([]));
    assert!(grant_head(&owner, &channel, &private).await.is_none());
    let catalog = onboarding(&owner).await;
    assert_eq!(solo_of(&catalog, &channel), false);
    // The team channel step counts the other people: the teammate, not the agents.
    assert_eq!(field_of(&catalog, &channel, "people"), 1, "{catalog}");

    // The People in channels review names the shared agent, not the private one.
    let (ok, members, stderr) = cli(&owner, &["channel-members", "show"]).await;
    assert!(ok, "channel-members show failed: {stderr}");
    let view = members["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["channel_id"] == channel)
        .unwrap_or_else(|| panic!("{channel} not listed: {members}"));
    assert_eq!(view["shared_agents"], json!([shared]), "{view}");

    // An open channel is never solo: anyone in the community may join it.
    let open = create_channel(&owner, "open").await;
    put_member(&owner, &open, &private).await;
    let report = share_solo(&owner, &open, &[&private]).await;
    assert_eq!(report["solo"], false, "{report}");
    assert!(grant_head(&owner, &open, &private).await.is_none());
    let catalog = onboarding(&owner).await;
    assert_eq!(solo_of(&catalog, &open), false);
    assert_eq!(field_of(&catalog, &open, "people"), 0, "{catalog}");
}
