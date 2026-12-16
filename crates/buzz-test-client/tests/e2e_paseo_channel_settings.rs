//! End-to-end test of Ghost Kitchen Setup's Channel settings against a real relay.
//!
//! Every test runs the built `buzz` binary with throwaway keys, using the
//! commands and input `voltage/paseo-setup/server/channel-settings.ts` sends:
//! `paseo channel show`, then `paseo channel update --check` for the review
//! and `paseo channel update` to apply, each confirmed by a re-read. Raw
//! kind:9002 events pin the relay refusal texts the CLI maps to fixed
//! markers.
//!
//! # Running
//!
//! Start the relay (`./scripts/start-relay-for-tests.sh`), build the CLI,
//! then run:
//!
//! ```text
//! cargo build -p buzz-cli
//! BUZZ_CLI_BIN=$PWD/target/debug/buzz RELAY_URL=ws://localhost:3000 \
//!   cargo test -p buzz-test-client --test e2e_paseo_channel_settings -- --ignored
//! ```

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use buzz_sdk::gateway::Delegation;
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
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

/// Run `buzz --format json <args>` as `keys`, optionally as a delegated key
/// with `auth_tag`, and return its exit code, stdout JSON and stderr.
async fn buzz_as(
    keys: &Keys,
    auth_tag: Option<&str>,
    args: &[&str],
    stdin: &str,
) -> (i32, Value, String) {
    let home = std::env::temp_dir().join(format!("buzz-e2e-channel-settings-{}", Uuid::new_v4()));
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

/// Run a command that must succeed and return its JSON.
async fn ok(keys: &Keys, args: &[&str]) -> Value {
    let (code, value, stderr) = buzz_as(keys, None, args, "").await;
    assert_eq!(code, 0, "buzz {args:?} failed: {value} {stderr}");
    value
}

/// `paseo channel show`, as the plugin runs it.
async fn show(keys: &Keys, id: &str) -> (i32, Value, String) {
    buzz_as(
        keys,
        None,
        &["paseo", "channel", "show", &format!("--id={id}")],
        "",
    )
    .await
}

/// `paseo channel update`, as the plugin runs it: the review with `--check`,
/// then the apply.
async fn update(keys: &Keys, id: &str, input: Value, check: bool) -> (i32, Value, String) {
    let id = format!("--id={id}");
    let mut args = vec!["paseo", "channel", "update", id.as_str()];
    if check {
        args.push("--check");
    }
    buzz_as(keys, None, &args, &input.to_string()).await
}

async fn applied(keys: &Keys, id: &str, input: Value) -> Value {
    let (code, value, stderr) = update(keys, id, input.clone(), false).await;
    assert_eq!(code, 0, "update {input} failed: {value} {stderr}");
    value
}

/// Create a channel the way New workspace does; `keys` owns it.
async fn create(keys: &Keys, name: &str, visibility: &str) -> String {
    let id = Uuid::new_v4().to_string();
    ok(
        keys,
        &[
            "paseo",
            "channel",
            "create",
            &format!("--id={id}"),
            &format!("--name={name}"),
            &format!("--visibility={visibility}"),
            "--description=Channel settings e2e",
        ],
    )
    .await;
    id
}

async fn state(keys: &Keys, id: &str) -> Value {
    let (code, value, stderr) = show(keys, id).await;
    assert_eq!(code, 0, "show failed: {value} {stderr}");
    value
}

/// Submit a raw event through the HTTP bridge; returns (accepted, message).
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

/// A raw kind:9002 with `tags`, bypassing the CLI's checks.
fn raw_edit(keys: &Keys, id: &str, tags: &[&[&str]]) -> nostr::Event {
    let mut all = vec![Tag::parse(["h", id]).unwrap()];
    all.extend(
        tags.iter()
            .map(|tag| Tag::parse(tag.iter().copied()).unwrap()),
    );
    all.push(Tag::parse(["nonce", &Uuid::new_v4().to_string()]).unwrap());
    EventBuilder::new(Kind::Custom(9002), "")
        .tags(all)
        .sign_with_keys(keys)
        .unwrap()
}

/// A workspace on `id` with a delegated gateway, as New workspace makes one.
async fn workspace(owner: &Keys, id: &str, slug: &str) {
    let gateway = Keys::generate();
    let now = Timestamp::now().as_secs();
    let delegation = Delegation::grant(gateway.public_key(), now + 86_400, now)
        .unwrap()
        .sign_with_keys(owner)
        .unwrap();
    let (accepted, message) = submit(&delegation).await;
    assert!(accepted, "gateway delegation: {message}");
    ok(
        owner,
        &[
            "paseo",
            "workspace",
            "create",
            &format!("--slug={slug}"),
            "--name=Settings Review",
            &format!("--channel={id}"),
            &format!("--gateway={}", gateway.public_key().to_hex()),
        ],
    )
    .await;
}

/// Where Workspaces finds `slug`: "active", "archived" (its channel is
/// archived) or "absent".
async fn workspace_place(owner: &Keys, slug: &str) -> (&'static str, Value) {
    let both = ok(owner, &["paseo", "workspace", "list", "--with-archived"]).await;
    let find = |key: &str| {
        both[key]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["slug"] == slug)
            .cloned()
    };
    // The daemon's own list agrees with the active half.
    let daemon = ok(owner, &["paseo", "workspace", "list"]).await;
    assert_eq!(
        daemon.as_array().unwrap().iter().any(|w| w["slug"] == slug),
        find("workspaces").is_some(),
        "{daemon} {both}"
    );
    match (find("workspaces"), find("on_archived_channels")) {
        (Some(w), None) => ("active", w),
        (None, Some(w)) => ("archived", w),
        (None, None) => ("absent", Value::Null),
        _ => panic!("listed twice: {both}"),
    }
}

/// The channel as People in channels lists it.
async fn people_view(owner: &Keys, id: &str) -> Value {
    let show = ok(owner, &["paseo", "channel-members", "show"]).await;
    show["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["channel_id"] == id)
        .cloned()
        .unwrap_or_else(|| panic!("People in channels dropped {id}: {show}"))
}

async fn post(keys: &Keys, id: &str, text: &str) -> (i32, Value, String) {
    buzz_as(
        keys,
        None,
        &["messages", "send", "--channel", id, "--content", text],
        "",
    )
    .await
}

/// Rename, edit and clear the description, archive and unarchive: each
/// apply is confirmed by the CLI's re-read, and `show` agrees.
#[tokio::test]
#[ignore]
async fn settings_change_and_each_change_is_confirmed_by_re_read() {
    let owner = Keys::generate();
    let suffix = Uuid::new_v4().simple().to_string();
    let id = create(&owner, &format!("settings-{suffix}"), "open").await;
    let member = Keys::generate();
    ok(
        &owner,
        &[
            "channels",
            "add-member",
            "--channel",
            &id,
            "--pubkey",
            &member.public_key().to_hex(),
        ],
    )
    .await;

    let before = state(&owner, &id).await;
    assert_eq!(before["name"], format!("settings-{suffix}"));
    assert_eq!(before["description"], "Channel settings e2e");
    assert_eq!(before["visibility"], "open");
    assert_eq!(before["listed"], true);
    assert_eq!(before["archived"], false);
    assert_eq!(before["role"], "owner");
    assert_eq!(before["can_edit"], true);

    // The review reports what would change and writes nothing.
    let renamed = format!("renamed-{suffix}");
    let input = json!({"name": format!("  #{renamed} "), "description": "Payments work"});
    let (code, review, stderr) = update(&owner, &id, input.clone(), true).await;
    assert_eq!(code, 0, "check: {review} {stderr}");
    assert_eq!(
        review["changes"],
        json!({"name": renamed, "description": "Payments work", "archived": null})
    );
    assert_eq!(review["taken"], false);
    assert_eq!(
        state(&owner, &id).await["name"],
        format!("settings-{suffix}")
    );

    let report = applied(&owner, &id, input).await;
    assert_eq!(report["changed"], true);
    assert_eq!(report["channel"]["name"], renamed);
    assert_eq!(state(&owner, &id).await["description"], "Payments work");

    // Asking again changes nothing and sends nothing.
    let again = applied(
        &owner,
        &id,
        json!({"name": renamed, "description": "Payments work"}),
    )
    .await;
    assert_eq!(again["changed"], false);

    let cleared = applied(&owner, &id, json!({"description": ""})).await;
    assert_eq!(cleared["channel"]["description"], Value::Null);

    let slug = format!("settings-{}", &suffix[..12]);
    workspace(&owner, &id, &slug).await;
    assert_eq!(workspace_place(&owner, &slug).await.0, "active");
    assert_eq!(people_view(&owner, &id).await["archived"], false);

    // Archive: posting is refused, members stay, and the name is kept.
    let archived = applied(&owner, &id, json!({"archived": true})).await;
    assert_eq!(archived["channel"]["archived"], true);
    let (code, _, _) = post(&owner, &id, "while archived").await;
    assert_ne!(code, 0, "posting in an archived channel is refused");
    let members = ok(&owner, &["channels", "members", "--channel", &id]).await;
    assert!(
        members.to_string().contains(&member.public_key().to_hex()),
        "members stay: {members}"
    );
    // Ghost Kitchen Setup still shows the channel's workspace and members, marked.
    let (place, listed) = workspace_place(&owner, &slug).await;
    assert_eq!(place, "archived", "{listed}");
    assert_eq!(listed["channel_name"], renamed);
    let view = people_view(&owner, &id).await;
    assert_eq!(view["archived"], true);
    assert!(
        view["members"]
            .to_string()
            .contains(&member.public_key().to_hex()),
        "{view}"
    );

    // Renaming an archived channel needs its unarchive in the same change.
    let (code, value, stderr) = update(&owner, &id, json!({"name": "other"}), false).await;
    assert_eq!(code, 5, "{value} {stderr}");
    assert!(stderr.contains("channel_archived"), "{stderr}");
    assert_eq!(state(&owner, &id).await["name"], renamed);

    // One event unarchives and renames.
    let back = format!("back-{suffix}");
    let restored = applied(&owner, &id, json!({"archived": false, "name": back})).await;
    assert_eq!(restored["channel"]["archived"], false);
    assert_eq!(restored["channel"]["name"], back);
    let (code, value, stderr) = post(&owner, &id, "after unarchive").await;
    assert_eq!(code, 0, "posting works again: {value} {stderr}");
    assert_eq!(workspace_place(&owner, &slug).await.0, "active");
    assert_eq!(people_view(&owner, &id).await["archived"], false);
    let unchanged = applied(&owner, &id, json!({"archived": false})).await;
    assert_eq!(unchanged["changed"], false);
}

/// A taken open name, a member who is not an owner or admin, a channel the
/// caller cannot read and a delegated key are refused with fixed markers,
/// and write nothing.
#[tokio::test]
#[ignore]
async fn refusals_write_nothing() {
    let owner = Keys::generate();
    let other = Keys::generate();
    let suffix = Uuid::new_v4().simple().to_string();
    let taken = format!("Taken-{suffix}");
    create(&other, &taken, "open").await;
    let id = create(&owner, &format!("mine-{suffix}"), "open").await;

    // Open names are unique ignoring case, at the review and at the apply.
    let input = json!({"name": taken.to_lowercase()});
    let (code, review, stderr) = update(&owner, &id, input.clone(), true).await;
    assert_eq!(code, 0, "{review} {stderr}");
    assert_eq!(review["taken"], true);
    let (code, value, stderr) = update(&owner, &id, input, false).await;
    assert_eq!(code, 5, "{value} {stderr}");
    assert!(stderr.contains("channel_name_taken"), "{stderr}");
    assert_eq!(state(&owner, &id).await["name"], format!("mine-{suffix}"));
    // The relay refuses it too.
    let (accepted, message) =
        submit(&raw_edit(&owner, &id, &[&["name", &taken.to_uppercase()]])).await;
    assert!(!accepted && message.contains("already exists"), "{message}");

    // A channel's own name in another case is not taken; a private channel
    // may repeat a listed name.
    let recased = applied(&owner, &id, json!({"name": format!("MINE-{suffix}")})).await;
    assert_eq!(recased["channel"]["name"], format!("MINE-{suffix}"));
    let private = create(&owner, &format!("private-{suffix}"), "private").await;
    let (code, review, _) = update(&owner, &private, json!({"name": taken}), true).await;
    assert_eq!((code, review["taken"].clone()), (0, json!(false)));
    assert_eq!(
        applied(&owner, &private, json!({"name": taken})).await["channel"]["name"],
        taken
    );

    // A member who is not an owner or admin may read but not change.
    let member = Keys::generate();
    ok(
        &owner,
        &[
            "channels",
            "add-member",
            "--channel",
            &id,
            "--pubkey",
            &member.public_key().to_hex(),
        ],
    )
    .await;
    let view = state(&member, &id).await;
    assert_eq!(
        (view["role"].clone(), view["can_edit"].clone()),
        (json!("member"), json!(false))
    );
    for input in [json!({"name": "nope"}), json!({"archived": true})] {
        let (code, value, stderr) = update(&member, &id, input, false).await;
        assert_eq!(code, 3, "{value} {stderr}");
        assert!(stderr.contains("channel_not_allowed"), "{stderr}");
    }
    assert_eq!(state(&owner, &id).await["archived"], false);
    let (accepted, message) = submit(&raw_edit(&member, &id, &[&["archived", "true"]])).await;
    assert!(!accepted && message.contains("not authorized"), "{message}");
    // An admin may.
    ok(
        &owner,
        &[
            "channels",
            "add-member",
            "--channel",
            &id,
            "--pubkey",
            &member.public_key().to_hex(),
            "--role",
            "admin",
        ],
    )
    .await;
    assert_eq!(
        applied(&member, &id, json!({"description": "by an admin"})).await["changed"],
        true
    );

    // The relay's archive-state refusals the CLI maps to `channel_changed`.
    let (accepted, message) = submit(&raw_edit(&owner, &id, &[&["archived", "false"]])).await;
    assert!(!accepted && message.contains("not archived"), "{message}");
    applied(&owner, &id, json!({"archived": true})).await;
    let (accepted, message) = submit(&raw_edit(&owner, &id, &[&["name", "x"]])).await;
    assert!(
        !accepted && message.contains("channel is archived"),
        "{message}"
    );

    // A private channel the caller is not in reads as not found.
    let stranger = Keys::generate();
    let (code, value, stderr) = show(&stranger, &private).await;
    assert_ne!(code, 0, "{value}");
    assert!(stderr.contains("channel_not_found"), "{stderr}");

    // Only the owner's direct key changes settings.
    let auth = buzz_sdk::nip_oa::compute_auth_tag(&owner, &member.public_key(), "").unwrap();
    let (code, _, stderr) = buzz_as(
        &member,
        Some(&auth),
        &["paseo", "channel", "update", &format!("--id={id}")],
        r#"{"archived":false}"#,
    )
    .await;
    assert_eq!(code, 3);
    assert!(stderr.contains("owner's direct signing key"), "{stderr}");
}
