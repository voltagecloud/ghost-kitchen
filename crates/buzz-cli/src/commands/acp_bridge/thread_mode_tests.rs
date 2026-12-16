//! Thread mode (`buzz acp-bridge --threads`, phase 2 of
//! `voltage/paseo-shared-channels.md`): a session is any thread of the
//! owner's workspace channels, a prompt is an ordinary reply, and the prompt
//! stays open only for the agents it mentions.

use super::*;

/// A kind 9 message at `at`: a thread root, or a reply in `root`.
fn said(author: &Keys, channel: Uuid, root: Option<&str>, text: &str, at: u64) -> Event {
    let thread = root.map(|root| {
        let root = EventId::from_hex(root).unwrap();
        ThreadRef {
            root_event_id: root,
            parent_event_id: root,
        }
    });
    buzz_sdk::build_message(channel, text, thread.as_ref(), &[], false, &[], &[])
        .unwrap()
        .custom_created_at(Timestamp::from(at))
        .sign_with_keys(author)
        .unwrap()
}

/// A profile; `agent_of` adds the NIP-OA marker that names an agent's owner.
fn profile(author: &Keys, name: &str, agent_of: Option<&Keys>) -> Event {
    let tags = agent_of.map(|owner| {
        vec![
            "auth".to_owned(),
            owner.public_key().to_hex(),
            String::new(),
            "0".repeat(128),
        ]
    });
    EventBuilder::new(Kind::Custom(0), json!({ "display_name": name }).to_string())
        .tags(tags.into_iter().map(|tag| Tag::parse(tag).unwrap()))
        .sign_with_keys(author)
        .unwrap()
}

/// The typing indicator an agent publishes every few seconds of a turn.
fn typing(author: &Keys, channel: Uuid, root: &str) -> Event {
    EventBuilder::new(Kind::Custom(20002), "")
        .tags([
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::parse(["e", root, "", "reply"]).unwrap(),
        ])
        .sign_with_keys(author)
        .unwrap()
}

fn mentions(event: &Event) -> Vec<String> {
    tag(event, "p")
        .iter()
        .map(|parts| parts[1].clone())
        .collect()
}

fn now() -> u64 {
    Timestamp::now().as_secs()
}

impl Client {
    /// The next frame the bridge writes.
    async fn frame(&mut self) -> Value {
        let line = tokio::time::timeout(WAIT, self.stdout.next_line())
            .await
            .expect("bridge wrote in time")
            .unwrap()
            .expect("bridge stdout open");
        serde_json::from_str(&line).unwrap()
    }

    /// The text of the next frame, which must be a message chunk.
    async fn chunk(&mut self) -> String {
        let frame = self.frame().await;
        frame["params"]["update"]["content"]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("expected a message chunk: {frame}"))
            .to_owned()
    }

    /// Assert the bridge writes nothing for `span`: the prompt is still open.
    async fn quiet(&mut self, span: Duration) {
        let frame = tokio::time::timeout(span, self.stdout.next_line()).await;
        assert!(frame.is_err(), "expected no frame yet, got {frame:?}");
    }
}

/// One developer joins a teammate's thread from Paseo: the thread is listed
/// and replays with every author labelled, a plain reply wakes no one, and a
/// prompt stays open exactly while the agents it mentions are answering.
#[tokio::test]
async fn thread_mode_joins_a_teammates_thread_and_waits_only_for_mentioned_agents() {
    let ids = Ids::new();
    let home = ids.home.path().to_owned();
    let (owner, brandon, loki, tyr) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let team = Uuid::new_v4();
    // The gateway signs; the owner is someone else, and no agent is driven.
    let scope = Scope {
        agent: None,
        channel: None,
        owner: owner.public_key(),
        ..ids.scope()
    };
    let timing = Timing {
        no_telemetry_grace: Duration::from_millis(200),
        mention_wait: Duration::from_millis(1500),
        ..Timing::default()
    };

    // Without a workspace there is no channel to list. The listing is
    // empty, and it never reads messages without a channel scope.
    let mut bare = start_scope(scope.clone(), timing);
    let (listed, _) = bare.client.request(1, "session/list", json!({})).await;
    assert_eq!(listed["result"]["sessions"], json!([]));
    let unscoped = |filter: &Value| filter["kinds"] == json!([9]);
    for filter in bare.relay.query_filters.lock().unwrap().iter() {
        let read_messages = match filter.as_array() {
            Some(filters) => filters.iter().any(unscoped),
            None => unscoped(filter),
        };
        assert!(!read_messages, "{filter}");
    }

    // A teammate's thread, with their agent and the owner writing from
    // another client. Nothing in it mentions the owner or an owned agent.
    let start = now() - 1000;
    let root = said(&brandon, team, None, "deploy is failing", start);
    let root_id = root.id.to_hex();
    let looking = said(&loki, team, Some(&root_id), "looking", start + 1);
    let members = [
        owner.public_key(),
        ids.signer.public_key(),
        brandon.public_key(),
        loki.public_key(),
        tyr.public_key(),
    ];
    let mut seed = vec![
        workspace(&owner, "team", team, 10),
        profile(&brandon, "Brandon", None),
        profile(&loki, "Loki", Some(&brandon)),
        profile(&tyr, "Tyr", Some(&brandon)),
        root,
        looking.clone(),
        said(&owner, team, Some(&root_id), "thanks", start + 2),
    ];
    seed.extend(channel(&ids.signer, team, &members));
    mkdirs(&home, &["workspaces/team"]);
    let cwd = format!("{}/workspaces/team", home.display());

    let mut h = start_scope(scope.clone(), timing);
    h.relay_tx.send(RelayInbound::Live).await.unwrap();
    h.add(seed.clone());

    // The thread is listed under its channel's workspace directory.
    let sessions = h.sessions(1).await;
    assert_eq!(
        sessions.get(&root_id),
        Some(&home.join("workspaces/team")),
        "{sessions:?}"
    );

    // It replays with each author labelled; the owner's own words are the
    // user's side of the conversation.
    let load = json!({"sessionId": root_id, "cwd": cwd, "mcpServers": []});
    let (loaded, notes) = h.client.request(2, "session/load", load).await;
    assert_eq!(loaded["result"], json!({}), "{loaded}");
    let replay: Vec<(&str, &str)> = notes
        .iter()
        .map(|note| {
            let update = &note["params"]["update"];
            (
                update["sessionUpdate"].as_str().unwrap(),
                update["content"]["text"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        replay,
        [
            ("agent_message_chunk", "\n\n[Brandon] deploy is failing\n\n"),
            ("agent_message_chunk", "\n\n[Loki (agent)] looking\n\n"),
            ("user_message_chunk", "thanks"),
        ]
    );
    // Each teammate's post names its signed event, which the speaker labels
    // of the Buzz threads plugin look up; the label text is only a fallback.
    let marked: Vec<&Value> = notes
        .iter()
        .map(|note| &note["params"]["update"]["messageId"])
        .collect();
    assert_eq!(
        marked[..2],
        [
            &json!(format!("buzz-event:{root_id}")),
            &json!(format!("buzz-event:{}", looking.id.to_hex())),
        ]
    );

    // A fixed, local-only inbox can be imported after every daemon restart.
    // Loading it needs no thread history and ordinary prompts cannot post.
    let (loaded, _) = h
        .client
        .request(
            31,
            "session/load",
            json!({ "sessionId": "buzz-inbox", "cwd": cwd, "mcpServers": [] }),
        )
        .await;
    assert_eq!(loaded["result"], json!({}));
    h.client
        .send(prompt(32, "buzz-inbox", "/sync Brandon mentioned you"))
        .await;
    let (done, notes) = h.client.response(32).await;
    assert_eq!(done["result"]["stopReason"], "end_turn");
    assert_eq!(texts(&notes), vec!["Brandon mentioned you"]);
    h.client
        .send(prompt(33, "buzz-inbox", "Please send this to Buzz"))
        .await;
    let (done, notes) = h.client.response(33).await;
    assert_eq!(done["result"]["stopReason"], "end_turn");
    assert!(texts(&notes)[0].contains("read-only"));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), h.submitted.recv())
            .await
            .is_err()
    );

    // Ordinary thread sessions preserve /sync as a normal channel reply.
    h.client
        .send(prompt(30, &root_id, "/sync with design tomorrow"))
        .await;
    let reply = recv(&mut h.submitted).await;
    assert_eq!(reply.content, "/sync with design tomorrow");
    let (done, _) = h.client.response(30).await;
    assert_eq!(done["result"]["stopReason"], "end_turn");

    // A literal /fresh in a healthy session signs a reply to the
    // existing root. Navigation can distinguish it from a new root.
    h.client.send(prompt(78, &root_id, "/fresh ideas")).await;
    let literal = recv(&mut h.submitted).await;
    assert_eq!(literal.content, "/fresh ideas");
    let (done, notes) = h.client.response(78).await;
    assert_eq!(done["result"]["stopReason"], "end_turn");
    let signed = format!(
        "buzz-thread:signed:{team}:{root_id}:{}",
        literal.id.to_hex()
    );
    assert!(notes.iter().any(|note| {
        let update = &note["params"]["update"];
        update["toolCallId"] == signed && update["title"] == "Buzz prompt signed"
    }));

    // The earlier /sync already linked this root. Require another
    // confirmation now, distinct from the prompt-specific turn-end link.
    let confirmed = format!("buzz-thread:{root_id}");
    assert!(notes.iter().any(|note| {
        let update = &note["params"]["update"];
        update["toolCallId"] == confirmed && update["title"] == "Buzz thread"
    }));

    // Similar prefixes are ordinary channel replies, not local commands.
    h.client
        .send(prompt(34, &root_id, "/syncing is broken"))
        .await;
    let reply = recv(&mut h.submitted).await;
    assert_eq!(reply.content, "/syncing is broken");
    let (done, _) = h.client.response(34).await;
    assert_eq!(done["result"]["stopReason"], "end_turn");

    // A plain reply mentions no one and ends at once: it is a message to
    // people, and no agent owes it an answer.
    h.client
        .send(prompt(3, &root_id, "I can look after lunch"))
        .await;
    let reply = recv(&mut h.submitted).await;
    assert_eq!(reply.content, "I can look after lunch");
    assert_eq!(tag(&reply, "e")[0][1], root_id);
    assert_eq!(mentions(&reply), Vec::<String>::new());
    let (done, notes) = h.client.response(3).await;
    assert_eq!(done["result"]["stopReason"], "end_turn");
    assert_eq!(texts(&notes), Vec::<String>::new());

    // A teammate's live message arrives labelled, outside any prompt.
    h.inject(said(&brandon, team, Some(&root_id), "ok", now()))
        .await;
    assert_eq!(h.client.chunk().await, "\n\n[Brandon] ok\n\n");

    // Mentioning an agent keeps the prompt open while that agent works.
    // Typing indicators outlast `mention_wait`, so a long turn is not cut.
    let loki_hex = loki.public_key().to_hex();
    let ask = format!("nostr:{loki_hex} can you check the logs?");
    h.client.send(prompt(4, &root_id, &ask)).await;
    let asked = recv(&mut h.submitted).await;
    assert_eq!(mentions(&asked), vec![loki_hex.clone()]);
    for _ in 0..3 {
        h.client.quiet(Duration::from_millis(700)).await;
        h.inject(typing(&loki, team, &root_id)).await;
    }
    // Neither a reply that predates the prompt nor another member's message
    // answers it.
    h.inject(said(&loki, team, Some(&root_id), "earlier", now() - 100))
        .await;
    assert_eq!(h.client.chunk().await, "\n\n[Loki (agent)] earlier\n\n");
    h.inject(said(&brandon, team, Some(&root_id), "any luck?", now()))
        .await;
    assert_eq!(h.client.chunk().await, "\n\n[Brandon] any luck?\n\n");
    h.client.quiet(Duration::from_millis(500)).await;
    // The mentioned agent's reply ends it.
    h.inject(said(&loki, team, Some(&root_id), "found it", now()))
        .await;
    assert_eq!(h.client.chunk().await, "\n\n[Loki (agent)] found it\n\n");
    let (done, _) = h.client.response(4).await;
    assert_eq!(done["result"]["stopReason"], "end_turn");

    // Only the awaited author's receipt for this prompt can end the wait.
    h.client.send(prompt(44, &root_id, &ask)).await;
    let current = recv(&mut h.submitted).await;
    let receipt = |author: &Keys, prompt: &Event| {
        let reply = thread_reply(
            author,
            team,
            &root_id,
            &prompt.id.to_hex(),
            "Startup failed",
        );
        EventBuilder::new(Kind::Custom(9), reply.content)
            .tags(reply.tags.iter().cloned())
            .tag(Tag::parse(["buzz-bind-abandoned", "1", &"a".repeat(64)]).unwrap())
            .sign_with_keys(author)
            .unwrap()
    };
    h.inject(thread_reply(&loki, team, &root_id, &current.id.to_hex(),
        "This thread has different agent settings. Continue its existing session or mention me in a new thread.")).await;
    h.inject(receipt(&loki, &asked)).await;
    h.inject(receipt(&tyr, &current)).await;
    h.client.quiet(Duration::from_millis(400)).await;
    h.inject(receipt(&loki, &current)).await;
    assert_eq!(
        h.client.chunk().await,
        "\n\n[Loki (agent)] Startup failed\n\n"
    );
    let (done, notes) = h.client.response(44).await;
    assert_eq!(done["result"]["stopReason"], "end_turn");
    assert!(texts(&notes).is_empty());

    // Mentioning a person does not wait: people answer in their own time.
    let brandon_hex = brandon.public_key().to_hex();
    h.client
        .send(prompt(5, &root_id, &format!("nostr:{brandon_hex} ping")))
        .await;
    assert_eq!(mentions(&recv(&mut h.submitted).await), vec![brandon_hex]);
    let (done, notes) = h.client.response(5).await;
    assert_eq!(done["result"]["stopReason"], "end_turn");
    assert_eq!(texts(&notes), Vec::<String>::new());

    // A mentioned agent that stays silent ends the prompt with a note after
    // `mention_wait`, and its late reply still arrives.
    let tyr_hex = tyr.public_key().to_hex();
    h.client
        .send(prompt(6, &root_id, &format!("nostr:{tyr_hex} review this")))
        .await;
    assert_eq!(mentions(&recv(&mut h.submitted).await), vec![tyr_hex]);
    let (done, notes) = h.client.response(6).await;
    assert_eq!(done["result"]["stopReason"], "end_turn");
    let shown = texts(&notes);
    assert!(
        shown.len() == 1 && shown[0].contains("No reply from Tyr (agent)"),
        "{shown:?}"
    );
    h.inject(said(&tyr, team, Some(&root_id), "sorry, late", now()))
        .await;
    assert_eq!(h.client.chunk().await, "\n\n[Tyr (agent)] sorry, late\n\n");

    // Cancel stops waiting. The message stays posted, and no cancel frame
    // goes to an agent the bridge does not drive.
    h.client
        .send(prompt(7, &root_id, &format!("nostr:{loki_hex} one more")))
        .await;
    recv(&mut h.submitted).await;
    h.client
        .send(
            json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": root_id}}),
        )
        .await;
    let (done, _) = h.client.response(7).await;
    assert_eq!(done["result"]["stopReason"], "cancelled");
    assert!(h.ephemeral.try_recv().is_err());

    // A new session in the workspace starts a thread there that mentions no
    // agent, and ends once posted.
    let (session, topic) = h.post_root(10, &cwd, "new topic").await;
    assert_eq!(channel_of(&topic), team);
    assert_eq!(mentions(&topic), Vec::<String>::new());
    assert_eq!(
        tag_value(&topic, "paseo-workspace").as_deref(),
        Some("team")
    );
    let (done, _) = h.client.response(11).await;
    assert_eq!(done["result"]["stopReason"], "end_turn");

    // A replaced daemon resumes that session from its saved handle.
    let mut replaced = start_scope(scope, timing);
    replaced.add(seed);
    replaced.add([topic]);
    let load = json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
    let (loaded, notes) = replaced.client.request(1, "session/load", load).await;
    assert_eq!(loaded["result"], json!({}), "{loaded}");
    assert_eq!(texts(&notes), vec!["new topic".to_owned()]);
    // The handle is searched for among the signer's messages in workspace
    // channels only, so its other posts cannot exhaust the bounded scan.
    let scans: Vec<Value> = replaced
        .relay
        .query_filters
        .lock()
        .unwrap()
        .iter()
        .filter(|filter| filter["kinds"] == json!([9]) && filter.get("authors").is_some())
        .cloned()
        .collect();
    assert!(!scans.is_empty());
    for scan in scans {
        assert_eq!(scan["#h"], json!([team.to_string()]), "{scan}");
    }
}

/// A relay `/query` endpoint for the production mention preflight: the
/// channel roster lists `members`, each with a profile name.
async fn preflight_relay(members: Vec<(PublicKey, &'static str)>) -> String {
    use axum::{routing::post, Json, Router};
    let app = Router::new().route(
        "/query",
        post(move |Json(filter): Json<Value>| {
            let members = members.clone();
            async move {
                let rows: Vec<Value> = if filter[0]["kinds"] == json!([39002]) {
                    let tags: Vec<_> = members
                        .iter()
                        .map(|(key, _)| json!(["p", key.to_hex()]))
                        .collect();
                    vec![json!({ "tags": tags })]
                } else {
                    members
                        .iter()
                        .map(|(key, name)| {
                            json!({
                                "pubkey": key.to_hex(),
                                "content": json!({ "display_name": name }).to_string(),
                            })
                        })
                        .collect()
                };
                Json(rows)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

/// The mention contract on the production send path: in thread mode a name
/// must match exactly one channel member, or nothing is signed. A prompt
/// never fans out to everyone who shares a name. Agent mode keeps naming
/// its agent explicitly, which leaves other names as plain text.
#[tokio::test]
async fn thread_mode_prompts_mention_only_uniquely_named_members() {
    use crate::commands::acp_bridge::ClientRelay;
    let signer = Keys::generate();
    let (sam, other_sam, loki) = (
        Keys::generate().public_key(),
        Keys::generate().public_key(),
        Keys::generate().public_key(),
    );
    let url = preflight_relay(vec![
        (signer.public_key(), "Taylor"),
        (sam, "Sam"),
        (other_sam, "Sam"),
        (loki, "Loki"),
    ])
    .await;
    let relay = |agent: Option<PublicKey>| ClientRelay {
        client: crate::client::BuzzClient::new(url.clone(), signer.clone(), None, None).unwrap(),
        identity: tokio::sync::OnceCell::new(),
        channels: tokio::sync::watch::channel(Default::default()).0,
        scope: Scope {
            signer: signer.clone(),
            owner: signer.public_key(),
            agent,
            channel: None,
            home: std::path::PathBuf::from("/nonexistent"),
            paseo_code: std::path::PathBuf::from("/nonexistent/paseo-code"),
        },
    };
    let channel = Uuid::new_v4();
    for (agent, text, want) in [
        (None, "status update", Ok(vec![])),
        (None, "@Loki please check", Ok(vec![loki])),
        (None, "@Sam please check", Err("ambiguous")),
        (None, "@Nobody please check", Err("does not match")),
        (Some(loki), "@Sam is on it", Ok(vec![loki])),
    ] {
        let prepared = relay(agent)
            .prepare_prompt(channel, text.to_owned(), None)
            .await;
        let got = prepared
            .as_ref()
            .map(|event| {
                mentions(event)
                    .iter()
                    .map(|hex| PublicKey::from_hex(hex).unwrap())
                    .collect::<Vec<_>>()
            })
            .map_err(ToString::to_string);
        match (got, want) {
            (Ok(got), Ok(want)) => assert_eq!(got, want, "{text}"),
            (Err(error), Err(want)) => assert!(error.contains(want), "{text}: {error}"),
            (got, want) => panic!("{text}: got {got:?}, want {want:?}"),
        }
    }
}

/// Two gateway-signed clients share a thread; a cold peer label is consistent on reload.
#[tokio::test]
async fn two_gateways_compare_cold_live_and_reload_attribution() {
    let ada = Ids::new();
    let ben = Ids::new();
    let ada_owner = Keys::generate();
    let ben_owner = Keys::generate();
    let team = Uuid::new_v4();
    let root = said(&ada.signer, team, None, "shared investigation", now() - 10);
    let root_id = root.id.to_hex();
    let members = [
        ada_owner.public_key(),
        ben_owner.public_key(),
        ada.signer.public_key(),
        ben.signer.public_key(),
    ];
    let mut seed = vec![
        workspace(&ada_owner, "team", team, 10),
        workspace(&ben_owner, "team", team, 10),
        profile(&ada.signer, "Ada (Paseo)", None),
        profile(&ben.signer, "Ben (Paseo)", None),
        root,
    ];
    seed.extend(channel(&ada.signer, team, &members));
    // Each fixture relay advertises its client signer as its relay identity.
    seed.extend(channel(&ben.signer, team, &members));
    let ada_scope = Scope {
        agent: None,
        channel: None,
        owner: ada_owner.public_key(),
        ..ada.scope()
    };
    let ben_scope = Scope {
        agent: None,
        channel: None,
        owner: ben_owner.public_key(),
        ..ben.scope()
    };
    mkdirs(ada.home.path(), &["workspaces/team"]);
    mkdirs(ben.home.path(), &["workspaces/team"]);
    let ada_cwd = format!("{}/workspaces/team", ada.home.path().display());
    let ben_cwd = format!("{}/workspaces/team", ben.home.path().display());
    let mut a = start_scope(ada_scope.clone(), Timing::default());
    let mut b = start_scope(ben_scope, Timing::default());
    a.add(seed.clone());
    b.add(seed.clone());
    a.relay_tx.send(RelayInbound::Live).await.unwrap();
    b.relay_tx.send(RelayInbound::Live).await.unwrap();
    let (loaded, _) = a
        .client
        .request(
            1,
            "session/load",
            json!({"sessionId":root_id,"cwd":ada_cwd,"mcpServers":[]}),
        )
        .await;
    assert_eq!(loaded["result"], json!({}), "{loaded}");
    let (loaded, _) = b
        .client
        .request(
            1,
            "session/load",
            json!({"sessionId":root_id,"cwd":ben_cwd,"mcpServers":[]}),
        )
        .await;
    assert_eq!(loaded["result"], json!({}), "{loaded}");
    b.client
        .send(prompt(2, &root_id, "check the retry path"))
        .await;
    let hint = recv(&mut b.submitted).await;
    assert_eq!(hint.pubkey, ben.signer.public_key());
    let held = a.query_gate.clone().acquire_many_owned(4).await.unwrap();
    a.inject(hint.clone()).await;
    a.inject(said(
        &ada_owner,
        team,
        Some(&root_id),
        "owner follows",
        now(),
    ))
    .await;
    a.client.quiet(Duration::from_millis(50)).await;
    // Client requests remain responsive while only presentation is waiting.
    let (created, notes) = a
        .client
        .request(7, "session/new", json!({"cwd":ada_cwd,"mcpServers":[]}))
        .await;
    assert!(created["result"]["sessionId"].is_string());
    assert!(texts(&notes).is_empty());
    drop(held);
    let live = a.client.frame().await;
    let update = &live["params"]["update"];
    assert_eq!(
        update["content"]["text"],
        "\n\n[Ben (Paseo)] check the retry path\n\n"
    );
    assert_eq!(
        update["messageId"],
        json!(format!("buzz-event:{}", hint.id.to_hex()))
    );
    assert_eq!(
        a.client.chunk().await,
        "\n\n[you, from another client] owner follows\n\n"
    );
    // An unavailable profile falls back to the real signing key.
    let unknown = Keys::generate();
    a.inject(said(&unknown, team, Some(&root_id), "no profile", now()))
        .await;
    assert_eq!(
        a.client.chunk().await,
        format!(
            "\n\n[{}…] no profile\n\n",
            &unknown.public_key().to_hex()[..8]
        )
    );
    let mut reloaded = start_scope(ada_scope, Timing::default());
    seed.push(hint);
    reloaded.add(seed);
    let (_, notes) = reloaded
        .client
        .request(
            1,
            "session/load",
            json!({"sessionId":root_id,"cwd":ada_cwd,"mcpServers":[]}),
        )
        .await;
    // Reload names the same event as the live post, so a speaker row keeps its identity.
    let replayed = notes
        .iter()
        .map(|note| &note["params"]["update"])
        .find(|update| {
            update["content"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("[Ben (Paseo)] check the retry path"))
        })
        .unwrap_or_else(|| panic!("{notes:?}"));
    assert_eq!(replayed["messageId"], update["messageId"]);
}

#[tokio::test]
async fn thread_mode_eof_drains_pending_peer_lookup_without_waiting_for_it() {
    let ids = Ids::new();
    let owner = Keys::generate();
    let peer = Keys::generate();
    let team = Uuid::new_v4();
    let root = said(&ids.signer, team, None, "shutdown journey", now() - 10);
    let root_id = root.id.to_hex();
    let scope = Scope {
        agent: None,
        channel: None,
        owner: owner.public_key(),
        ..ids.scope()
    };
    mkdirs(ids.home.path(), &["workspaces/team"]);
    let cwd = format!("{}/workspaces/team", ids.home.path().display());
    let mut h = start_scope(scope, Timing::default());
    h.add([workspace(&owner, "team", team, 10), root]);
    h.add(channel(
        &ids.signer,
        team,
        &[
            owner.public_key(),
            ids.signer.public_key(),
            peer.public_key(),
        ],
    ));
    h.relay_tx.send(RelayInbound::Live).await.unwrap();
    let (loaded, _) = h
        .client
        .request(
            1,
            "session/load",
            json!({"sessionId":root_id,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    assert_eq!(loaded["result"], json!({}), "{loaded}");
    let held = h.query_gate.clone().acquire_many_owned(4).await.unwrap();
    let prior = h.relay.query_count.load(Ordering::SeqCst);
    let reply = EventBuilder::new(Kind::Custom(40002), "pending at eof")
        .tags([
            Tag::parse(["h", &team.to_string()]).unwrap(),
            Tag::parse(["e", &root_id, "", "reply"]).unwrap(),
        ])
        .sign_with_keys(&peer)
        .unwrap();
    h.inject(reply).await;
    tokio::time::timeout(WAIT, async {
        while h.relay.query_count.load(Ordering::SeqCst) == prior {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    h.client.stdin.shutdown().await.unwrap();
    let text = tokio::time::timeout(Duration::from_secs(1), h.client.chunk())
        .await
        .unwrap();
    assert_eq!(
        text,
        format!(
            "\n\n[{}…] pending at eof\n\n",
            &peer.public_key().to_hex()[..8]
        )
    );
    assert!(tokio::time::timeout(WAIT, h.client.stdout.next_line())
        .await
        .unwrap()
        .unwrap()
        .is_none());
    assert!(tokio::time::timeout(WAIT, &mut h.bridge)
        .await
        .unwrap()
        .unwrap()
        .is_ok());
    drop(held);
}

/// Paseo buffers adjacent user chunks until their message IDs differ. Durable
/// owner and gateway posts must remain separate when a thread is loaded again.
#[tokio::test]
async fn thread_reload_keeps_consecutive_own_messages_distinct() {
    let ids = Ids::new();
    let owner = Keys::generate();
    let scope = Scope {
        agent: None,
        channel: None,
        owner: owner.public_key(),
        ..ids.scope()
    };
    let root = said(&owner, ids.channel, None, "first message", 100);
    let root_id = root.id.to_hex();
    let second = said(
        &ids.signer,
        ids.channel,
        Some(&root_id),
        "second message",
        101,
    );
    let third = said(&owner, ids.channel, Some(&root_id), "third message", 102);
    let expected = vec![
        (root.id.to_hex(), root.content.clone()),
        (second.id.to_hex(), second.content.clone()),
        (third.id.to_hex(), third.content.clone()),
    ];
    let mut h = start_scope(scope, Timing::default());
    let mut seed = vec![third, root, second];
    seed.extend(channel(
        &ids.signer,
        ids.channel,
        &[owner.public_key(), ids.signer.public_key()],
    ));
    h.history.lock().unwrap().0 = seed;
    h.relay_tx.send(RelayInbound::Live).await.unwrap();
    for request in [1, 2] {
        let (response, notes) = h
            .client
            .request(request, "session/load", json!({"sessionId": root_id}))
            .await;
        assert!(response.get("result").is_some(), "{response}");
        let actual: Vec<_> = notes
            .iter()
            .filter_map(|note| note.pointer("/params/update"))
            .filter(|update| update["sessionUpdate"] == "user_message_chunk")
            .map(|update| {
                (
                    update["messageId"].as_str().unwrap_or_default().to_owned(),
                    update["content"]["text"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        assert_eq!(
            actual, expected,
            "reload must retain ordered message identities"
        );
    }
}
