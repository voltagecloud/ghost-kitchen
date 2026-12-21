//! The structured thread view through the production bridge loop: a
//! `buzz-threads` session that asks for `_buzz/thread_item` notifications
//! gets verified items, and the owner's own agents' tool calls only in the
//! session of the thread their turn answers.

use buzz_sdk::ThreadRef;
use nostr::Timestamp;

use super::*;

fn now() -> u64 {
    Timestamp::now().as_secs()
}

/// A kind 9 message: a root, or a reply in `root`; `owner` attests an agent.
fn post(
    author: &Keys,
    channel: Uuid,
    root: Option<&Event>,
    text: &str,
    at: u64,
    owner: Option<&Keys>,
) -> Event {
    let thread = root.map(|root| ThreadRef {
        root_event_id: root.id,
        parent_event_id: root.id,
    });
    let mut builder = buzz_sdk::build_message(channel, text, thread.as_ref(), &[], false, &[], &[])
        .unwrap()
        .custom_created_at(Timestamp::from(at));
    if let Some(owner) = owner {
        let auth = buzz_sdk::nip_oa::compute_auth_tag(owner, &author.public_key(), "").unwrap();
        builder = builder.tags([buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap()]);
    }
    builder.sign_with_keys(author).unwrap()
}

fn profile(author: &Keys, name: &str, owner: Option<&Keys>) -> Event {
    let mut builder =
        EventBuilder::new(Kind::Custom(0), json!({ "display_name": name }).to_string());
    if let Some(owner) = owner {
        let auth = buzz_sdk::nip_oa::compute_auth_tag(owner, &author.public_key(), "").unwrap();
        builder = builder.tags([buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap()]);
    }
    builder.sign_with_keys(author).unwrap()
}

fn items(notes: &[Value]) -> Vec<Value> {
    notes
        .iter()
        .filter(|note| note["method"] == "_buzz/thread_item")
        .map(|note| note["params"]["item"].clone())
        .collect()
}

/// Guard "Bridge route check": a frame of one of the owner's agents shows
/// its tool call only in the structured session whose channel and root its
/// turn answers. A frame whose inner channel is another channel, a turn
/// bound to another thread, and a teammate's agent's frame show nothing.
/// Without the structured flag, the same thread keeps `[Name] text` chunks.
#[tokio::test]
async fn own_agents_tool_calls_show_only_on_their_thread() {
    let ids = Ids::new();
    let home = ids.home.path().to_owned();
    let (owner, brandon, atlas, loki) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let team = Uuid::new_v4();
    let scope = Scope {
        agent: None,
        channel: None,
        owner: owner.public_key(),
        ..ids.scope()
    };
    let start = now() - 100;
    let root = post(&brandon, team, None, "deploy is failing", start, None);
    let other = post(&brandon, team, None, "another thread", start, None);
    let reply = post(
        &atlas,
        team,
        Some(&root),
        "**looking**",
        start + 1,
        Some(&owner),
    );
    let elsewhere = post(
        &atlas,
        team,
        Some(&other),
        "here too",
        start + 1,
        Some(&owner),
    );
    let members = [
        owner.public_key(),
        ids.signer.public_key(),
        brandon.public_key(),
        atlas.public_key(),
        loki.public_key(),
    ];
    let mut seed = vec![
        workspace(&owner, "team", team, 10),
        profile(&brandon, "Brandon", None),
        profile(&atlas, "Atlas", Some(&owner)),
        profile(&loki, "Loki", Some(&brandon)),
        root.clone(),
        other.clone(),
        reply.clone(),
        elsewhere.clone(),
    ];
    seed.extend(channel(&ids.signer, team, &members));
    mkdirs(&home, &["workspaces/team"]);
    let cwd = format!("{}/workspaces/team", home.display());
    let mut h = start_scope(scope, Timing::default());
    h.relay_tx.send(RelayInbound::Live).await.unwrap();
    h.add(seed);

    let structured = json!({"buzz": {"threadItems": true}});
    let load = |id: &Event| json!({"sessionId": id.id.to_hex(), "cwd": cwd, "mcpServers": [], "_meta": structured});
    let (loaded, notes) = h.client.request(1, "session/load", load(&root)).await;
    assert_eq!(loaded["result"], json!({}), "{loaded}");
    let replayed = items(&notes);
    let shown: Vec<_> = replayed
        .iter()
        .map(|item| {
            (
                item["type"].clone(),
                item["role"].clone(),
                item["name"].clone(),
                item["colorKey"].clone(),
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            (
                json!("message"),
                json!("person"),
                json!("Brandon"),
                json!(brandon.public_key().to_hex())
            ),
            (
                json!("message"),
                json!("agent"),
                json!("Atlas"),
                json!(owner.public_key().to_hex())
            ),
        ],
        "{notes:?}"
    );
    assert!(
        !notes
            .iter()
            .any(|note| note["params"]["update"]["sessionUpdate"] == "agent_message_chunk"),
        "a structured session gets no text chunks: {notes:?}"
    );
    let (loaded, _) = h.client.request(2, "session/load", load(&other)).await;
    assert_eq!(loaded["result"], json!({}), "{loaded}");

    let frame = |author: &Keys, observed: Value| {
        telemetry_from(
            author,
            &author.public_key(),
            &ids.signer.public_key(),
            &observed,
        )
    };
    let started = |turn: &str, by: &Event| {
        observer(
            "turn_started",
            Some(team),
            Some(turn),
            json!({"triggeringEventIds": [by.id.to_hex()]}),
        )
    };
    let tool = |turn: &str, channel: Uuid, call: &str| {
        observer(
            "acp_read",
            Some(channel),
            Some(turn),
            acp_update(
                json!({"sessionUpdate": "tool_call", "toolCallId": call, "title": call, "status": "in_progress"}),
            ),
        )
    };
    // Atlas answers the first thread in turn t1 and the other thread in t2.
    h.inject(frame(&atlas, started("t1", &root))).await;
    h.inject(frame(&atlas, started("t2", &other))).await;
    // Dropped: t1's call with another inner channel, and a teammate's agent.
    h.inject(frame(&atlas, tool("t1", Uuid::new_v4(), "wrong-channel")))
        .await;
    h.inject(frame(&loki, started("t3", &root))).await;
    h.inject(frame(&loki, tool("t3", team, "teammate"))).await;
    // Shown once each, in its own session only.
    h.inject(frame(&atlas, tool("t2", team, "other-thread")))
        .await;
    h.inject(frame(&atlas, tool("t1", team, "run-tests"))).await;
    let mut seen = Vec::new();
    while seen.len() < 2 {
        let note = h.client.next().await;
        assert_eq!(note["method"], "_buzz/thread_item", "{note}");
        let item = &note["params"]["item"];
        seen.push((
            note["params"]["sessionId"].clone(),
            item["callId"].clone(),
            item["root"].clone(),
            item["burst"].clone(),
        ));
    }
    assert_eq!(
        seen,
        [
            (
                json!(other.id.to_hex()),
                json!("other-thread"),
                json!(other.id.to_hex()),
                json!(true)
            ),
            (
                json!(root.id.to_hex()),
                json!("run-tests"),
                json!(root.id.to_hex()),
                json!(true)
            ),
        ]
    );
    // An update of the same call merges into it, with no new name chip.
    h.inject(frame(&atlas, observer("acp_read", Some(team), Some("t1"), acp_update(json!({"sessionUpdate": "tool_call_update", "toolCallId": "run-tests", "status": "completed"}))))).await;
    let note = h.client.next().await;
    let item = &note["params"]["item"];
    assert_eq!(
        (
            item["title"].clone(),
            item["status"].clone(),
            item["burst"].clone()
        ),
        (json!("run-tests"), json!("completed"), json!(false)),
        "{note}"
    );

    // A live post in the thread arrives as an item too.
    h.inject(post(&brandon, team, Some(&root), "thanks", now(), None))
        .await;
    let note = h.client.next().await;
    assert_eq!(
        (
            note["method"].clone(),
            note["params"]["item"]["body"].clone()
        ),
        (json!("_buzz/thread_item"), json!("thanks")),
        "{note}"
    );
}

/// A host without the plugin never sets the flag: the same thread replays
/// as `[Name] text` chunks, and no item is sent.
#[tokio::test]
async fn sessions_without_the_flag_keep_text_chunks() {
    let ids = Ids::new();
    let home = ids.home.path().to_owned();
    let (owner, brandon) = (Keys::generate(), Keys::generate());
    let team = Uuid::new_v4();
    let scope = Scope {
        agent: None,
        channel: None,
        owner: owner.public_key(),
        ..ids.scope()
    };
    let root = post(&brandon, team, None, "deploy is failing", now() - 10, None);
    let mut seed = vec![
        workspace(&owner, "team", team, 10),
        profile(&brandon, "Brandon", None),
        root.clone(),
    ];
    seed.extend(channel(
        &ids.signer,
        team,
        &[
            owner.public_key(),
            ids.signer.public_key(),
            brandon.public_key(),
        ],
    ));
    mkdirs(&home, &["workspaces/team"]);
    let cwd = format!("{}/workspaces/team", home.display());
    let mut h = start_scope(scope, Timing::default());
    h.relay_tx.send(RelayInbound::Live).await.unwrap();
    h.add(seed);
    let load = json!({"sessionId": root.id.to_hex(), "cwd": cwd, "mcpServers": []});
    let (loaded, notes) = h.client.request(1, "session/load", load).await;
    assert_eq!(loaded["result"], json!({}), "{loaded}");
    assert!(items(&notes).is_empty(), "{notes:?}");
    let texts: Vec<_> = notes
        .iter()
        .filter_map(|note| note["params"]["update"]["content"]["text"].as_str())
        .collect();
    assert_eq!(texts, ["\n\n[Brandon] deploy is failing\n\n"]);
    h.inject(post(&brandon, team, Some(&root), "thanks", now(), None))
        .await;
    let note = h.client.next().await;
    assert_eq!(
        note["params"]["update"]["content"]["text"], "\n\n[Brandon] thanks\n\n",
        "{note}"
    );
}

/// A chat opened from the assistant's handoff remains a conversation with the
/// one worker. The relay, including posts made while disconnected, decides.
#[tokio::test]
async fn follow_up_in_imported_worker_chat_uses_only_the_original_owned_worker() {
    let ids = Ids::new();
    let home = ids.home.path().to_owned();
    let (owner, worker, teammate) = (Keys::generate(), Keys::generate(), Keys::generate());
    let team = Uuid::new_v4();
    let scope = Scope {
        agent: None,
        channel: None,
        owner: owner.public_key(),
        ..ids.scope()
    };
    let start = now() - 100;
    let worker_hex = worker.public_key().to_hex();
    let root = buzz_sdk::build_message(team, "ask Atlas", None, &[&worker_hex], false, &[], &[])
        .unwrap()
        .custom_created_at(Timestamp::from(start))
        .sign_with_keys(&ids.signer)
        .unwrap();
    let reply = post(&worker, team, Some(&root), "ready", start + 1, Some(&owner));
    let members = [
        owner.public_key(),
        ids.signer.public_key(),
        worker.public_key(),
        teammate.public_key(),
    ];
    let mut h = start_scope(
        scope,
        Timing {
            no_telemetry_grace: Duration::from_millis(40),
            ..Timing::default()
        },
    );
    h.relay_tx.send(RelayInbound::Live).await.unwrap();
    h.add(channel(&ids.signer, team, &members));
    h.add([
        workspace(&owner, "business", team, 10),
        root.clone(),
        EventBuilder::new(Kind::Custom(9), "working")
            .tags(reply.tags.iter().cloned())
            .tag(nostr::Tag::parse(["buzz-progress", "1", "working", ""]).unwrap())
            .custom_created_at(Timestamp::from(start + 1))
            .sign_with_keys(&worker)
            .unwrap(),
        profile(&worker, "Atlas", Some(&owner)),
        profile(&teammate, "Sam", None),
    ]);
    mkdirs(&home, &["workspaces/business"]);
    let id = root.id.to_hex();
    let (loaded, _) = h
        .client
        .request(
            1,
            "session/load",
            json!({"sessionId":id,"cwd":home.join("workspaces/business"),"mcpServers":[]}),
        )
        .await;
    assert_eq!(loaded["result"], json!({}), "{loaded}");
    // A signed progress report alone does not establish a conversation.
    h.client.send(prompt(5, &id, "any update?")).await;
    let sent = recv(&mut h.submitted).await;
    assert!(tag(&sent, "p").is_empty());
    h.client.response(5).await;
    h.add([reply]);

    h.client
        .send(prompt(
            2,
            &id,
            "What plugins do you see you have access to?",
        ))
        .await;
    let sent = recv(&mut h.submitted).await;
    sent.verify().unwrap();
    assert_eq!(tag(&sent, "p")[0][1], worker_hex);
    assert_eq!(tag(&sent, "e")[0][1], id);
    assert_eq!(sent.content, "What plugins do you see you have access to?");
    h.inject(post(
        &worker,
        team,
        Some(&root),
        "my tools",
        now(),
        Some(&owner),
    ))
    .await;
    let (done, notes) = h.client.response(2).await;
    assert_eq!(done["result"]["stopReason"], "end_turn");
    assert!(texts(&notes).iter().any(|text| text.contains("my tools")));

    // Explicit recipients win even if the original agent is the only responder.
    let other = teammate.public_key().to_hex();
    h.client
        .send(prompt(3, &id, &format!("nostr:{other} thoughts?")))
        .await;
    let sent = recv(&mut h.submitted).await;
    assert_eq!(tag(&sent, "p").len(), 1);
    assert_eq!(tag(&sent, "p")[0][1], other);
    h.client.response(3).await;

    // The live subscription also accepts V2. A V2 reply made while the
    // bridge was disconnected must prevent an implicit mention on reload.
    let joining = post(&teammate, team, Some(&root), "joining", now(), None);
    h.add([EventBuilder::new(Kind::Custom(40002), joining.content)
        .tags(joining.tags.to_vec())
        .sign_with_keys(&teammate)
        .unwrap()]);
    h.client.send(prompt(4, &id, "thanks")).await;
    let sent = recv(&mut h.submitted).await;
    assert!(tag(&sent, "p").is_empty());
    let (_, notes) = h.client.response(4).await;
    assert!(texts(&notes)[0].contains("@mention"));
}
