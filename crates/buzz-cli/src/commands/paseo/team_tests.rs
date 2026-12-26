use super::*;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use nostr::{Event, Timestamp};
use std::sync::{Arc, Mutex};

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0";

pub(in crate::commands::paseo) fn snapshot() -> String {
    let avatar = format!("data:image/png;base64,{}", STANDARD.encode(PNG));
    json!({
        "format": "buzz-team-snapshot", "version": 1,
        "team": {"name": "Asgard", "description": "d", "instructions": "Ship carefully."},
        "members": [
            {"format": "buzz-agent-snapshot", "version": 1,
             "definition": {"name": "Frigg", "runtime": "codex-voltage", "systemPrompt": "You are Frigg."},
             "profile": {"displayName": "Frigg", "about": "Manager.", "avatarDataUrl": avatar}},
            {"format": "buzz-agent-snapshot", "version": 1,
             "definition": {"name": "Tyr", "runtime": "claude", "systemPrompt": "You are Tyr.", "model": "claude-opus-5-5", "effort": "medium"},
             "profile": {"displayName": "Tyr"}},
        ],
    })
    .to_string()
}

#[test]
fn snapshot_parsing_and_harness_mapping() {
    let team = parse_snapshot(&snapshot(), None).unwrap();
    assert_eq!(team.name, "Asgard");
    assert_eq!(team.members[0].avatar.as_deref(), Some(PNG));
    assert_eq!(team.members[1].about, None);
    for (runtime, expected) in [
        ("codex-voltage", "codex"),
        ("codex", "codex"),
        ("claude", "claude"),
        ("buzz-agent", "buzz-agent"),
        ("gemini", "gemini"),
        ("goose", "claude"),
        ("", "claude"),
        // Still the fuzzy `contains` match the snapshot runtimes rely on.
        ("voltage-codex-acp", "codex"),
        ("CODEX-Voltage", "codex"),
        ("gemini-3-pro", "gemini"),
        ("buzz-agent-nightly", "buzz-agent"),
        ("claude-opus", "claude"),
        ("hermes", "claude"),
    ] {
        assert_eq!(harness(runtime).id, expected, "{runtime}");
    }
    let mut value: Value = serde_json::from_str(&snapshot()).unwrap();
    type Break = fn(&mut Value);
    let rows: [(&str, Break); 5] = [
        ("format", |v| v["format"] = json!("buzz-agent-snapshot")),
        ("no members", |v| v["members"] = json!([])),
        ("duplicate names", |v| {
            v["members"][1]["profile"]["displayName"] = json!("frigg")
        }),
        // Sorted case-sensitively, "Frigg" and "frigg" are not neighbors.
        ("case variant apart", |v| {
            let mut copy = v["members"][0].clone();
            copy["profile"]["displayName"] = json!("frigg");
            v["members"].as_array_mut().unwrap().push(copy);
        }),
        ("avatar", |v| {
            v["members"][0]["profile"]["avatarDataUrl"] = json!("https://x/y.png")
        }),
    ];
    for (row, break_it) in rows {
        let mut broken = value.clone();
        break_it(&mut broken);
        assert!(parse_snapshot(&broken.to_string(), None).is_err(), "{row}");
    }
    value["members"][0]["profile"]
        .as_object_mut()
        .unwrap()
        .remove("displayName");
    assert_eq!(
        parse_snapshot(&value.to_string(), None).unwrap().members[0].name,
        "Frigg"
    );
}

/// Each harness record names the same runtime the shared table does, so the
/// CLI-visible `id` and the spawn `command` cannot drift apart.
#[test]
fn harness_records_agree_with_the_shared_runtime_table() {
    for record in [CLAUDE, CODEX, GEMINI, BUZZ_AGENT] {
        let runtime = AgentRuntime::from_harness_label(record.id)
            .unwrap_or_else(|| panic!("no runtime for harness {}", record.id));
        assert_eq!(runtime.harness_label(), Some(record.id));
        assert_eq!(
            AgentRuntime::from_command(record.command),
            runtime,
            "{} command",
            record.id
        );
        assert_eq!(harness(record.id), record, "{}", record.id);
    }
    // The ids the app sends, and nothing else.
    for unknown in ["", "goose", "Claude", "claude-code", "agy", "hermes"] {
        assert!(
            AgentRuntime::from_harness_label(unknown).is_none(),
            "{unknown}"
        );
    }
}

#[test]
fn starter_snapshot_has_distinct_prefixed_roles() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../voltage/paseo-setup/shared/starter.team.json");
    let handle = name_prefix("Ada-Dev").unwrap();
    let team = super::super::read_team(&path, Some(&handle)).unwrap();
    assert_eq!(team.name, "ada-dev-starter");
    let names: Vec<_> = team.members.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "ada-dev-manager",
            "ada-dev-builder",
            "ada-dev-parallel-builder",
            "ada-dev-quality",
            "ada-dev-security",
            "ada-dev-reviewer",
            "ada-dev-second-opinion",
        ]
    );
    for handle in ["", "-dev", "dev-", "a b", "../dev", &"a".repeat(40)] {
        assert!(name_prefix(handle).is_err(), "{handle}");
    }
}

#[test]
fn launch_and_team_prompt_match_the_app() {
    let team = parse_snapshot(&snapshot(), None).unwrap();
    let (frigg, tyr) = (Keys::generate().public_key(), Keys::generate().public_key());
    let roster = vec![("Frigg".to_owned(), frigg), ("Tyr".to_owned(), tyr)];
    let prompt = team_prompt(&team, &roster, &tyr);
    let lines: Vec<&str> = prompt.lines().collect();
    assert_eq!(
        lines[1],
        "You are on the team \"Asgard\". Its members, you included:"
    );
    assert!(lines[2].starts_with("- Frigg (npub1") && !lines[2].ends_with(", you"));
    assert!(lines[3].starts_with("- Tyr (npub1") && lines[3].ends_with(", you"));
    assert!(lines[3].contains(&tyr.to_hex()));
    assert_eq!(
        &lines[5..8],
        [
            "<team-instructions>",
            "Ship carefully.",
            "</team-instructions>"
        ]
    );

    let owner = Keys::generate().public_key();
    let launch = launch(
        &team.members[0],
        CODEX,
        Some("gpt-6-astra"),
        &prompt,
        &owner,
    );
    assert_eq!(launch["command"], "codex-acp");
    assert_eq!(launch["owner_pubkey"], owner.to_hex());
    assert_eq!(launch["env"], json!({}));
    assert_eq!(
        launch["policy_env"],
        json!({
            "BUZZ_ACP_AGENTS": "1",
            "BUZZ_ACP_DISPLAY_NAME": "Frigg",
            "BUZZ_ACP_LAZY_POOL": "true",
            "BUZZ_ACP_MODEL": "gpt-6-astra",
            "BUZZ_ACP_RELAY_OBSERVER": "true",
            "BUZZ_ACP_SESSION_POLICY": "thread",
            "BUZZ_ACP_SESSION_TITLE": "Frigg",
            "BUZZ_ACP_SYSTEM_PROMPT": "You are Frigg.",
            "BUZZ_ACP_TEAM_INSTRUCTIONS": prompt,
        })
    );
    let claude = super::launch(
        &team.members[1],
        CLAUDE,
        Some("claude-opus-5-5"),
        "",
        &owner,
    );
    assert_eq!(claude["policy_env"]["ANTHROPIC_MODEL"], "claude-opus-5-5");
    assert!(claude["policy_env"]
        .get("BUZZ_ACP_TEAM_INSTRUCTIONS")
        .is_none());
}

/// The relay, its Blossom endpoint and the Sandbox manager behind it. The
/// one-agent add tests in `agent_tests.rs` share it.
#[derive(Default)]
pub(in crate::commands::paseo) struct Fake {
    pub(in crate::commands::paseo) manager: Option<Keys>,
    pub(in crate::commands::paseo) events: Vec<Event>,
    pub(in crate::commands::paseo) channel_rows: Vec<Event>,
    pub(in crate::commands::paseo) refuse_channel: Option<Uuid>,
    pub(in crate::commands::paseo) deploys: Vec<(Event, Value)>,
    /// Agent names whose deploy the manager refuses.
    pub(in crate::commands::paseo) refuse: Vec<String>,
    pub(in crate::commands::paseo) lose_reply: bool,
}

pub(in crate::commands::paseo) type Shared = Arc<Mutex<Fake>>;

async fn socket(fake: Shared, mut socket: WebSocket) {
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
            "AUTH" => {
                let auth: Event = serde_json::from_value(frame[1].clone()).unwrap();
                socket
                    .send(send(json!(["OK", auth.id, true, ""])))
                    .await
                    .unwrap();
            }
            "REQ" => socket.send(send(json!(["EOSE", frame[1]]))).await.unwrap(),
            "EVENT" => {
                let event: Event = serde_json::from_value(frame[1].clone()).unwrap();
                socket
                    .send(send(json!(["OK", event.id, true, ""])))
                    .await
                    .unwrap();
                let reply = {
                    let mut fake = fake.lock().unwrap();
                    let manager = fake.manager.clone().unwrap();
                    let opened = buzz_session_control::open_request(&event, &manager).unwrap();
                    assert_eq!(opened.request.op, Op::Deploy);
                    let payload = opened.request.payload.clone();
                    let name = payload["agent"]["name"].as_str().unwrap().to_owned();
                    let response = if fake.refuse.contains(&name) {
                        json!({"ok": false, "code": "capacity", "error": "no capacity"})
                    } else {
                        json!({"ok": true})
                    };
                    fake.deploys.push((event.clone(), payload));
                    if fake.lose_reply {
                        return;
                    }
                    buzz_session_control::build_reply(
                        &manager,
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

impl Fake {
    fn set_channel_role(&mut self, channel: &str, worker: &str, role: &str) {
        let Some(roster) = self
            .channel_rows
            .iter_mut()
            .find(|row| row.kind.as_u16() == 39002 && tag_value(row, "d") == Some(channel))
        else {
            return;
        };
        let mut tags: Vec<_> = roster
            .tags
            .iter()
            .filter(|t| {
                let parts = t.as_slice();
                !(parts[0] == "p" && parts.get(1).is_some_and(|key| key == worker))
            })
            .cloned()
            .collect();
        tags.push(tag(&["p", worker, "", role]).unwrap());
        *roster = EventBuilder::new(roster.kind, "")
            .tags(tags)
            .sign_with_keys(self.manager.as_ref().unwrap())
            .unwrap();
    }

    fn record_invitation(&mut self, event: &Event) {
        let channel = tag_value(event, "h").unwrap();
        let worker = tag_value(event, "p").unwrap();
        let Some(metadata) = self
            .channel_rows
            .iter()
            .find(|row| row.kind.as_u16() == 39000 && tag_value(row, "d") == Some(channel))
        else {
            return;
        };
        let role = tag_value(metadata, "join_role")
            .unwrap_or("member")
            .to_owned();
        self.set_channel_role(channel, worker, &role);
    }
}

pub(in crate::commands::paseo) async fn serve(fake: Shared) -> String {
    let app = Router::new()
        .route(
            "/",
            get(
                |State(fake): State<Shared>, upgrade: Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>| async move {
                    match upgrade {
                        Ok(upgrade) => upgrade.on_upgrade(move |ws| socket(fake, ws)).into_response(),
                        Err(_) => Json(json!({"self": fake.lock().unwrap().manager.as_ref().unwrap().public_key(), "supported_extensions": ["grant-create-only"]})).into_response(),
                    }
                },
            ),
        )
        // Channel metadata exists once a create command was accepted.
        .route(
            "/query",
            post(
                |State(fake): State<Shared>, Json(filters): Json<Value>| async move {
                    let wanted = filters[0]["#d"][0].as_str().unwrap_or_default().to_owned();
                    let fake = fake.lock().unwrap();
                    if filters[0]["consistency"] == "strong" {
                        let filter: nostr::Filter = serde_json::from_value(filters[0].clone()).unwrap();
                        let rows: Vec<_> = fake.channel_rows.iter()
                            .chain(fake.events.iter().filter(|event| matches!(event.kind.as_u16(), 0 | 30177 | 30180)))
                            .filter(|event| filter.match_event(event, Default::default()))
                            .collect();
                        return Json(json!(rows));
                    }
                    let exists = fake.events.iter().any(|event| {
                        event.kind.as_u16() == 9007
                            && tag_value(event, "h") == Some(wanted.as_str())
                    });
                    Json(if exists {
                        json!([{"kind": 39000, "tags": [["d", wanted]]}])
                    } else {
                        json!([])
                    })
                },
            ),
        )
        .route(
            "/events",
            post(
                |State(fake): State<Shared>, Json(event): Json<Event>| async move {
                    event.verify().unwrap();
                    let id = event.id;
                    let mut fake = fake.lock().unwrap();
                    let refused = event.kind.as_u16() == 9000 && fake.refuse_channel.is_some_and(|channel| tag_value(&event, "h") == Some(channel.to_string().as_str()));
                    if !refused && event.kind.as_u16() == 9000 {
                        fake.record_invitation(&event);
                    }
                    fake.events.push(event);
                    Json(json!({"event_id": id, "accepted": !refused, "message": if refused {"restricted: admin required"} else {""}}))
                },
            ),
        )
        .route(
            "/upload",
            put(|| async {
                Json(
                    json!({"url": "https://blossom.example/avatar.png", "sha256": "00",
                    "size": PNG.len(), "type": "image/png", "uploaded": 0}),
                )
            }),
        )
        .with_state(fake);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    address.to_string()
}

pub(in crate::commands::paseo) fn tag_value<'a>(event: &'a Event, name: &str) -> Option<&'a str> {
    event.tags.iter().find_map(|tag| match tag.as_slice() {
        [key, value, ..] if key == name => Some(value.as_str()),
        _ => None,
    })
}

pub(in crate::commands::paseo) fn channel_rows(
    relay: &Keys,
    owner: PublicKey,
    id: Uuid,
    channel_type: &str,
    role: &str,
    archived: bool,
    join_role: &str,
) -> [Event; 2] {
    let id = id.to_string();
    [
        EventBuilder::new(Kind::Custom(39002), "")
            .tags([
                tag(&["d", &id]).unwrap(),
                tag(&["p", &owner.to_hex(), "", role]).unwrap(),
            ])
            .sign_with_keys(relay)
            .unwrap(),
        EventBuilder::new(Kind::Custom(39000), "")
            .tags([
                tag(&["d", &id]).unwrap(),
                tag(&["name", channel_type]).unwrap(),
                tag(&["t", channel_type]).unwrap(),
                tag(&["join_role", join_role]).unwrap(),
                tag(&["archived", if archived { "true" } else { "false" }]).unwrap(),
            ])
            .sign_with_keys(relay)
            .unwrap(),
    ]
}

#[tokio::test]
async fn new_workers_join_current_posting_channels_and_retry_only_missing_memberships() {
    let owner = Keys::generate();
    let relay = Keys::generate();
    let stream = Uuid::new_v4();
    let forum = Uuid::new_v4();
    let first = Uuid::new_v4();
    let channels = [
        (first, "stream", "owner", false),
        (stream, "stream", "member", false),
        (forum, "forum", "owner", false),
        (Uuid::new_v4(), "dm", "member", false),
        (Uuid::new_v4(), "system", "member", false),
        (Uuid::new_v4(), "stream", "guest", false),
        (Uuid::new_v4(), "stream", "owner", true),
    ];
    let fake = Arc::new(Mutex::new(Fake {
        manager: Some(relay.clone()),
        refuse_channel: Some(forum),
        channel_rows: channels
            .iter()
            .flat_map(|&(id, ty, role, archived)| {
                channel_rows(
                    &relay,
                    owner.public_key(),
                    id,
                    ty,
                    role,
                    archived,
                    if id == forum { "guest" } else { "member" },
                )
            })
            .collect(),
        ..Fake::default()
    }));
    let address = serve(fake.clone()).await;
    let client = BuzzClient::new(format!("http://{address}"), owner.clone(), None, None).unwrap();
    let manager = Manager {
        relay: format!("ws://{address}"),
        owner: owner.clone(),
        manager: relay.public_key(),
    };
    let dir = tempfile::tempdir().unwrap();
    let options = |first_channel_only| Options {
        adopt_journal_manager: false,
        first_channel_only,
        keep_private: first_channel_only,
        channel: None,
        model: None,
        journal_dir: dir.path().into(),
        existing_channel: Some(first),
    };
    let mut team = parse_snapshot(&snapshot(), None).unwrap();
    team.members.remove(0);
    let report = import(&client, &manager, &team, options(false))
        .await
        .unwrap();
    assert!(outcome(&report).is_err());
    assert_eq!(report["agents"][0]["deployed"], true);
    assert_eq!(report["agents"][0]["shared"], true);
    assert_eq!(report["pending_channel_count"], 1);
    assert_eq!(report["pending_channels"][0]["channel_id"], json!(forum));
    {
        let mut fake = fake.lock().unwrap();
        assert_eq!(
            fake.deploys[0].1["agent"]["launch"]["policy_env"]["BUZZ_ACP_EFFORT_LEVEL"],
            "medium"
        );
        assert_eq!(
            fake.deploys[0].1["agent"]["launch"]["policy_env"]["ANTHROPIC_MODEL"],
            "claude-opus-5-5"
        );
        assert_eq!(
            fake.events
                .iter()
                .filter(|e| e.kind.as_u16() == 9000)
                .count(),
            3
        );
        for id in [first, stream, forum] {
            assert!(fake.events.iter().any(|e| e.kind.as_u16() == 9000
                && tag_value(e, "h") == Some(&id.to_string())
                && tag_value(e, "role").is_none()));
        }
        let grants: BTreeSet<_> = fake
            .events
            .iter()
            .filter_map(|event| {
                let grant = buzz_sdk::sharing::Grant::parse(event).ok()?;
                assert_eq!(event.pubkey, owner.public_key());
                assert!(grant.enabled);
                assert_eq!(grant.agent.to_hex(), report["agents"][0]["pubkey"]);
                Some(grant.channel)
            })
            .collect();
        assert_eq!(grants, BTreeSet::from([first, stream]));
        fake.events.clear();
        fake.refuse_channel = None;
        fake.channel_rows.extend(channel_rows(
            &relay,
            owner.public_key(),
            Uuid::new_v4(),
            "stream",
            "owner",
            false,
            "member",
        ));
    }
    // The relay accepts the invitation with its guest default. Only a posting role completes it.
    let guest = import(&client, &manager, &team, options(false))
        .await
        .unwrap();
    assert!(outcome(&guest).is_err());
    assert_eq!(guest["pending_channels"][0]["channel_id"], json!(forum));
    assert!(guest["pending_channels"][0]["error"]
        .as_str()
        .unwrap()
        .contains("posting access"));
    let existing_guest = import(&client, &manager, &team, options(false))
        .await
        .unwrap();
    assert!(outcome(&existing_guest).is_err());
    {
        let mut fake = fake.lock().unwrap();
        assert_eq!(
            fake.events.len(),
            1,
            "retry preserves the existing guest role"
        );
        fake.set_channel_role(
            &forum.to_string(),
            report["agents"][0]["pubkey"].as_str().unwrap(),
            "member",
        );
        fake.events.clear();
    }
    let retry = import(&client, &manager, &team, options(false))
        .await
        .unwrap();
    outcome(&retry).unwrap();
    assert_eq!(retry["agents"], report["agents"]);
    {
        let fake = fake.lock().unwrap();
        assert_eq!(fake.events.len(), 1);
        assert_eq!(
            tag_value(&fake.events[0], "h"),
            Some(forum.to_string().as_str())
        );
        assert!(
            buzz_sdk::sharing::Grant::parse(&fake.events[0])
                .unwrap()
                .enabled
        );
        assert_eq!(fake.deploys.len(), 1);
    }
    let complete = import(&client, &manager, &team, options(false))
        .await
        .unwrap();
    outcome(&complete).unwrap();
    assert_eq!(fake.lock().unwrap().events.len(), 1);
    team.name = "new-first-channel-only".into();
    fake.lock().unwrap().events.clear();
    outcome(
        &import(&client, &manager, &team, options(true))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        fake.lock()
            .unwrap()
            .events
            .iter()
            .filter(|e| e.kind.as_u16() == 9000)
            .count(),
        1
    );
    assert!(!fake
        .lock()
        .unwrap()
        .events
        .iter()
        .any(|event| buzz_sdk::sharing::Grant::parse(event).is_ok()));
    team.name = "over-limit".into();
    {
        let mut fake = fake.lock().unwrap();
        fake.events.clear();
        for _ in 0..64 {
            fake.channel_rows.extend(channel_rows(
                &relay,
                owner.public_key(),
                Uuid::new_v4(),
                "stream",
                "owner",
                false,
                "member",
            ));
        }
    }
    assert!(import(&client, &manager, &team, options(false))
        .await
        .unwrap_err()
        .to_string()
        .contains("agent_channel_limit"));
    assert!(fake.lock().unwrap().events.is_empty());
}

#[tokio::test]
async fn import_creates_lists_seats_and_deploys_each_agent_and_resumes() {
    let owner = Keys::generate();
    let manager_keys = Keys::generate();
    let fake = Arc::new(Mutex::new(Fake {
        manager: Some(manager_keys.clone()),
        refuse: vec!["dev-Tyr".into()],
        ..Fake::default()
    }));
    let address = serve(fake.clone()).await;
    let client = BuzzClient::new(format!("http://{address}"), owner.clone(), None, None).unwrap();
    let manager = Manager {
        relay: format!("ws://{address}"),
        owner: owner.clone(),
        manager: manager_keys.public_key(),
    };
    let journal_dir = tempfile::tempdir().unwrap();
    let options = || Options {
        adopt_journal_manager: false,
        keep_private: true,
        first_channel_only: false,
        channel: None,
        model: None,
        journal_dir: journal_dir.path().to_owned(),
        existing_channel: None,
    };
    let team = parse_snapshot(&snapshot(), Some("dev")).unwrap();

    // First run: Tyr's deploy is refused; everything else completes.
    let first = import(&client, &manager, &team, options()).await.unwrap();
    assert_eq!(first["failed"][0]["name"], "dev-Tyr");
    let error = outcome(&first).unwrap_err();
    assert!(
        error.to_string().contains("1 agent(s) did not deploy"),
        "{error}"
    );
    let path = Journal::path(
        journal_dir.path(),
        "dev-Asgard",
        client.relay_url(),
        &owner.public_key().to_hex(),
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "the journal holds agent keys");
    }
    let journal = Journal::load(&path).unwrap().unwrap();
    let frigg = &journal.members[0];
    assert!(frigg.profile && frigg.listed && frigg.joined && frigg.deployed);
    assert!(!journal.members[1].deployed);
    let channel = journal.channel_id.unwrap().to_string();
    // A newly loaded catalog never treats the published but refused listing
    // for Tyr as a deployment, even after restarting the plugin.
    let catalog = || {
        list_deployed(
            journal_dir.path(),
            client.relay_url(),
            &owner.public_key().to_hex(),
            &manager_keys.public_key().to_hex(),
        )
        .unwrap()
    };
    assert_eq!(
        catalog(),
        vec![json!({"name": "dev-Frigg", "pubkey": frigg.pubkey})]
    );
    {
        let fake = fake.lock().unwrap();
        let by_kind = |kind: u16| fake.events.iter().filter(move |e| e.kind.as_u16() == kind);
        // Profiles: signed by each agent, attested, with the uploaded avatar.
        let profiles: Vec<&Event> = by_kind(0).collect();
        assert_eq!(profiles.len(), 2);
        let content: Value = serde_json::from_str(&profiles[0].content).unwrap();
        assert_eq!(profiles[0].pubkey.to_hex(), frigg.pubkey);
        assert_eq!(content["name"], "dev-Frigg");
        assert_eq!(content["bot"], true);
        assert_eq!(content["picture"], "https://blossom.example/avatar.png");
        assert!(
            tag_value(profiles[0], "auth").is_some(),
            "the profile carries the attestation"
        );
        // Listings: owner-signed, one per agent.
        let listing = by_kind(LISTING_KIND).next().unwrap();
        assert_eq!(listing.pubkey, owner.public_key());
        assert_eq!(tag_value(listing, "d"), Some(frigg.pubkey.as_str()));
        assert_eq!(tag_value(listing, "runtime"), Some(REMOTE_RUNTIME));
        // The private team channel and both seats.
        let create = by_kind(9007).next().unwrap();
        assert_eq!(tag_value(create, "name"), Some("dev-Asgard"));
        assert_eq!(tag_value(create, "visibility"), Some("private"));
        assert_eq!(by_kind(9000).count(), 2);
        // Frigg's deploy: signed as Frigg, bound to its welcome thread.
        let (event, payload) = &fake.deploys[0];
        assert_eq!(event.pubkey.to_hex(), frigg.pubkey);
        let welcome = by_kind(9)
            .find(|e| tag_value(e, "p") == Some(frigg.pubkey.as_str()))
            .unwrap();
        assert_eq!(
            payload["provider_config"]["sandbox"],
            json!({"channel_id": channel, "thread_root": welcome.id.to_hex()})
        );
        assert_eq!(
            payload["provider_config"]["identity_policy"]["owner_pubkey"],
            owner.public_key().to_hex()
        );
        assert_eq!(payload["agent"]["auth_tag"], frigg.auth_tag);
        assert_eq!(payload["agent"]["launch"]["command"], "codex-acp");
        assert_eq!(
            payload["agent"]["launch"]["policy_env"]["BUZZ_ACP_REPLAY_FLOOR"],
            welcome.created_at.as_secs().to_string()
        );
    }

    // Rerun: only Tyr is retried, with its first identity and welcome
    // thread, so a retry never starts a second thread.
    // Nothing is republished for Frigg and no second channel is created.
    let (first_tyr, first_thread, first_request) = {
        let fake = fake.lock().unwrap();
        let (event, payload) = &fake.deploys[1];
        let opened = buzz_session_control::open_request(event, &manager_keys).unwrap();
        (
            event.pubkey,
            payload["provider_config"]["sandbox"]["thread_root"].clone(),
            opened.request.request_id,
        )
    };
    {
        let mut fake = fake.lock().unwrap();
        fake.refuse.clear();
        fake.lose_reply = true;
    }
    let events_before = fake.lock().unwrap().events.len();
    let mut changed_runtime = team.clone();
    changed_runtime.members[1].runtime = "buzz-agent".into();
    let lost = import(&client, &manager, &changed_runtime, options())
        .await
        .unwrap();
    assert_eq!(lost["agents"][1]["deployed"], false);
    assert_eq!(catalog().len(), 1);
    let replacement = Manager {
        relay: manager.relay.clone(),
        owner: owner.clone(),
        manager: Keys::generate().public_key(),
    };
    let before_switch = fake.lock().unwrap().deploys.len();
    assert!(import(&client, &replacement, &changed_runtime, options())
        .await
        .is_err());
    assert_eq!(fake.lock().unwrap().deploys.len(), before_switch);
    assert!(list_deployed(
        journal_dir.path(),
        client.relay_url(),
        &owner.public_key().to_hex(),
        &replacement.manager.to_hex()
    )
    .unwrap()
    .is_empty());
    fake.lock().unwrap().lose_reply = false;

    // Replay the in-flight attempt, even if the caller changes runtime or prompt.
    changed_runtime.members[1].runtime = "codex".into();
    changed_runtime.members[1].instructions = "Changed prompt".into();
    let report = import(&client, &manager, &changed_runtime, options())
        .await
        .unwrap();
    assert_eq!(report["agents"][1]["deployed"], true);
    assert_eq!(report["agents"][1]["harness"], "buzz-agent");
    assert!(outcome(&report).is_ok());
    assert_eq!(catalog().len(), 2);
    let journal = Journal::load(&path).unwrap().unwrap();
    assert_eq!(journal.members[1].pubkey, report["agents"][1]["pubkey"]);
    let shared = fake.clone();
    {
        let fake = fake.lock().unwrap();
        let new: Vec<u16> = fake.events[events_before..]
            .iter()
            .map(|e| e.kind.as_u16())
            .collect();
        assert_eq!(new, [9, 9], "only Tyr's saved welcome, resubmitted");
        assert_eq!(fake.deploys.len(), 4);
        let (retry, payload) = &fake.deploys[2];
        assert_eq!(retry.pubkey, first_tyr, "the retry keeps Tyr's first key");
        assert_eq!(payload["agent"]["launch"]["command"], "buzz-agent");
        assert_eq!(
            payload["provider_config"]["sandbox"]["thread_root"],
            first_thread
        );
        let opened = buzz_session_control::open_request(retry, &manager_keys).unwrap();
        assert_ne!(opened.request.request_id, first_request);
        assert_eq!(
            &fake.deploys[3].1, payload,
            "the lost reply keeps its original payload and request ID"
        );
        assert_eq!(
            fake.events[events_before].id.to_hex(),
            first_thread.as_str().unwrap()
        );
    }

    // A create command whose reply was lost: the journal holds the channel
    // ID but not its creation. A rerun finds the channel and creates none.
    let mut journal = Journal::load(&path).unwrap().unwrap();
    journal.channel_created = false;
    journal.save(&path).unwrap();
    let creates = |fake: &Shared| {
        fake.lock()
            .unwrap()
            .events
            .iter()
            .filter(|event| event.kind.as_u16() == 9007)
            .count()
    };
    assert_eq!(creates(&shared), 1);
    import(&client, &manager, &team, options()).await.unwrap();
    assert_eq!(
        creates(&shared),
        1,
        "an existing channel is not created again"
    );
    assert!(Journal::load(&path).unwrap().unwrap().channel_created);
    // A legacy deployed entry has no recorded runtime. Do not label it with
    // a newly requested runtime when no new deployment has occurred.
    let mut legacy = Journal::load(&path).unwrap().unwrap();
    legacy.members[0].runtime = None;
    legacy.save(&path).unwrap();
    std::fs::remove_file(agent_settings::state_path(
        &path,
        &legacy,
        &legacy.members[0].pubkey,
    ))
    .unwrap();
    let before = fake.lock().unwrap().deploys.len();
    let report = import(&client, &manager, &changed_runtime, options())
        .await
        .unwrap();
    assert_eq!(report["agents"][0]["harness"], "unknown");
    assert_eq!(fake.lock().unwrap().deploys.len(), before);
    let mut unbound = Journal::load(&path).unwrap().unwrap();
    unbound.manager = None;
    unbound.save(&path).unwrap();
    assert!(import(&client, &manager, &team, options()).await.is_err());
    let mut reconciled = options();
    reconciled.adopt_journal_manager = true;
    assert!(import(&client, &manager, &team, reconciled).await.is_ok());
    assert_eq!(fake.lock().unwrap().deploys.len(), before);
    let mut retry = Journal::load(&path).unwrap().unwrap();
    retry.members[0].deployed = false;
    retry.members[0].runtime = None;
    retry.members[0].request_id = Some(Uuid::new_v4().to_string());
    retry.save(&path).unwrap();
    let mut oversized = team.clone();
    oversized.members[0].instructions = "x".repeat(70_000);
    let rejected = import(&client, &manager, &oversized, options())
        .await
        .unwrap();
    assert!(!rejected["failed"].as_array().unwrap().is_empty());
    assert!(Journal::load(&path).unwrap().unwrap().members[0]
        .pending_launch
        .is_none());
    assert_eq!(fake.lock().unwrap().deploys.len(), before);
    let corrected = import(&client, &manager, &team, options()).await.unwrap();
    assert!(corrected["failed"].as_array().unwrap().is_empty());
    assert_eq!(fake.lock().unwrap().deploys.len(), before + 1);
}

#[test]
fn one_import_holds_the_journal_lock_at_a_time() {
    let directory = tempfile::tempdir().unwrap();
    let journal = directory.path().join("asgard.json");
    let held = JournalLock::acquire(&journal).unwrap();
    assert!(matches!(
        JournalLock::acquire(&journal),
        Err(CliError::Conflict(_))
    ));
    drop(held);
    assert!(
        !journal.with_extension("lock").exists(),
        "normal completion removes the legacy-compatible sentinel"
    );
    assert!(JournalLock::acquire(&journal).is_ok());
}

#[cfg(unix)]
#[test]
fn killed_new_import_releases_advisory_but_unmarked_legacy_locks_remain() {
    use std::process::{Command, Stdio};

    const CHILD_JOURNAL: &str = "BUZZ_TEAM_TEST_CHILD_JOURNAL";
    if let Some(path) = std::env::var_os(CHILD_JOURNAL) {
        let journal = PathBuf::from(path);
        let _held = JournalLock::acquire(&journal).unwrap();
        std::fs::write(journal.with_extension("ready"), "").unwrap();
        std::thread::sleep(Duration::from_secs(30));
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let journal = directory.path().join("interrupted.json");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "commands::paseo::team::tests::killed_new_import_releases_advisory_but_unmarked_legacy_locks_remain",
        ])
        .env(CHILD_JOURNAL, &journal)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    for _ in 0..500 {
        if journal.with_extension("ready").exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let competing = JournalLock::acquire(&journal);
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(matches!(competing, Err(CliError::Conflict(_))));
    assert!(
        JournalLock::acquire(&journal).is_ok(),
        "a killed new import releases its OS lock and reclaims only its marked sentinel"
    );
    std::fs::write(journal.with_extension("lock"), "").unwrap();
    assert!(
        matches!(JournalLock::acquire(&journal), Err(CliError::Conflict(_))),
        "an unmarked legacy lock still requires reconciliation"
    );
}

#[tokio::test]
async fn editor_saves_locally_and_retries_same_identity_thread_and_snapshot() {
    let owner = Keys::generate();
    let manager_keys = Keys::generate();
    let fake = Arc::new(Mutex::new(Fake {
        manager: Some(manager_keys.clone()),
        ..Fake::default()
    }));
    let address = serve(fake.clone()).await;
    let client = BuzzClient::new(format!("http://{address}"), owner.clone(), None, None).unwrap();
    let manager = Manager {
        relay: format!("ws://{address}"),
        owner: owner.clone(),
        manager: manager_keys.public_key(),
    };
    let directory = tempfile::tempdir().unwrap();
    let options = || Options {
        adopt_journal_manager: false,
        keep_private: true,
        first_channel_only: false,
        channel: None,
        model: None,
        journal_dir: directory.path().to_owned(),
        existing_channel: None,
    };
    let team = parse_snapshot(&snapshot(), Some("editor")).unwrap();
    let imported = import(&client, &manager, &team, options()).await.unwrap();
    let agent = PublicKey::from_hex(imported["agents"][0]["pubkey"].as_str().unwrap()).unwrap();
    let show = agent_settings::run(
        &client,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Show,
    )
    .await
    .unwrap();
    assert_eq!(show["applied"]["runtime"], "codex");
    assert_eq!(show["applied"]["instructions"], "You are Frigg.");
    std::fs::write(directory.path().join("unrelated.json"), "not json").unwrap();
    std::fs::create_dir(directory.path().join("directory.json")).unwrap();
    let original_deploys = fake.lock().unwrap().deploys.len();
    let update = json!({"revision": 0, "replace_unknown": false, "settings": {"runtime":"claude", "model":"model-fixture", "effort":"max", "fast":true, "instructions":"New instructions", "environment":{"TZ":"UTC","FEATURE_FLAG":"fixture"}}}).to_string();
    let saved = agent_settings::run(
        &client,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Save {
            input: update.clone(),
        },
    )
    .await
    .unwrap();
    assert_eq!(saved["revision"], 1);
    assert_eq!(saved["desired"]["runtime"], "claude");
    assert_eq!(saved["applied"]["runtime"], "codex");
    assert_eq!(
        fake.lock().unwrap().deploys.len(),
        original_deploys,
        "save sends no Deploy"
    );
    assert!(agent_settings::run(
        &client,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Save {
            input: update.clone(),
        },
    )
    .await
    .is_err());
    assert!(agent_settings::run(
        &client,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Apply {
            expected_revision: Some(0),
        },
    )
    .await
    .is_err());
    let events_before_prepare = fake.lock().unwrap().events.len();
    let prepared = agent_settings::run(
        &client,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Prepare {
            expected_revision: Some(1),
        },
    )
    .await
    .unwrap();
    assert_eq!(prepared["prepared"], true);
    assert_eq!(prepared["settings"]["pending"], true);
    assert_eq!(fake.lock().unwrap().events.len(), events_before_prepare);
    let prepared_path = Journal::path(
        directory.path(),
        &team.name,
        client.relay_url(),
        &owner.public_key().to_hex(),
    );
    let prepared_journal = Journal::load(&prepared_path).unwrap().unwrap();
    let prepared_state =
        agent_settings::state_path(&prepared_path, &prepared_journal, &agent.to_hex());
    let snapshot_before_sync_retry = std::fs::read(&prepared_state).unwrap();
    // The existing file is also the observable state left by cancellation
    // between rename and directory sync. A retry must persist before ack.
    std::fs::create_dir(prepared_state.with_extension("tmp")).unwrap();
    assert!(agent_settings::run(
        &client,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Prepare {
            expected_revision: Some(1),
        },
    )
    .await
    .is_err());
    std::fs::remove_dir(prepared_state.with_extension("tmp")).unwrap();
    let retried_prepare = agent_settings::run(
        &client,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Prepare {
            expected_revision: Some(1),
        },
    )
    .await
    .unwrap();
    assert_eq!(retried_prepare["prepared"], true);
    assert_eq!(
        std::fs::read(&prepared_state).unwrap(),
        snapshot_before_sync_retry
    );

    fake.lock().unwrap().lose_reply = true;
    assert!(agent_settings::run(
        &client,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Apply {
            expected_revision: Some(1),
        },
    )
    .await
    .is_err());
    let pending = agent_settings::run(
        &client,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Show,
    )
    .await
    .unwrap();
    assert_eq!(pending["pending"], true);
    assert_eq!(pending["applied"]["runtime"], "codex");
    let path = Journal::path(
        directory.path(),
        &team.name,
        client.relay_url(),
        &owner.public_key().to_hex(),
    );
    // Simulate an older importer rewriting only its known journal fields.
    let legacy_rewrite = Journal::load(&path).unwrap().unwrap();
    legacy_rewrite.save(&path).unwrap();
    assert_eq!(
        agent_settings::run(
            &client,
            &manager,
            directory.path(),
            &agent,
            agent_settings::AgentSettingsAction::Show,
        )
        .await
        .unwrap()["pending"],
        true
    );
    let attempt = fake.lock().unwrap().deploys.last().unwrap().1.clone();
    assert_eq!(attempt["agent"]["launch"]["command"], "claude-agent-acp");
    assert_eq!(
        attempt["agent"]["launch"]["policy_env"]["BUZZ_ACP_EFFORT_LEVEL"],
        "max"
    );
    assert_eq!(
        attempt["agent"]["launch"]["policy_env"]["BUZZ_ACP_FAST_MODE"],
        "on"
    );
    assert_eq!(attempt["agent"]["launch"]["env"]["FEATURE_FLAG"], "fixture");
    assert!(agent_settings::run(
        &client,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Save {
            input: update.clone(),
        },
    )
    .await
    .is_err());
    fake.lock().unwrap().lose_reply = false;
    let applied = agent_settings::run(
        &client,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Apply {
            expected_revision: Some(1),
        },
    )
    .await
    .unwrap();
    assert_eq!(applied["applied"], true);
    assert_eq!(applied["settings"]["pending"], false);
    assert_eq!(applied["settings"]["applied"]["runtime"], "claude");
    assert_eq!(
        fake.lock().unwrap().deploys.last().unwrap().1,
        attempt,
        "uncertain retry reuses full payload including request ID and thread"
    );
    let completed_count = fake.lock().unwrap().deploys.len();
    let completed_events = fake.lock().unwrap().events.len();
    std::fs::create_dir(prepared_state.with_extension("tmp")).unwrap();
    assert!(agent_settings::run(
        &client,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Apply {
            expected_revision: Some(1),
        },
    )
    .await
    .is_err());
    std::fs::remove_dir(prepared_state.with_extension("tmp")).unwrap();
    // The previous response can be lost after its successful durable write.
    agent_settings::run(
        &client,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Apply {
            expected_revision: Some(1),
        },
    )
    .await
    .unwrap();
    assert_eq!(fake.lock().unwrap().deploys.len(), completed_count);
    assert_eq!(fake.lock().unwrap().events.len(), completed_events);
    let verification = fake
        .lock()
        .unwrap()
        .events
        .iter()
        .filter(|event| event.kind.as_u16() == 9)
        .last()
        .unwrap()
        .clone();
    assert_eq!(
        tag_value(&verification, "p"),
        None,
        "the verification root must not trigger the mention listener's old registration"
    );
    assert!(!verification.content.contains('@'));
    let before = fake.lock().unwrap().deploys.len();
    let imported_again = import(&client, &manager, &team, options()).await.unwrap();
    assert_eq!(imported_again["agents"][0]["harness"], "claude");
    assert_eq!(
        fake.lock().unwrap().deploys.len(),
        before,
        "import does not overwrite deployed settings"
    );
    let updated = json!({"revision": 1, "replace_unknown": false, "settings": {"runtime":"codex", "model":"replacement-model", "effort":null,"fast":false,"instructions":"Second update","environment":{}}}).to_string();
    agent_settings::run(
        &client,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Save {
            input: updated.clone(),
        },
    )
    .await
    .unwrap();
    let path = Journal::path(
        directory.path(),
        &team.name,
        client.relay_url(),
        &owner.public_key().to_hex(),
    );
    // Failure to persist the pending request must prevent all publication.
    let state_file = agent_settings::state_path(
        &path,
        &Journal::load(&path).unwrap().unwrap(),
        &agent.to_hex(),
    );
    std::fs::create_dir(state_file.with_extension("tmp")).unwrap();
    let writes_before = fake.lock().unwrap().events.len();
    assert!(agent_settings::run(
        &client,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Apply {
            expected_revision: Some(2),
        },
    )
    .await
    .is_err());
    assert_eq!(fake.lock().unwrap().events.len(), writes_before);
    std::fs::remove_dir(state_file.with_extension("tmp")).unwrap();
    fake.lock().unwrap().refuse.push("editor-Frigg".into());
    assert!(agent_settings::run(
        &client,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Apply {
            expected_revision: Some(2),
        },
    )
    .await
    .is_err());
    let refused = agent_settings::run(
        &client,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Show,
    )
    .await
    .unwrap();
    assert_eq!(refused["applyStatus"], "refused");
    assert_eq!(refused["pending"], false);
    assert_eq!(refused["applied"]["runtime"], "claude");
    let rejected_payload = fake.lock().unwrap().deploys.last().unwrap().1.clone();
    fake.lock().unwrap().refuse.clear();
    agent_settings::run(
        &client,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Apply {
            expected_revision: Some(2),
        },
    )
    .await
    .unwrap();
    let retried = fake.lock().unwrap().deploys.last().unwrap().1.clone();
    assert_ne!(rejected_payload["request_id"], retried["request_id"]);
    assert_eq!(
        rejected_payload["provider_config"],
        retried["provider_config"]
    );
    assert_eq!(rejected_payload["agent"], retried["agent"]);
    let mut correction: Value = serde_json::from_str(&updated).unwrap();
    correction["revision"] = json!(2);
    correction["settings"]["model"] = json!("refused-model");
    agent_settings::run(
        &client,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Save {
            input: correction.to_string(),
        },
    )
    .await
    .unwrap();
    fake.lock().unwrap().refuse.push("editor-Frigg".into());
    assert!(agent_settings::run(
        &client,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Apply {
            expected_revision: Some(3),
        },
    )
    .await
    .is_err());
    correction["revision"] = json!(3);
    correction["settings"]["model"] = json!("corrected-model");
    agent_settings::run(
        &client,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Save {
            input: correction.to_string(),
        },
    )
    .await
    .unwrap();
    fake.lock().unwrap().refuse.clear();
    agent_settings::run(
        &client,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Apply {
            expected_revision: Some(4),
        },
    )
    .await
    .unwrap();
    // A legacy record cannot silently replace unknown current settings.
    let mut legacy = Journal::load(&path).unwrap().unwrap();
    legacy.members[0].settings = agent_settings::State::default();
    legacy.save(&path).unwrap();
    std::fs::remove_file(agent_settings::state_path(&path, &legacy, &agent.to_hex())).unwrap();
    let unknown = agent_settings::run(
        &client,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Show,
    )
    .await
    .unwrap();
    assert_eq!(unknown["known"], false);
    assert_eq!(unknown["applied"], Value::Null);
    assert!(agent_settings::run(
        &client,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Save {
            input: update.clone(),
        },
    )
    .await
    .is_err());
    let stranger =
        BuzzClient::new(client.relay_url().into(), Keys::generate(), None, None).unwrap();
    assert!(agent_settings::run(
        &stranger,
        &manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Show,
    )
    .await
    .is_err());
    let other_manager = Manager {
        relay: manager.relay.clone(),
        owner: owner.clone(),
        manager: Keys::generate().public_key(),
    };
    assert!(agent_settings::run(
        &client,
        &other_manager,
        directory.path(),
        &agent,
        agent_settings::AgentSettingsAction::Show,
    )
    .await
    .is_err());
    let empty = tempfile::tempdir().unwrap();
    assert!(agent_settings::run(
        &client,
        &manager,
        empty.path(),
        &agent,
        agent_settings::AgentSettingsAction::Show,
    )
    .await
    .unwrap_err()
    .to_string()
    .contains("original enrolled host"));
    assert!(!saved.to_string().contains("nsec"));
    assert!(!saved.to_string().contains("auth_tag"));
}

#[tokio::test]
async fn saved_launch_aliases_and_paths_require_replace_unknown_confirmation() {
    let owner = Keys::generate();
    let manager_keys = Keys::generate();
    let fake = Arc::new(Mutex::new(Fake {
        manager: Some(manager_keys.clone()),
        ..Fake::default()
    }));
    let address = serve(fake).await;
    let client = BuzzClient::new(format!("http://{address}"), owner.clone(), None, None).unwrap();
    let manager = Manager {
        relay: format!("ws://{address}"),
        owner: owner.clone(),
        manager: manager_keys.public_key(),
    };

    for unknown_command in ["codex", "/opt/codex-acp", "claude-code"] {
        let directory = tempfile::tempdir().unwrap();
        let mut team = parse_snapshot(&snapshot(), None).unwrap();
        team.members.truncate(1);
        import(
            &client,
            &manager,
            &team,
            Options {
                adopt_journal_manager: false,
                first_channel_only: false,
                keep_private: true,
                channel: None,
                model: None,
                journal_dir: directory.path().into(),
                existing_channel: None,
            },
        )
        .await
        .unwrap();

        let path = Journal::path(
            directory.path(),
            "Asgard",
            client.relay_url(),
            &owner.public_key().to_hex(),
        );
        let journal = Journal::load(&path).unwrap().unwrap();
        let agent = PublicKey::from_hex(&journal.members[0].pubkey).unwrap();
        let state_file = agent_settings::state_path(&path, &journal, &agent.to_hex());
        let mut record: Value =
            serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
        record["state"]["last_launch"] = json!({
            "command": unknown_command,
            "args": [],
            "env": {},
            "policy_env": {},
            "owner_pubkey": owner.public_key().to_hex(),
        });
        std::fs::write(&state_file, serde_json::to_vec(&record).unwrap()).unwrap();

        let member_name = &journal.members[0].name;
        assert_eq!(
            agent_settings::confirmed_runtime(&path, &journal, member_name).unwrap(),
            None,
            "confirmed_runtime must return None for {unknown_command:?}"
        );

        let show = agent_settings::run(
            &client,
            &manager,
            directory.path(),
            &agent,
            agent_settings::AgentSettingsAction::Show,
        )
        .await
        .unwrap();
        assert_eq!(show["known"], false, "Show known for {unknown_command:?}");
        assert_eq!(
            show["applied"],
            Value::Null,
            "Show applied for {unknown_command:?}"
        );

        let without_confirm = json!({
            "revision": 0,
            "replace_unknown": false,
            "settings": {
                "runtime": "codex",
                "model": "model-fixture",
                "effort": "high",
                "fast": false,
                "instructions": "Replacement instructions",
                "environment": {}
            }
        })
        .to_string();
        let err = agent_settings::run(
            &client,
            &manager,
            directory.path(),
            &agent,
            agent_settings::AgentSettingsAction::Save {
                input: without_confirm,
            },
        )
        .await
        .unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("confirm replacement of unknown legacy settings"),
            "Save without replace_unknown for {unknown_command:?}: {message}"
        );

        let with_confirm = json!({
            "revision": 0,
            "replace_unknown": true,
            "settings": {
                "runtime": "codex",
                "model": "model-fixture",
                "effort": "high",
                "fast": false,
                "instructions": "Replacement instructions",
                "environment": {}
            }
        })
        .to_string();
        let saved = agent_settings::run(
            &client,
            &manager,
            directory.path(),
            &agent,
            agent_settings::AgentSettingsAction::Save {
                input: with_confirm,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            saved["revision"], 1,
            "Save with replace_unknown for {unknown_command:?}"
        );
        assert_eq!(
            saved["desired"]["runtime"], "codex",
            "desired runtime for {unknown_command:?}"
        );
    }
}
