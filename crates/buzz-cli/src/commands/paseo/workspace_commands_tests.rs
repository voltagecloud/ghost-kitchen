use super::*;
use axum::{
    extract::State,
    routing::{get, post},
    Json, Router,
};
use nostr::Keys;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Relay {
    relay_keys: Option<Keys>,
    heads: Vec<Event>,
    metadata: Vec<Value>,
    rosters: Vec<Value>,
    discovery_rosters: Option<Vec<Value>>,
    writes: Vec<Event>,
    fail_add: bool,
    replacement: Option<Event>,
}
fn value<'a>(event: &'a Event, key: &str) -> Option<&'a str> {
    event.tags.iter().find_map(|t| match t.as_slice() {
        [k, v, ..] if k == key => Some(v.as_str()),
        _ => None,
    })
}
fn sign_roster(state: &Relay, roster: &Value) -> Value {
    let tags: Vec<Tag> = serde_json::from_value(roster["tags"].clone()).unwrap();
    json!(EventBuilder::new(nostr::Kind::Custom(39002), "")
        .tags(tags)
        .sign_with_keys(state.relay_keys.as_ref().unwrap())
        .unwrap())
}
async fn query(State(state): State<Arc<Mutex<Relay>>>, Json(filters): Json<Value>) -> Json<Value> {
    let state = state.lock().unwrap();
    let f = &filters[0];
    assert_eq!(f["consistency"], "strong");
    let mut values = match f["kinds"][0].as_u64().unwrap() {
        39000 => state.metadata.clone(),
        39002 => state
            .discovery_rosters
            .clone()
            .unwrap_or_else(|| state.rosters.clone()),
        _ => state.heads.iter().map(|e| json!(e)).collect(),
    };
    values.retain(|e| {
        if !f["kinds"].as_array().unwrap().contains(&e["kind"]) {
            return false;
        }
        if let Some(authors) = f["authors"].as_array() {
            if !authors.contains(&e["pubkey"]) {
                return false;
            }
        }
        for key in ["#d", "#p"] {
            if let Some(wanted) = f[key].as_array() {
                if !e["tags"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t[0] == key[1..] && wanted.contains(&t[1]))
                {
                    return false;
                }
            }
        }
        true
    });
    if f["kinds"][0] == 39002 && f["authors"].is_array() && f["#d"].is_array() {
        assert_eq!(f["consistency"], "strong");
        values = state
            .rosters
            .iter()
            .filter(|e| e["tags"][0][1] == f["#d"][0])
            .map(|e| sign_roster(&state, e))
            .collect();
    } else if f["kinds"][0] == 39002 && f["authors"].is_array() && f["#p"].is_array() {
        values = state
            .rosters
            .iter()
            .filter(|e| {
                e["tags"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t[0] == "p" && f["#p"][0] == t[1])
            })
            .map(|e| sign_roster(&state, e))
            .collect();
    }
    Json(json!(values))
}
async fn publish_event(
    State(state): State<Arc<Mutex<Relay>>>,
    Json(event): Json<Event>,
) -> Json<Value> {
    event.verify().unwrap();
    let mut state = state.lock().unwrap();
    let accepted = !(state.fail_add && event.kind.as_u16() == 9000);
    if accepted {
        match event.kind.as_u16() {
            30621 => {
                state.heads.retain(|h| {
                    !(h.kind == event.kind
                        && h.pubkey == event.pubkey
                        && h.tags.identifier() == event.tags.identifier())
                });
                state.heads.push(event.clone());
                if let Some(replacement) = state.replacement.take() {
                    state.heads.retain(|head| head.id != event.id);
                    state.heads.push(replacement);
                }
            }
            5 => {
                let coord = value(&event, "a").unwrap();
                state.heads.retain(|h| {
                    format!(
                        "{}:{}:{}",
                        h.kind.as_u16(),
                        h.pubkey,
                        h.tags.identifier().unwrap_or("")
                    ) != coord
                });
            }
            9000 => {
                let channel = value(&event, "h").unwrap();
                let key = value(&event, "p").unwrap();
                let roster = state
                    .rosters
                    .iter_mut()
                    .find(|e| {
                        e["tags"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|t| t[0] == "d" && t[1] == channel)
                    })
                    .unwrap();
                let tags = roster["tags"].as_array_mut().unwrap();
                tags.retain(|tag| !(tag[0] == "p" && tag[1] == key));
                tags.push(json!(["p", key, "", "member"]));
            }
            _ => panic!("unexpected write"),
        }
    }
    let id = event.id;
    state.writes.push(event);
    Json(
        json!({"accepted":accepted,"event_id":id,"message":if accepted {""} else {"blocked: fixture"}}),
    )
}
async fn fixture() -> (BuzzClient, Arc<Mutex<Relay>>, tokio::task::JoinHandle<()>) {
    let owner = Keys::generate();
    let state = Arc::new(Mutex::new(Relay {
        relay_keys: Some(Keys::generate()),
        metadata: vec![json!({"kind":39000,"tags":[["d",Uuid::nil().to_string()],["t","stream"]]})],
        rosters: vec![
            json!({"kind":39002,"tags":[["d",Uuid::nil().to_string()],["p",owner.public_key().to_hex(),"","member"]]}),
        ],
        ..Relay::default()
    }));
    let app = Router::new()
        .route("/", get(|State(state): State<Arc<Mutex<Relay>>>| async move {
            Json(json!({"self": state.lock().unwrap().relay_keys.as_ref().unwrap().public_key().to_hex()}))
        }))
        .route("/query", post(query))
        .route("/events", post(publish_event))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (
        BuzzClient::new(url, owner, None, None).unwrap(),
        state,
        server,
    )
}
fn create(agents: Vec<PublicKey>) -> WorkspaceCmd {
    WorkspaceCmd::Create {
        gateway: None,
        slug: Some("scratch".into()),
        name: Some("Scratch".into()),
        channel: Uuid::nil(),
        source: vec![],
        repo: vec![],
        listed: false,
        agent: agents,
    }
}
fn update() -> WorkspaceCmd {
    WorkspaceCmd::Update {
        slug: "scratch".into(),
        name: Some("Renamed".into()),
        channel: None,
        source: vec![],
        clear_sources: false,
        listed: false,
        unlisted: false,
        activity: None,
    }
}
fn activity_tags(event: &Event) -> Vec<Vec<String>> {
    event
        .tags
        .iter()
        .filter(|t| t.as_slice()[0] == "buzz-activity")
        .map(|t| t.as_slice().to_vec())
        .collect()
}
#[tokio::test]
async fn activity_update_sets_and_removes_one_marker() {
    let (client, state, server) = fixture().await;
    execute(create(vec![]), &client).await.unwrap();
    assert!(activity_tags(state.lock().unwrap().heads.last().unwrap()).is_empty());
    let set = |activity| WorkspaceCmd::Update {
        slug: "scratch".into(),
        name: None,
        channel: None,
        source: vec![],
        clear_sources: false,
        listed: false,
        unlisted: false,
        activity: Some(activity),
    };
    // Public, twice: still exactly one marker.
    for _ in 0..2 {
        execute(set(Activity::Channel), &client).await.unwrap();
        assert_eq!(
            activity_tags(state.lock().unwrap().heads.last().unwrap()),
            vec![vec!["buzz-activity".to_string(), "channel".to_string()]]
        );
    }
    // Editing another field keeps the marker.
    execute(update(), &client).await.unwrap();
    {
        let state = state.lock().unwrap();
        let head = state.heads.last().unwrap();
        assert_eq!(value(head, "name"), Some("Renamed"));
        assert_eq!(activity_tags(head).len(), 1);
    }
    execute(set(Activity::Private), &client).await.unwrap();
    assert!(activity_tags(state.lock().unwrap().heads.last().unwrap()).is_empty());
    server.abort();
}

/// The `workspace activity` read must include the records of every gateway
/// the owner has granted: a gateway-signed workspace in the channel keeps
/// the owner private (Decision 1, slice 1). Fails if the read drops them.
#[tokio::test]
async fn activity_read_counts_granted_gateway_records() {
    let (client, state, server) = fixture().await;
    let owner = client.keys().clone();
    let gateway = Keys::generate();
    let channel = Uuid::nil();
    let record = |keys: &Keys, slug: &str, extra: &[&str]| {
        let mut tags = vec![
            tag(&["d", slug]).unwrap(),
            tag(&["buzz-paseo", "workspace"]).unwrap(),
            tag(&["buzz-channel", &channel.to_string()]).unwrap(),
            tag(&["buzz-activity", "channel"]).unwrap(),
        ];
        if !extra.is_empty() {
            tags.push(tag(extra).unwrap());
        }
        build("", tags).unwrap().sign_with_keys(keys).unwrap()
    };
    let now = Timestamp::now().as_secs();
    let read = || WorkspaceCmd::Activity {
        channel,
        owner: vec![owner.public_key()],
    };
    {
        let mut state = state.lock().unwrap();
        state.heads.push(record(&owner, "mine", &[]));
        state.heads.push(
            buzz_sdk::gateway::Delegation::grant(gateway.public_key(), now + 3600, now)
                .unwrap()
                .sign_with_keys(&owner)
                .unwrap(),
        );
    }
    let public = |v: Value| v["owners"][0]["public"].clone();
    assert_eq!(public(execute(read(), &client).await.unwrap()), json!(true));
    let owner_hex = owner.public_key().to_hex();
    state
        .lock()
        .unwrap()
        .heads
        .push(record(&gateway, "hosted", &["buzz-owner", &owner_hex]));
    assert_eq!(
        public(execute(read(), &client).await.unwrap()),
        json!(false)
    );
    // A stranger's record naming the owner does not count: not granted.
    let stranger = Keys::generate();
    {
        let mut state = state.lock().unwrap();
        state.heads.retain(|e| e.pubkey != gateway.public_key());
        state
            .heads
            .push(record(&stranger, "fake", &["buzz-owner", &owner_hex]));
    }
    assert_eq!(public(execute(read(), &client).await.unwrap()), json!(true));
    server.abort();
}

#[test]
fn activity_update_replaces_a_malformed_marker() {
    let keys = Keys::generate();
    let head = nostr::EventBuilder::new(nostr::Kind::Custom(30621), "")
        .tags([
            tag(&["d", "scratch"]).unwrap(),
            tag(&["buzz-paseo", "workspace"]).unwrap(),
            tag(&["buzz-activity", "public"]).unwrap(),
            tag(&["buzz-activity", "channel"]).unwrap(),
            tag(&["custom", "kept"]).unwrap(),
        ])
        .sign_with_keys(&keys)
        .unwrap();
    let tags = update_tags(
        &head,
        None,
        None,
        &[],
        false,
        false,
        false,
        Some(Activity::Channel),
    )
    .unwrap();
    let marks: Vec<_> = tags
        .iter()
        .filter(|t| t.as_slice()[0] == "buzz-activity")
        .collect();
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].as_slice(), ["buzz-activity", "channel"]);
    assert!(tags.iter().any(|t| t.as_slice() == ["custom", "kept"]));
}
#[tokio::test]
async fn create_rejects_hashed_slugs_before_membership_or_publication() {
    let (client, state, server) = fixture().await;
    for invalid in [
        "Payments",
        "payments review",
        "é",
        "x&owner=other",
        "../payments",
        "_private",
        "",
        &"a".repeat(65),
    ] {
        let mut command = create(vec![]);
        if let WorkspaceCmd::Create { slug, .. } = &mut command {
            *slug = Some(invalid.into());
        }
        let error = execute(command, &client).await.unwrap_err();
        assert!(matches!(error, CliError::Usage(_)), "{error}");
        assert!(error.to_string().contains("^[a-z0-9][a-z0-9._-]{0,63}$"));
        assert!(error.to_string().contains("payments-review"));
        assert!(state.lock().unwrap().writes.is_empty());
    }
    let mut command = create(vec![]);
    if let WorkspaceCmd::Create { slug, .. } = &mut command {
        *slug = Some("payments-review".into());
    }
    execute(command, &client).await.unwrap();
    assert_eq!(state.lock().unwrap().writes.len(), 1);
    server.abort();
}

#[tokio::test]
async fn workers_intersect_attested_ownership_with_current_posting_membership() {
    let (client, state, server) = fixture().await;
    execute(create(vec![]), &client).await.unwrap();
    let owner = client.keys().public_key();
    let lookup = |directory: &str| {
        execute(
            WorkspaceCmd::Workers {
                owner,
                directory: directory.to_owned(),
            },
            &client,
        )
    };
    let worker = Keys::generate();
    let other = Keys::generate();
    {
        let mut relay = state.lock().unwrap();
        relay.writes.clear();
        for (agent, attester, role) in [
            (&worker, client.keys(), Some("member")),
            (&other, client.keys(), None),
            (&Keys::generate(), client.keys(), Some("guest")),
            (&Keys::generate(), &other, Some("member")),
        ] {
            let key = agent.public_key();
            let auth = buzz_sdk::nip_oa::compute_auth_tag(attester, &key, "").unwrap();
            relay.heads.push(
                EventBuilder::new(nostr::Kind::Custom(30177), "{}")
                    .tag(Tag::parse(["d", &key.to_hex()]).unwrap())
                    .sign_with_keys(client.keys())
                    .unwrap(),
            );
            relay.heads.push(
                EventBuilder::new(nostr::Kind::Metadata, r#"{"name":"Casey"}"#)
                    .tag(buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap())
                    .sign_with_keys(agent)
                    .unwrap(),
            );
            if let Some(role) = role {
                relay.rosters[0]["tags"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!(["p", key.to_hex(), "", role]));
            }
        }
    }
    assert!(lookup("other").await.is_err());
    let result = lookup("scratch").await.unwrap();
    assert_eq!(
        result["agents"],
        json!([{"pubkey": worker.public_key(), "name": "Casey"}])
    );
    state.lock().unwrap().rosters.clear();
    assert!(lookup("scratch").await.is_err());
    assert!(state.lock().unwrap().writes.is_empty());
    server.abort();
}

#[tokio::test]
async fn create_is_rootless_idempotent_and_adds_live_gateway_once() {
    let (client, state, server) = fixture().await;
    let gateway = Keys::generate().public_key();
    let now = Timestamp::now().as_secs();
    state.lock().unwrap().heads.push(
        buzz_sdk::gateway::Delegation::grant(gateway, now + 3600, now)
            .unwrap()
            .sign_with_keys(client.keys())
            .unwrap(),
    );
    execute(create(vec![]), &client).await.unwrap();
    let again = execute(create(vec![]), &client).await.unwrap();
    assert_eq!(again["unchanged"], true);
    let listed = execute(
        WorkspaceCmd::List {
            owner: Some(client.keys().public_key()),
            with_archived: false,
            with_shared: false,
        },
        &client,
    )
    .await
    .unwrap();
    assert_eq!(listed[0]["directory"], "scratch");
    {
        let state = state.lock().unwrap();
        assert_eq!(
            state
                .writes
                .iter()
                .filter(|e| e.kind.as_u16() == 9000)
                .count(),
            1
        );
        assert_eq!(
            state
                .writes
                .iter()
                .filter(|e| e.kind.as_u16() == 30621)
                .count(),
            1
        );
        let project = state
            .heads
            .iter()
            .find(|e| e.kind.as_u16() == 30621)
            .unwrap();
        assert!(workspaces::marked(project));
        assert_eq!(value(project, "buzz-visibility"), Some("unlisted"));
        assert!(project.tags.iter().all(|t| t.as_slice()[0] != "a"));
    }
    execute(
        WorkspaceCmd::Delete {
            slug: "scratch".into(),
        },
        &client,
    )
    .await
    .unwrap();
    assert_eq!(
        execute(
            WorkspaceCmd::List {
                owner: None,
                with_archived: false,
                with_shared: false,
            },
            &client
        )
        .await
        .unwrap(),
        json!([])
    );
    server.abort();
}
#[tokio::test]
async fn prepare_checks_workspace_binding_and_delegation_and_adds_agent_once() {
    let (client, state, server) = fixture().await;
    let gateway = Keys::generate().public_key();
    let agent = Keys::generate();
    let now = Timestamp::now().as_secs();
    let auth = buzz_sdk::nip_oa::compute_auth_tag(client.keys(), &agent.public_key(), "").unwrap();
    let auth: Tag = serde_json::from_str(&auth).unwrap();
    {
        let mut state = state.lock().unwrap();
        state.heads.push(
            buzz_sdk::gateway::Delegation::grant(gateway, now + 3600, now)
                .unwrap()
                .sign_with_keys(client.keys())
                .unwrap(),
        );
        state.heads.push(
            EventBuilder::new(nostr::Kind::Metadata, "{}")
                .tag(auth)
                .sign_with_keys(&agent)
                .unwrap(),
        );
    }
    execute(create(vec![]), &client).await.unwrap();
    let prepare = |channel, gateway| WorkspaceCmd::Prepare {
        slug: "scratch".into(),
        channel,
        gateway,
        agent: Some(agent.public_key()),
        share_agent: false,
    };
    let writes = state.lock().unwrap().writes.len();
    assert!(execute(prepare(Uuid::new_v4(), gateway), &client)
        .await
        .is_err());
    assert!(
        execute(prepare(Uuid::nil(), Keys::generate().public_key()), &client)
            .await
            .is_err()
    );
    assert_eq!(state.lock().unwrap().writes.len(), writes);
    execute(prepare(Uuid::nil(), gateway), &client)
        .await
        .unwrap();
    execute(prepare(Uuid::nil(), gateway), &client)
        .await
        .unwrap();
    {
        let state = state.lock().unwrap();
        assert_eq!(state.writes.len(), writes + 1);
        let added = &state.writes[writes];
        assert_eq!(added.kind.as_u16(), 9000);
        assert_eq!(
            value(added, "p"),
            Some(agent.public_key().to_hex().as_str())
        );
    }
    server.abort();
}

#[tokio::test]
async fn failed_membership_is_resumable_and_does_not_publish_project() {
    let (client, state, server) = fixture().await;
    let gateway = Keys::generate().public_key();
    let now = Timestamp::now().as_secs();
    {
        let mut state = state.lock().unwrap();
        state.fail_add = true;
        state.heads.push(
            buzz_sdk::gateway::Delegation::grant(gateway, now + 3600, now)
                .unwrap()
                .sign_with_keys(client.keys())
                .unwrap(),
        );
    }
    assert!(execute(create(vec![]), &client).await.is_err());
    assert!(!state
        .lock()
        .unwrap()
        .writes
        .iter()
        .any(|e| e.kind.as_u16() == 30621));
    state.lock().unwrap().fail_add = false;
    execute(create(vec![]), &client).await.unwrap();
    server.abort();
}
#[tokio::test]
async fn unmarked_projects_are_not_listed_updated_deleted_or_overwritten() {
    let (client, state, server) = fixture().await;
    let tags = vec![
        tag(&["d", "scratch"]).unwrap(),
        tag(&["buzz-channel", &Uuid::nil().to_string()]).unwrap(),
    ];
    state
        .lock()
        .unwrap()
        .heads
        .push(client.sign_event(build("", tags).unwrap()).unwrap());
    assert_eq!(
        execute(
            WorkspaceCmd::List {
                owner: None,
                with_archived: false,
                with_shared: false,
            },
            &client
        )
        .await
        .unwrap(),
        json!([])
    );
    for cmd in [
        create(vec![]),
        update(),
        WorkspaceCmd::Delete {
            slug: "scratch".into(),
        },
    ] {
        assert!(execute(cmd, &client).await.is_err());
    }
    assert!(state.lock().unwrap().writes.is_empty());
    server.abort();
}
#[tokio::test]
async fn update_preserves_members_description_content_and_unknown_tags() {
    let (client, state, server) = fixture().await;
    execute(create(vec![]), &client).await.unwrap();
    {
        let mut state = state.lock().unwrap();
        let head = state.heads.pop().unwrap();
        let mut tags: Vec<_> = head.tags.iter().cloned().collect();
        tags.extend([
            tag(&["a", &format!("30617:{}:repo", client.keys().public_key())]).unwrap(),
            tag(&["description", "keep"]).unwrap(),
            tag(&["extension", "keep", "also"]).unwrap(),
        ]);
        state.heads.push(
            client
                .sign_event(build("keep content", tags).unwrap())
                .unwrap(),
        );
    }
    execute(update(), &client).await.unwrap();
    let state = state.lock().unwrap();
    let head = state.heads.last().unwrap();
    assert_eq!(value(head, "name"), Some("Renamed"));
    assert_eq!(value(head, "description"), Some("keep"));
    assert!(value(head, "a").is_some());
    assert_eq!(head.content, "keep content");
    assert!(head
        .tags
        .iter()
        .any(|t| t.as_slice() == ["extension", "keep", "also"]));
    server.abort();
}
#[tokio::test]
async fn warns_for_missing_agent_and_over_64_channels() {
    let (client, state, server) = fixture().await;
    let agent = Keys::generate().public_key();
    for _ in 0..65 {
        state.lock().unwrap().rosters.push(
            json!({"kind":39002,"tags":[["d",Uuid::new_v4().to_string()],["p",agent.to_hex(),"","member"]]}),
        );
    }
    let response = execute(create(vec![agent]), &client).await.unwrap();
    let warnings = response["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 2);
    assert!(
        warnings[1].as_str().unwrap().ends_with(
            "belongs to 65 channels; the mention launcher watches at most 64 and stops launching it until it belongs to 64 or fewer"
        ),
        "{warnings:?}"
    );
    server.abort();
}
#[tokio::test]
async fn rejects_agent_writes_and_invalid_channel_before_side_effects() {
    let (client, state, server) = fixture().await;
    let agent = Keys::generate();
    let auth = buzz_sdk::nip_oa::compute_auth_tag(client.keys(), &agent.public_key(), "").unwrap();
    let agent_client = BuzzClient::new(
        client.relay_url().into(),
        agent,
        Some(buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap()),
        None,
    )
    .unwrap();
    for cmd in [
        create(vec![]),
        update(),
        WorkspaceCmd::Delete {
            slug: "scratch".into(),
        },
    ] {
        assert!(matches!(
            execute(cmd, &agent_client).await,
            Err(CliError::Auth(_))
        ));
    }
    for kind in ["dm", "system", "unknown"] {
        state.lock().unwrap().metadata[0]["tags"][1][1] = json!(kind);
        assert!(execute(create(vec![]), &client).await.is_err());
    }
    assert!(state.lock().unwrap().writes.is_empty());
    server.abort();
}

#[tokio::test]
async fn update_normalizes_lookup_but_preserves_channel_tag() {
    let (client, state, server) = fixture().await;
    execute(create(vec![]), &client).await.unwrap();
    {
        let mut state = state.lock().unwrap();
        let head = state.heads.pop().unwrap();
        let mut tags: Vec<_> = head
            .tags
            .iter()
            .filter(|t| t.as_slice()[0] != "buzz-channel")
            .cloned()
            .collect();
        tags.push(tag(&["buzz-channel", "00000000000000000000000000000000"]).unwrap());
        state
            .heads
            .push(client.sign_event(build("", tags).unwrap()).unwrap());
    }
    execute(update(), &client).await.unwrap();
    assert_eq!(
        value(state.lock().unwrap().heads.last().unwrap(), "buzz-channel"),
        Some("00000000000000000000000000000000")
    );
    server.abort();
}

#[tokio::test]
async fn content_only_competing_head_is_a_conflict() {
    let (client, state, server) = fixture().await;
    execute(create(vec![]), &client).await.unwrap();
    {
        let mut state = state.lock().unwrap();
        let head = state.heads.last().unwrap();
        let tags =
            update_tags(head, Some("Renamed"), None, &[], false, false, false, None).unwrap();
        let replacement = client
            .sign_event(
                build("concurrent content", tags)
                    .unwrap()
                    .custom_created_at(Timestamp::from(head.created_at.as_secs() + 2)),
            )
            .unwrap();
        state.replacement = Some(replacement);
    }
    assert!(matches!(
        execute(update(), &client).await,
        Err(CliError::Conflict(_))
    ));
    server.abort();
}

#[tokio::test]
async fn create_promotes_guest_gateway_to_posting_member() {
    let (client, state, server) = fixture().await;
    let gateway = Keys::generate().public_key();
    let now = Timestamp::now().as_secs();
    {
        let mut state = state.lock().unwrap();
        state.heads.push(
            buzz_sdk::gateway::Delegation::grant(gateway, now + 3600, now)
                .unwrap()
                .sign_with_keys(client.keys())
                .unwrap(),
        );
        let mut stale = state.rosters.clone();
        stale[0]["tags"]
            .as_array_mut()
            .unwrap()
            .push(json!(["p", gateway, "", "member"]));
        state.discovery_rosters = Some(stale);
        state.rosters[0]["tags"]
            .as_array_mut()
            .unwrap()
            .push(json!(["p", gateway, "", "guest"]));
    }
    execute(create(vec![]), &client).await.unwrap();
    execute(create(vec![]), &client).await.unwrap();
    assert_eq!(
        state
            .lock()
            .unwrap()
            .writes
            .iter()
            .filter(|event| event.kind.as_u16() == 9000)
            .count(),
        1
    );
    server.abort();
}

#[test]
fn name_slug_derivation_is_stable_and_readable() {
    for (name, expected) in [
        (
            "Payments Review".to_owned(),
            Some("payments-review".to_owned()),
        ),
        (
            "  PAYMENTS...!!!review  ".into(),
            Some("payments-review".into()),
        ),
        (
            "__--.Payments_review._-".into(),
            Some("payments-review".into()),
        ),
        ("a".repeat(65), Some("a".repeat(64))),
        (format!("{} review", "a".repeat(63)), Some("a".repeat(63))),
        ("日本語".into(), None),
        ("K".into(), None),
        ("___...---".into(), None),
        ("".into(), None),
    ] {
        let actual = derive_slug(&name).ok();
        assert_eq!(actual, expected, "{name}");
        assert_eq!(actual, derive_slug(&name).ok());
        if let Some(slug) = actual {
            assert_eq!(workspaces::directory_name(&slug), slug);
            assert!(!slug.starts_with('_'));
        }
    }
}

/// Ghost Kitchen Setup validates names and sources before it calls the CLI, from the
/// same fixture (`voltage/paseo-setup/test-workspaces.mjs`).
#[test]
fn naming_and_source_rules_match_the_shared_plugin_fixture() {
    let rules: Value = serde_json::from_str(include_str!(
        "../../../../../test-fixtures/paseo-workspace-rules.json"
    ))
    .unwrap();
    for case in rules["names"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        assert_eq!(
            derive_slug(name).ok().as_deref(),
            case["slug"].as_str(),
            "derived slug of {name:?}"
        );
    }
    for case in rules["slugs"].as_array().unwrap() {
        let slug = case["slug"].as_str().unwrap();
        assert_eq!(
            workspaces::directory_name(slug) == slug,
            case["literal"].as_bool().unwrap(),
            "literal slug {slug:?}"
        );
    }
    for case in rules["sources"].as_array().unwrap() {
        let source = case["source"].as_str().unwrap();
        assert_eq!(
            workspaces::validate_source(source).err().as_deref(),
            case["error"].as_str(),
            "source {source:?}"
        );
    }
}

#[tokio::test]
async fn name_only_create_preserves_name_reports_slug_and_refuses_collision() {
    let (client, state, server) = fixture().await;
    let named = || {
        let mut command = create(vec![]);
        if let WorkspaceCmd::Create { slug, name, .. } = &mut command {
            *slug = None;
            *name = Some("Payments Review".into());
        }
        command
    };
    let response = execute(named(), &client).await.unwrap();
    assert_eq!(response["slug"], "payments-review");
    assert_eq!(
        response["message"],
        "payments-review is the workspace directory; the hosted daemon shows the workspace name as its Paseo label"
    );
    {
        let state = state.lock().unwrap();
        let head = state.heads.last().unwrap();
        assert_eq!(value(head, "name"), Some("Payments Review"));
        assert_eq!(value(head, "d"), Some("payments-review"));
        assert!(value(head, "buzz-source").is_none());
    }
    let error = execute(named(), &client).await.unwrap_err();
    assert!(matches!(error, CliError::Conflict(_)));
    assert!(error.to_string().contains("payments-review"));
    assert_eq!(state.lock().unwrap().writes.len(), 1);
    let response = execute(create(vec![]), &client).await.unwrap();
    assert_eq!(response["slug"], "scratch");
    assert_eq!(
        value(state.lock().unwrap().heads.last().unwrap(), "name"),
        Some("Scratch")
    );
    server.abort();
}

#[test]
fn create_arguments_require_name_or_slug() {
    use clap::Parser;
    #[derive(Parser)]
    struct Args {
        #[command(subcommand)]
        command: WorkspaceCmd,
    }
    let channel = Uuid::nil().to_string();
    for flags in [
        vec!["--name", "Payments Review"],
        vec!["--slug", "payments"],
        vec!["--slug", "payments", "--name", "Payments Review"],
    ] {
        let mut args = vec!["workspace", "create", "--channel", &channel];
        args.extend(flags);
        assert!(Args::try_parse_from(args).is_ok());
    }
    assert!(Args::try_parse_from(["workspace", "create", "--channel", &channel]).is_err());
}

#[tokio::test]
async fn targeted_create_does_not_admit_another_live_gateway() {
    let (client, state, server) = fixture().await;
    let selected = Keys::generate().public_key();
    let other = Keys::generate().public_key();
    let now = Timestamp::now().as_secs();
    for key in [selected, other] {
        state.lock().unwrap().heads.push(
            buzz_sdk::gateway::Delegation::grant(key, now + 3600, now)
                .unwrap()
                .sign_with_keys(client.keys())
                .unwrap(),
        );
    }
    let mut command = create(vec![]);
    if let WorkspaceCmd::Create { gateway, .. } = &mut command {
        *gateway = Some(selected);
    }
    execute(command, &client).await.unwrap();
    let state = state.lock().unwrap();
    let writes: Vec<_> = state
        .writes
        .iter()
        .filter(|event| event.kind.as_u16() == 9000)
        .collect();
    assert_eq!(writes.len(), 1);
    assert_eq!(value(writes[0], "p"), Some(selected.to_hex().as_str()));
    assert_ne!(value(writes[0], "p"), Some(other.to_hex().as_str()));
    server.abort();
}

fn shared_workspace(client: &BuzzClient, state: &Arc<Mutex<Relay>>) -> Uuid {
    let mate = Keys::generate();
    let shared = Uuid::from_u128(7);
    let reader = client.keys().public_key();
    {
        let mut state = state.lock().unwrap();
        let tags: Vec<Tag> = serde_json::from_value(json!([
            ["d", shared.to_string()],
            ["t", "stream"],
            ["name", "engineering"]
        ]))
        .unwrap();
        let metadata = EventBuilder::new(nostr::Kind::Custom(39000), "")
            .tags(tags)
            .sign_with_keys(state.relay_keys.as_ref().unwrap())
            .unwrap();
        // The fixture's unsigned nil-channel metadata is not a relay event.
        state.metadata = vec![json!(metadata)];
        state
            .rosters
            .push(json!({"kind":39002,"tags":[["d",shared.to_string()],
            ["p",reader.to_hex(),"","guest"],["p",mate.public_key().to_hex(),"","member"]]}));
        let tags = vec![
            tag(&["d", "theirs"]).unwrap(),
            tag(&["buzz-paseo", "workspace"]).unwrap(),
            tag(&["buzz-channel", &shared.to_string()]).unwrap(),
            tag(&["name", "Not shown"]).unwrap(),
        ];
        let record = EventBuilder::new(nostr::Kind::Custom(30621), "")
            .tags(tags)
            .sign_with_keys(&mate)
            .unwrap();
        state.heads.push(record);
    }
    shared
}

#[tokio::test]
async fn shared_workers_require_explicit_posting_roles_for_both_parties() {
    let (client, state, server) = fixture().await;
    let shared = shared_workspace(&client, &state);
    let owner = client.keys().public_key();
    let worker = Keys::generate();
    let key = worker.public_key();
    let lookup = || {
        execute(
            WorkspaceCmd::Workers {
                owner,
                directory: format!("@{shared}"),
            },
            &client,
        )
    };
    {
        let mut relay = state.lock().unwrap();
        let auth = buzz_sdk::nip_oa::compute_auth_tag(client.keys(), &key, "").unwrap();
        relay.heads.push(
            EventBuilder::new(nostr::Kind::Custom(30177), "{}")
                .tag(Tag::parse(["d", &key.to_hex()]).unwrap())
                .sign_with_keys(client.keys())
                .unwrap(),
        );
        relay.heads.push(
            EventBuilder::new(nostr::Kind::Metadata, r#"{"name":"Casey"}"#)
                .tag(buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap())
                .sign_with_keys(&worker)
                .unwrap(),
        );
        relay.rosters[1]["tags"]
            .as_array_mut()
            .unwrap()
            .push(json!(["p", key.to_hex(), "", "member"]));
    }
    assert!(lookup().await.is_err(), "guest viewer");
    state.lock().unwrap().rosters[1]["tags"][1][3] = json!("member");
    let result = lookup().await.unwrap();
    assert_eq!(result["channel"], json!(shared));
    assert_eq!(result["agents"], json!([{"pubkey":key,"name":"Casey"}]));
    state.lock().unwrap().rosters[1]["tags"][3][3] = json!("guest");
    assert_eq!(lookup().await.unwrap()["agents"], json!([]));
    state.lock().unwrap().rosters[1]["tags"][3] = json!(["p", key.to_hex()]);
    assert!(lookup().await.is_err(), "missing worker role");
    state.lock().unwrap().rosters[1]["tags"]
        .as_array_mut()
        .unwrap()
        .pop();
    assert_eq!(lookup().await.unwrap()["agents"], json!([]));
    state.lock().unwrap().rosters[1]["tags"]
        .as_array_mut()
        .unwrap()
        .remove(1);
    assert!(lookup().await.is_err(), "revoked viewer");
    assert!(state.lock().unwrap().writes.is_empty());
    server.abort();
}

#[tokio::test]
async fn list_with_shared_adds_a_shared_array_and_plain_list_is_unchanged() {
    let (client, state, server) = fixture().await;
    let shared = shared_workspace(&client, &state);
    let list = |with_shared| WorkspaceCmd::List {
        owner: None,
        with_archived: false,
        with_shared,
    };
    assert_eq!(execute(list(false), &client).await.unwrap(), json!([]));
    assert_eq!(
        execute(list(true), &client).await.unwrap(),
        json!({"workspaces": [], "shared": [{
            "channel": shared, "name": "engineering",
            "directory": format!("@{shared}"), "can_post": false}]})
    );
    // A failed read fails the whole command.
    state.lock().unwrap().rosters.push(json!({"kind":39002}));
    assert!(execute(list(true), &client).await.is_err());
    server.abort();
}

#[tokio::test]
async fn viewer_role_requires_current_signed_membership_with_an_explicit_role() {
    let (client, state, server) = fixture().await;
    let owner = client.keys().public_key();
    let read = || {
        execute(
            WorkspaceCmd::ViewerRole {
                owner,
                channel: Uuid::nil(),
            },
            &client,
        )
    };
    assert_eq!(read().await.unwrap()["role"], "member");
    let other = Keys::generate().public_key();
    let role = execute(
        WorkspaceCmd::ViewerRole {
            owner: other,
            channel: Uuid::nil(),
        },
        &client,
    )
    .await
    .unwrap();
    assert!(role["role"].is_null());
    for tag in [
        json!(["p", owner.to_hex()]),
        json!(["p", owner.to_hex(), "", "bogus"]),
        json!(["p", other.to_hex(), "", "member"]),
    ] {
        state.lock().unwrap().rosters[0]["tags"][1] = tag;
        assert!(read().await.unwrap()["role"].is_null());
    }
    server.abort();
}
