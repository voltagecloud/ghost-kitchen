use super::*;
use crate::commands::paseo::test_prompt::Script;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use buzz_sdk::gateway::Delegation;
use nostr::{Event, Keys, Timestamp};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// The relay and the Sandbox manager behind it.
struct Fake {
    manager: Keys,
    gateway: Keys,
    /// The stored profile summary, or null.
    profile: Value,
    daemon: bool,
    enabled: bool,
    reserved: Option<bool>,
    refuse_enroll: bool,
    indeterminate: bool,
    login_pending: bool,
    enrolls: Vec<Value>,
    grants: Vec<Event>,
}

type Shared = Arc<Mutex<Fake>>;

fn pairing_json(gateway: &Keys) -> Value {
    json!({
        "password": URL_SAFE_NO_PAD.encode([9u8; 32]),
        "server_id": "srv_fixture",
        "offer_url": format!("https://app.paseo.sh/#offer={}", URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&json!({"v":2,"serverId":"srv_fixture",
                "daemonPublicKeyB64":base64::engine::general_purpose::STANDARD.encode([7u8;32]),
                "relay":{"endpoint":"relay.example.invalid:443","useTls":true}})).unwrap())),
        "gateway_pubkey": gateway.public_key().to_hex(),
    })
}

fn answer(fake: &mut Fake, op: Op, payload: Value) -> Value {
    match op {
        Op::Profile => {
            let mut reply = json!({"ok": true, "developer": "ada", "profile": fake.profile, "paseo_enabled": fake.enabled});
            if let Some(reserved) = fake.reserved {
                reply["paseo_gateway_reserved"] = json!(reserved);
            }
            if fake.daemon {
                reply["paseo"] = pairing_json(&fake.gateway);
            }
            reply
        }
        Op::Enroll if fake.indeterminate => json!({"ok":false, "write_indeterminate":true}),
        Op::Enroll if fake.refuse_enroll => json!({
            "ok": false, "code": "github_login_mismatch",
            "error": "GitHub reports another login for the profile's token",
        }),
        Op::Enroll => {
            let mut models: Vec<String> = fake.profile["models"]
                .as_array()
                .map(|models| {
                    models
                        .iter()
                        .filter_map(|m| m.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            if let Some(sent) = payload["profile"]["models"].as_object() {
                models.extend(sent.keys().cloned());
            }
            let shared_login = fake.login_pending || fake.profile["codex_login"] == true;
            fake.profile = json!({"models": models, "codex_login": shared_login});
            fake.daemon = true;
            fake.enrolls.push(payload);
            json!({"ok": true, "developer": "ada", "version_id": "v", "codex_login_pending": fake.login_pending, "profile": fake.profile, "paseo": pairing_json(&fake.gateway)})
        }
        other => panic!("unexpected op {other:?}"),
    }
}

async fn manager_socket(fake: Shared, mut socket: WebSocket) {
    let send = |text: Value| Message::Text(text.to_string().into());
    socket
        .send(send(json!(["AUTH", "challenge"])))
        .await
        .unwrap();
    while let Some(Ok(message)) = socket.recv().await {
        let Message::Text(text) = message else {
            continue;
        };
        let frame: Value = serde_json::from_str(&text).unwrap();
        match frame[0].as_str().unwrap() {
            "AUTH" => socket
                .send(send(json!(["OK", frame[1]["id"], true, ""])))
                .await
                .unwrap(),
            "REQ" => socket.send(send(json!(["EOSE", frame[1]]))).await.unwrap(),
            "EVENT" => {
                let event: Event = serde_json::from_value(frame[1].clone()).unwrap();
                socket
                    .send(send(json!(["OK", event.id, true, ""])))
                    .await
                    .unwrap();
                let reply = {
                    let mut fake = fake.lock().unwrap();
                    let opened = buzz_session_control::open_request(&event, &fake.manager).unwrap();
                    assert!(opened.auth_tag.is_none(), "setup signs as the owner");
                    let response = answer(&mut fake, opened.request.op, opened.request.payload);
                    buzz_session_control::build_reply(
                        &fake.manager,
                        &opened.signer,
                        &event.id,
                        &buzz_session_control::Reply::done(opened.request.request_id, response),
                        Timestamp::now(),
                    )
                    .unwrap()
                };
                socket
                    .send(send(json!(["EVENT", "paseo-pairing", reply])))
                    .await
                    .unwrap();
            }
            other => panic!("unexpected frame {other}"),
        }
    }
}

async fn serve(fake: Shared) -> String {
    let app = Router::new()
        .route(
            "/",
            get(
                |State(fake): State<Shared>, upgrade: WebSocketUpgrade| async move {
                    upgrade.on_upgrade(move |socket| manager_socket(fake, socket))
                },
            ),
        )
        // No earlier delegation heads: each grant starts at the current time.
        .route("/query", post(|| async { Json(json!([])) }))
        .route(
            "/events",
            post(
                |State(fake): State<Shared>, Json(event): Json<Event>| async move {
                    event.verify().unwrap();
                    let id = event.id;
                    fake.lock().unwrap().grants.push(event);
                    Json(json!({"event_id": id, "accepted": true, "message": ""}))
                },
            ),
        )
        .with_state(fake);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    address.to_string()
}

static KEYS_ADDED: AtomicUsize = AtomicUsize::new(0);

fn options(github_api: &str) -> Options {
    Options {
        developer: None,
        local: Local {
            git_email: Some("ada@example.com".into()),
            via_profile: profile::SHARED_VIA_PROFILE.into(),
            via_explicit: false,
        },
        update: false,
        github_api: github_api.into(),
        keygen: |_| {
            Ok(profile::SigningKey {
                private:
                    "-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END OPENSSH PRIVATE KEY-----\n"
                        .into(),
                public: "ssh-ed25519 AAAA".into(),
            })
        },
        exclude: Vec::new(),
        skip_channel_sharing: false,
        pending_channel: None,
        renewal_journal: None,
        expected_gateway: None,
        gateway_permissions: None,
        replace_signing_key: false,
        add_key: |_, public| {
            assert_eq!(public, "ssh-ed25519 AAAA");
            KEYS_ADDED.fetch_add(1, Ordering::SeqCst);
            true
        },
    }
}

async fn github() -> String {
    let app = Router::new().route(
        "/user",
        get(|| async { Json(json!({"login": "ada-l", "name": "Ada Lovelace"})) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

const SECRETS: [&str; 5] = [
    "ghp_fixture",
    "ops_fixture",
    "sk-ant-oat01-fixture",
    "github_pat_fixture",
    "daemon_ops_fixture",
];

#[tokio::test]
async fn setup_onboards_a_new_developer_then_renews_and_fills_gaps() {
    let owner = Keys::generate();
    let gateway = Keys::generate();
    let fake = Arc::new(Mutex::new(Fake {
        manager: Keys::generate(),
        gateway: gateway.clone(),
        profile: Value::Null,
        daemon: false,
        enabled: true,
        reserved: None,
        refuse_enroll: false,
        indeterminate: false,
        login_pending: false,
        enrolls: Vec::new(),
        grants: Vec::new(),
    }));
    let address = serve(fake.clone()).await;
    let client = BuzzClient::new(format!("http://{address}"), owner.clone(), None, None).unwrap();
    let manager = Manager {
        relay: format!("ws://{address}"),
        owner: owner.clone(),
        manager: fake.lock().unwrap().manager.public_key(),
    };
    let api = github().await;

    // 1. A new developer: full profile, daemon token, signing key, grant.
    let mut script = Script::new(&[
        ("GitHub token", Some("ghp_fixture")),
        ("GitHub owner", None),
        ("Git name", None),
        ("Git email", None),
        ("1Password service account token", Some("ops_fixture")),
        ("Claude subscription token", Some("sk-ant-oat01-fixture")),
        ("Anthropic API key", None),
        ("Codex access token", None),
        ("OpenAI API key", None),
        ("OpenRouter API key", None),
        ("Paseo GitHub read token", Some("github_pat_fixture")),
        (
            "Paseo via TOML file path",
            Some(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../test-fixtures/paseo-via.toml"
            )),
        ),
        (
            "Paseo vault service account token",
            Some("daemon_ops_fixture"),
        ),
    ]);
    let outcome = run(&client, &manager, &mut script, options(&api))
        .await
        .unwrap();
    assert!(script.finished());
    assert_eq!(outcome.password.as_str(), URL_SAFE_NO_PAD.encode([9u8; 32]));
    assert_eq!(outcome.report["developer"], "ada");
    assert_eq!(outcome.report["enrolled"], true);
    let report = outcome.report.to_string();
    for secret in SECRETS {
        assert!(!report.contains(secret), "the report leaked {secret}");
    }
    assert!(!report.contains(outcome.password.as_str()));
    {
        let fake = fake.lock().unwrap();
        let enroll = &fake.enrolls[0];
        assert_eq!(enroll["profile"]["developer"], "ada");
        assert_eq!(
            enroll["profile"]["owner_pubkey"],
            owner.public_key().to_hex()
        );
        assert_eq!(enroll["profile"]["git"]["name"], "Ada Lovelace");
        assert_eq!(enroll["profile"]["github"]["login"], "ada-l");
        assert_eq!(enroll["paseo"]["github_read_token"], "github_pat_fixture");
        assert_eq!(enroll["paseo"]["op_token"], "daemon_ops_fixture");
        assert_eq!(
            enroll["paseo"]["via_profile"],
            include_str!("../../../../../test-fixtures/paseo-via.toml")
        );
        assert!(!enroll["profile"].to_string().contains("daemon_ops_fixture"));
        let (grant, _) = Delegation::parse(&fake.grants[0]).unwrap();
        assert!(grant.enabled && grant.gateway == gateway.public_key());
        assert_eq!(fake.grants[0].pubkey, owner.public_key());
    }
    assert_eq!(KEYS_ADDED.load(Ordering::SeqCst), 1);

    // 2. A rerun asks nothing and enrolls nothing: it renews the grant.
    let mut silent = Script::default();
    let rerun = run(&client, &manager, &mut silent, options(&api))
        .await
        .unwrap();
    assert_eq!(rerun.report["enrolled"], false);
    assert_eq!(fake.lock().unwrap().enrolls.len(), 1);
    assert_eq!(fake.lock().unwrap().grants.len(), 2);

    // A Codex-only profile also reruns silently, without demanding Claude.
    fake.lock().unwrap().profile = json!({"models": ["codex_access_token"]});
    let mut codex_only = Script::default();
    let rerun = run(&client, &manager, &mut codex_only, options(&api))
        .await
        .unwrap();
    assert_eq!(rerun.report["enrolled"], false);
    assert!(codex_only.notes.is_empty());
    assert_eq!(fake.lock().unwrap().enrolls.len(), 1);

    // 3. A stored profile without a Claude subscription token (an API key
    // does not reach the assistant): setup asks for one, says it replaces
    // the API key, and enrolls only that, keeping everything else stored.
    fake.lock().unwrap().profile = json!({"models": ["anthropic_api_key"]});
    let mut gap = Script::new(&[("Claude subscription token", Some("sk-ant-oat01-fixture"))]);
    run(&client, &manager, &mut gap, options(&api))
        .await
        .unwrap();
    assert!(gap.finished());
    assert!(gap
        .notes
        .iter()
        .any(|note| note.contains("replaces your Anthropic API key")));
    let partial = fake.lock().unwrap().enrolls[1].clone();
    assert_eq!(
        partial,
        json!({"profile": {
            "version": 1, "owner_pubkey": owner.public_key().to_hex(), "developer": "ada",
            "models": {"claude_oauth_token": "sk-ant-oat01-fixture"},
        }})
    );

    // The plugin uses the same encrypted update path, with no terminal prompts.
    let mut inputs = profile::Inputs::parse_inline(
        r#"{"paseo_github_read_token":"  github_pat_replacement  ","op_token":"  "}"#,
    )
    .unwrap();
    let mut update = options(&api);
    update.update = true;
    let outcome = run(&client, &manager, &mut inputs, update).await.unwrap();
    assert_eq!(
        fake.lock().unwrap().enrolls[2],
        json!({
            "profile": {
                "version": 1, "owner_pubkey": owner.public_key().to_hex(), "developer": "ada",
            },
            "paseo": {"github_read_token": "github_pat_replacement"},
        })
    );
    assert!(!outcome
        .report
        .to_string()
        .contains("github_pat_replacement"));

    // Structured input can replace and clear the daemon via pair too.
    let mut inputs = profile::Inputs::parse_inline(
        &json!({
            "paseo_via_profile": include_str!("../../../../../test-fixtures/paseo-via.toml"),
            "paseo_op_token": "daemon_ops_fixture",
        })
        .to_string(),
    )
    .unwrap();
    let mut update = options(&api);
    update.update = true;
    let outcome = run(&client, &manager, &mut inputs, update).await.unwrap();
    let via = fake.lock().unwrap().enrolls[3]["paseo"].clone();
    assert_eq!(via["op_token"], "daemon_ops_fixture");
    assert_eq!(
        via["via_profile"],
        include_str!("../../../../../test-fixtures/paseo-via.toml").trim()
    );
    assert!(!outcome.report.to_string().contains("daemon_ops_fixture"));
    let mut inputs =
        profile::Inputs::parse_inline(r#"{"paseo_via_profile":"CLEAR","paseo_op_token":"CLEAR"}"#)
            .unwrap();
    let mut update = options(&api);
    update.update = true;
    run(&client, &manager, &mut inputs, update).await.unwrap();
    assert_eq!(
        fake.lock().unwrap().enrolls[4]["paseo"],
        json!({"via_profile": null, "op_token": null})
    );

    // The old structured daemon path remains supported without inline mode.
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        file.path(),
        include_str!("../../../../../test-fixtures/paseo-via.toml"),
    )
    .unwrap();
    let mut legacy = profile::Inputs::parse(&json!({"paseo_via_profile": file.path().to_str().unwrap(), "paseo_op_token":"legacy_vault_fixture"}).to_string()).unwrap();
    let mut update = options(&api);
    update.update = true;
    run(&client, &manager, &mut legacy, update).await.unwrap();
    assert_eq!(
        fake.lock().unwrap().enrolls.last().unwrap()["paseo"]["via_profile"],
        include_str!("../../../../../test-fixtures/paseo-via.toml")
    );
    let mut removal =
        profile::Inputs::parse_inline(r#"{"paseo_github_read_token":"CLEAR"}"#).unwrap();
    let mut update = options(&api);
    update.update = true;
    run(&client, &manager, &mut removal, update).await.unwrap();
    assert_eq!(
        fake.lock().unwrap().enrolls.last().unwrap()["paseo"]["github_read_token"],
        Value::Null
    );

    // The manager replies on its own socket. Fail only the relay request after enrollment.
    let offline = BuzzClient::new("http://127.0.0.1:1".into(), owner.clone(), None, None).unwrap();
    for (skip_channel_sharing, login_pending) in [(false, false), (true, false), (false, true)] {
        fake.lock().unwrap().login_pending = login_pending;
        let relay = if login_pending { &client } else { &offline };
        let mut update = options(&api);
        update.update = true;
        update.skip_channel_sharing = skip_channel_sharing;
        update.replace_signing_key = true;
        update.add_key = |_, _| false;
        let mut blank = profile::Inputs::parse_inline("{}").unwrap();
        let saved = run(relay, &manager, &mut blank, update).await.unwrap();
        let mut stdout = String::new();
        let result = super::super::dispatch_setup(
            saved,
            |report| stdout.push_str(&report.to_string()),
            async |_| panic!("pending gateway must skip pairing and team import"),
        )
        .await;
        assert!(
            result.is_err(),
            "dispatch must return a failing exit status"
        );
        let report: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(report["enrolled"], true);
        assert_eq!(report["gateway_pending"], !login_pending);
        assert_eq!(report["codex_login_pending"], login_pending);
        if login_pending {
            assert!(result.unwrap_err().to_string().contains("--update"));
        }
        assert_eq!(report["signing_key_to_add"], "ssh-ed25519 AAAA");
    }

    // The manager can discover a replacement after the plugin lost sight of the gateway.
    let grants_before = fake.lock().unwrap().grants.len();
    let mut guarded = options(&api);
    guarded.expected_gateway = Some(owner.public_key());
    guarded.update = true;
    let changed = run(
        &client,
        &manager,
        &mut profile::Inputs::parse_inline("{}").unwrap(),
        guarded,
    )
    .await
    .unwrap();
    assert_eq!(changed.report["gateway_changed"], true);
    assert_eq!(changed.report["gateway_pending"], true);
    assert!(changed.report["grant"].is_null());
    assert_eq!(fake.lock().unwrap().grants.len(), grants_before);
    fake.lock().unwrap().indeterminate = true;
    let mut uncertain = options(&api);
    uncertain.update = true;
    uncertain.replace_signing_key = true;
    let error = run(
        &client,
        &manager,
        &mut profile::Inputs::parse_inline("{}").unwrap(),
        uncertain,
    )
    .await
    .err()
    .unwrap()
    .to_string();
    assert!(error.contains("--replace-signing-key"));
    assert!(error.contains("could not be confirmed"));
    fake.lock().unwrap().indeterminate = false;

    // A plain rerun must recheck the saved login even without --update.
    // The manager eventually finishes publication and permits team startup.
    for pending in [true, false] {
        fake.lock().unwrap().login_pending = pending;
        let saved = run(&client, &manager, &mut Script::default(), options(&api))
            .await
            .unwrap();
        let mut called = false;
        let mut emitted = false;
        let result = super::super::dispatch_setup(
            saved,
            |report| {
                emitted = true;
                assert_eq!(report["enrolled"], true);
                assert_eq!(report["codex_login_pending"], pending);
            },
            async |_| {
                called = true;
                Ok(())
            },
        )
        .await;
        assert!(emitted);
        assert_eq!(called, !pending);
        assert_eq!(result.is_ok(), !pending);
        let state = fake.lock().unwrap();
        let submitted = state.enrolls.last().unwrap();
        assert!(submitted.get("codex_login").is_none());
        assert!(submitted["profile"].get("git").is_none());
    }

    // 4. A refused enrollment reports the manager's code and grants nothing.
    {
        let mut fake = fake.lock().unwrap();
        fake.profile = Value::Null;
        fake.daemon = false;
        fake.refuse_enroll = true;
    }
    let grants = fake.lock().unwrap().grants.len();
    let mut refused = Script::new(&[
        ("GitHub token", Some("ghp_fixture")),
        ("GitHub owner", None),
        ("Git name", None),
        ("Git email", None),
        ("1Password service account token", Some("ops_fixture")),
        ("Claude subscription token", None),
        ("Anthropic API key", None),
        ("Codex access token", None),
        ("OpenAI API key", None),
        ("OpenRouter API key", None),
        ("Paseo GitHub read token", None),
        ("Paseo via TOML file path", None),
        ("Paseo vault service account token", None),
    ]);
    let error = run(&client, &manager, &mut refused, options(&api))
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("github_login_mismatch"), "{error}");
    assert_eq!(fake.lock().unwrap().grants.len(), grants);
    assert_eq!(
        KEYS_ADDED.load(Ordering::SeqCst),
        1,
        "no key added for a refused profile"
    );
}

#[test]
fn daemon_via_clear_requires_both_inputs_and_never_becomes_a_token() {
    for (profile, token) in [
        (Some("CLEAR"), Some("ops_fixture")),
        (Some("Cargo.toml"), Some("CLEAR")),
        (Some("CLEAR"), None),
        (None, Some("CLEAR")),
    ] {
        assert!(
            collect_via_pair(profile.map(str::to_owned), token.map(str::to_owned), false).is_err()
        );
    }
    assert_eq!(
        collect_via_pair(Some("CLEAR".into()), Some("CLEAR".into()), false).unwrap(),
        Some((Value::Null, Value::Null))
    );
    assert_eq!(collect_via_pair(None, None, false).unwrap(), None);
}

#[test]
fn inline_daemon_via_is_transmitted_as_configuration_not_a_host_path() {
    let source = include_str!("../../../../../test-fixtures/paseo-via.toml");
    let pair = collect_via_pair(
        Some(source.into()),
        Some("SYNTHETIC_VAULT_TOKEN".into()),
        true,
    )
    .unwrap();
    assert_eq!(pair, Some((json!(source), json!("SYNTHETIC_VAULT_TOKEN"))));
    assert!(collect_via_pair(
        Some("/private/host/file.toml".into()),
        Some("SYNTHETIC_VAULT_TOKEN".into()),
        true
    )
    .is_err());
}

struct RejectLogin {
    called: bool,
}

impl Prompt for RejectLogin {
    fn chatgpt_login(
        &mut self,
        _owner: &str,
        _relay: &str,
        _manager: &str,
    ) -> Result<Option<Value>, CliError> {
        self.called = true;
        Err(CliError::Usage("fixture stale login".into()))
    }
    fn note(&mut self, _text: &str) {
        panic!("no guidance prompts before reservation");
    }
    fn line(
        &mut self,
        _field: &str,
        _label: &str,
        _default: Option<&str>,
    ) -> Result<String, CliError> {
        panic!("no credentials before reservation");
    }
    fn secret(&mut self, _field: &str, _label: &str) -> Result<Option<String>, CliError> {
        panic!("no credentials before reservation");
    }
}

#[tokio::test]
async fn setup_distinguishes_disabled_manager_from_unreserved_gateway_before_credentials() {
    for (enabled, reserved, expected) in [
        (false, None, "enable it"),
        (true, Some(false), "reserve and admit"),
    ] {
        let owner = Keys::generate();
        let fake = Arc::new(Mutex::new(Fake {
            manager: Keys::generate(),
            gateway: Keys::generate(),
            profile: Value::Null,
            daemon: false,
            enabled,
            reserved,
            refuse_enroll: false,
            indeterminate: false,
            login_pending: false,
            enrolls: Vec::new(),
            grants: Vec::new(),
        }));
        let address = serve(fake.clone()).await;
        let client =
            BuzzClient::new(format!("http://{address}"), owner.clone(), None, None).unwrap();
        let manager = Manager {
            relay: format!("ws://{address}"),
            owner,
            manager: fake.lock().unwrap().manager.public_key(),
        };
        let mut script = RejectLogin { called: false };
        let result = run(
            &client,
            &manager,
            &mut script,
            options("http://127.0.0.1:1"),
        )
        .await;
        assert!(matches!(result, Err(error) if error.to_string().contains(expected)));
        assert!(
            !script.called,
            "reservation check must precede login consumption/validation"
        );
        assert!(fake.lock().unwrap().enrolls.is_empty());
        assert!(fake.lock().unwrap().grants.is_empty());
    }
}

#[tokio::test]
async fn consumed_preparation_preflights_valid_shape_before_credential_semantics() {
    let owner = Keys::generate();
    let fake = Arc::new(Mutex::new(Fake {
        manager: Keys::generate(),
        gateway: Keys::generate(),
        profile: Value::Null,
        daemon: false,
        enabled: true,
        reserved: Some(false),
        refuse_enroll: false,
        indeterminate: false,
        login_pending: false,
        enrolls: Vec::new(),
        grants: Vec::new(),
    }));
    let address = serve(fake.clone()).await;
    let manager = Manager {
        relay: format!("ws://{address}"),
        owner,
        manager: fake.lock().unwrap().manager.public_key(),
    };
    for (input, inline) in [
        (
            r#"{"codex_login":"stale synthetic login","codex_login_owner":"wrong owner"}"#,
            true,
        ),
        (
            r#"{"via_profile":"invalid toml","paseo_via_profile":"invalid toml"}"#,
            true,
        ),
        (
            r#"{"via_profile":"/definitely/missing/credential-file"}"#,
            false,
        ),
    ] {
        let mut inputs = profile::Inputs::parse_shape(input, inline).unwrap();
        let result = prepare(&manager, Some(&mut inputs), inline).await;
        assert!(matches!(result, Err(error) if error.to_string().contains("reserve and admit")));
        assert!(fake.lock().unwrap().enrolls.is_empty());
        assert!(fake.lock().unwrap().grants.is_empty());
    }
}
