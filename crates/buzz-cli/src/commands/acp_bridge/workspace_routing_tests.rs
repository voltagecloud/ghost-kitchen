//! Workspace routing (`PLANS/PASEO_WORKSPACES_DESIGN.md`, section 4.5): a
//! session's working directory selects its workspace, the workspace selects
//! the channel, `/fresh` routes again, and `session/list` places roots from
//! relay state alone, so a restarted bridge reports the same directories.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use nostr::Timestamp;

use super::super::bridge::MAX_SESSIONS;
use super::*;

const BUZZ: &str = "https://github.com/voltagecloud/ghost-kitchen";

fn signed(author: &Keys, kind: u16, tags: Vec<Vec<String>>, at: u64) -> Event {
    EventBuilder::new(Kind::Custom(kind), "")
        .tags(tags.into_iter().map(|tag| Tag::parse(tag).unwrap()))
        // The fake relay signs rosters with the bridge signer, which a
        // roster also lists as the gateway.
        .allow_self_tagging()
        .custom_created_at(Timestamp::from(at))
        .sign_with_keys(author)
        .unwrap()
}

/// An owner project; `marked` adds the Paseo workspace marker.
fn project(
    owner: &Keys,
    slug: &str,
    channel: Uuid,
    sources: &[&str],
    at: u64,
    marked: bool,
) -> Event {
    let mut tags = vec![
        vec!["d".to_owned(), slug.to_owned()],
        vec!["buzz-channel".to_owned(), channel.to_string()],
    ];
    if marked {
        tags.push(vec!["buzz-paseo".to_owned(), "workspace".to_owned()]);
    }
    for source in sources {
        tags.push(vec!["buzz-source".to_owned(), (*source).to_owned()]);
    }
    signed(owner, 30621, tags, at)
}

fn workspace(owner: &Keys, slug: &str, channel: Uuid, at: u64) -> Event {
    project(owner, slug, channel, &[BUZZ], at, true)
}

/// Stream channel metadata, signed by the relay. The fake relay's identity
/// is the bridge signer (`FakeRelay::relay_identity`).
fn metadata(relay: &Keys, channel: Uuid) -> Event {
    let tags = vec![
        vec!["d".to_owned(), channel.to_string()],
        vec!["t".to_owned(), "stream".to_owned()],
    ];
    signed(relay, 39000, tags, 1)
}

/// A channel roster of posting members, signed by `signer`.
fn roster(signer: &Keys, channel: Uuid, members: &[PublicKey]) -> Event {
    let mut tags = vec![vec!["d".to_owned(), channel.to_string()]];
    for member in members {
        tags.push(vec![
            "p".into(),
            member.to_hex(),
            String::new(),
            "member".into(),
        ]);
    }
    signed(signer, 39002, tags, 1)
}

/// A stream channel whose relay-signed roster lists `members`.
fn channel(relay: &Keys, channel: Uuid, members: &[PublicKey]) -> [Event; 2] {
    [metadata(relay, channel), roster(relay, channel, members)]
}

fn channel_of(event: &Event) -> Uuid {
    Uuid::parse_str(&tag(event, "h")[0][1]).unwrap()
}

fn tag_value(event: &Event, name: &str) -> Option<String> {
    tag(event, name).first().map(|parts| parts[1].clone())
}

fn link(channel: Uuid, root: &Event) -> String {
    format!("buzz://message?channel={channel}&id={}", root.id.to_hex())
}

fn mkdirs(home: &Path, dirs: &[&str]) {
    for dir in dirs {
        std::fs::create_dir_all(home.join(dir)).unwrap();
    }
}

fn error_of(frame: &Value) -> String {
    frame["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("expected an error: {frame}"))
        .to_owned()
}

impl Harness {
    fn add(&self, events: impl IntoIterator<Item = Event>) {
        self.history.lock().unwrap().0.extend(events);
    }

    fn remove_project(&self, slug: &str) {
        self.history
            .lock()
            .unwrap()
            .0
            .retain(|event| event.kind.as_u16() != 30621 || tag(event, "d")[0][1] != slug);
    }

    async fn new_session(&mut self, id: u64, cwd: &str) -> Value {
        self.client
            .request(id, "session/new", json!({"cwd": cwd, "mcpServers": []}))
            .await
            .0
    }

    /// Session creation is inert; routing errors belong to the first prompt.
    async fn refused_prompt(&mut self, id: u64, cwd: &str) -> Value {
        let created = self.new_session(id, cwd).await;
        let session = created["result"]["sessionId"].as_str().unwrap();
        assert!(
            self.submitted.try_recv().is_err(),
            "session/new published a message"
        );
        self.client
            .request(
                id,
                "session/prompt",
                json!({
                    "sessionId": session, "prompt": [{"type": "text", "text": "hello"}]
                }),
            )
            .await
            .0
    }

    /// Create a session in `cwd` and return the thread root its first
    /// prompt posts.
    async fn post_root(&mut self, id: u64, cwd: &str, text: &str) -> (String, Event) {
        let created = self.new_session(id, cwd).await;
        let session = created["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("{cwd}: {created}"))
            .to_owned();
        self.client.send(prompt(id + 1, &session, text)).await;
        let root = recv(&mut self.submitted).await;
        assert!(tag(&root, "e").is_empty(), "the first prompt posts a root");
        (session, root)
    }

    async fn sessions(&mut self, id: u64) -> HashMap<String, PathBuf> {
        let (listed, _) = self.client.request(id, "session/list", json!({})).await;
        listed["result"]["sessions"]
            .as_array()
            .unwrap_or_else(|| panic!("{listed}"))
            .iter()
            .map(|session| {
                (
                    session["sessionId"].as_str().unwrap().to_owned(),
                    PathBuf::from(session["cwd"].as_str().unwrap()),
                )
            })
            .collect()
    }
}

/// Global ACP discovery uses the daemon home in either provider mode.
/// Creation must succeed without routing or publishing; only a prompt fails.
#[tokio::test]
async fn global_discovery_is_inert_for_threads_and_agent_providers() {
    for threads in [false, true] {
        let ids = Ids::new();
        let cwd = ids.home.path().display().to_string();
        let mut scope = ids.scope();
        scope.channel = None;
        if threads {
            scope.agent = None;
        }
        let mut h = start_scope(scope, Timing::default());
        let refused = h.refused_prompt(1, &cwd).await;
        let message = error_of(&refused);
        assert!(message.contains("is not in a Paseo workspace"), "{message}");
        assert!(message.contains("nothing was posted"), "{message}");
        assert!(h.submitted.try_recv().is_err());
    }
}

/// The first prompt routes by the working directory, after lexical `..`
/// traversal. A workspace directory holds no sources, and a shared clone that
/// a workspace names as a source is in no workspace. Projects without the
/// marker or from another key are no workspaces, and a replacement or a
/// deletion routes the next session even while listing reuses a lookup.
#[tokio::test]
async fn new_sessions_post_in_their_workspace_channel() {
    let ids = Ids::new();
    let home = ids.home.path().to_owned();
    let mut h = start(&ids, Timing::default());
    h.relay_tx.send(RelayInbound::Live).await.unwrap();
    let relay = ids.signer.clone();
    let members = [ids.signer.public_key(), ids.agent.public_key()];
    let (alpha, beta, plain, foreign, moved) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let stranger = Keys::generate();
    h.add([
        workspace(&ids.signer, "alpha", alpha, 10),
        workspace(&ids.signer, "beta", beta, 11),
        project(&ids.signer, "plain", plain, &[], 12, false),
        workspace(&stranger, "foreign", foreign, 13),
    ]);
    for id in [alpha, beta, plain, foreign, moved] {
        h.add(channel(&relay, id, &members));
    }
    mkdirs(
        &home,
        &[
            "code/voltagecloud/ghost-kitchen/src",
            "workspaces/alpha/notes",
            "workspaces/beta",
            "workspaces/plain",
            "workspaces/foreign",
        ],
    );
    let at = |path: &str| format!("{}/{path}", home.display());

    // Two workspaces on one repository post in two channels.
    for (step, (cwd, channel, workspace, project)) in [
        ("workspaces/alpha/notes", alpha, Some("alpha"), None),
        // `..` resolves lexically.
        (
            "workspaces/alpha/notes/../../beta",
            beta,
            Some("beta"),
            None,
        ),
        // Both workspaces name this shared clone as a source, but it lies in
        // neither: the legacy channel.
        (
            "code/voltagecloud/ghost-kitchen/src",
            ids.channel,
            None,
            Some("voltagecloud/ghost-kitchen"),
        ),
        (
            "workspaces/alpha/../../code/voltagecloud/ghost-kitchen",
            ids.channel,
            None,
            Some("voltagecloud/ghost-kitchen"),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let (_, root) = h.post_root(10 * step as u64 + 10, &at(cwd), "hello").await;
        assert_eq!(channel_of(&root), channel, "{cwd}");
        assert_eq!(
            tag_value(&root, "paseo-workspace").as_deref(),
            workspace,
            "{cwd}"
        );
        assert_eq!(
            tag_value(&root, "paseo-project").as_deref(),
            project,
            "{cwd}"
        );
    }

    // An unmarked project, another key's workspace, and an unknown directory
    // refuse the prompt and never fall back to the legacy channel.
    for (step, cwd) in [
        "workspaces/plain",
        "workspaces/foreign",
        "workspaces/unknown/src",
    ]
    .into_iter()
    .enumerate()
    {
        let refused = h.refused_prompt(100 + step as u64, &at(cwd)).await;
        let message = error_of(&refused);
        assert!(
            message.contains("not an active Paseo workspace"),
            "{message}"
        );
        assert!(message.contains("Nothing was posted"), "{message}");
    }

    // A new session reads the replacement that moves alpha.
    h.add([workspace(&ids.signer, "alpha", moved, 20)]);
    let (_, root) = h.post_root(210, &at("workspaces/alpha"), "moved").await;
    assert_eq!(channel_of(&root), moved);
    // After a deletion, the directory refuses new sessions.
    h.remove_project("alpha");
    let refused = h.refused_prompt(220, &at("workspaces/alpha")).await;
    assert!(error_of(&refused).contains("not an active Paseo workspace"));
    assert!(h.submitted.try_recv().is_err(), "a refusal posts nothing");
}

/// Without a legacy channel, or without a workspace lookup, nothing posts.
/// A lookup runs beside other sessions, so a slow one does not hold their
/// prompts.
#[tokio::test]
async fn sessions_outside_a_workspace_or_without_a_lookup_post_nothing() {
    let ids = Ids::new();
    let home = ids.home.path().to_owned();
    let mut scope = ids.scope();
    scope.channel = None;
    let mut h = start_scope(scope, Timing::default());
    h.relay_tx.send(RelayInbound::Live).await.unwrap();
    let relay = ids.signer.clone();
    let alpha = Uuid::new_v4();
    h.add([workspace(&ids.signer, "alpha", alpha, 10)]);
    h.add(channel(
        &relay,
        alpha,
        &[ids.signer.public_key(), ids.agent.public_key()],
    ));
    mkdirs(
        &home,
        &["code/voltagecloud/ghost-kitchen", "workspaces/alpha"],
    );
    let at = |path: &str| format!("{}/{path}", home.display());
    let alpha_dir = at("workspaces/alpha");

    // Outside every workspace: the error names the command, and for a
    // shared clone, the workspaces whose sources include it.
    let elsewhere = error_of(&h.refused_prompt(1, "/tmp").await);
    assert!(
        elsewhere.contains("buzz paseo workspace create"),
        "{elsewhere}"
    );
    assert!(!elsewhere.contains(&alpha_dir), "{elsewhere}");
    let clone = error_of(
        &h.refused_prompt(2, &at("code/voltagecloud/ghost-kitchen"))
            .await,
    );
    assert!(clone.contains("buzz paseo workspace create"), "{clone}");
    assert!(clone.contains(&alpha_dir), "{clone}");

    // A workspace session needs no legacy channel.
    let (_, root) = h.post_root(3, &alpha_dir, "in alpha").await;
    assert_eq!(channel_of(&root), alpha);
    // A failed lookup refuses the prompt; it never falls back.
    h.history.lock().unwrap().1 = true;
    let failed = error_of(&h.refused_prompt(5, &alpha_dir).await);
    assert!(failed.contains("workspace lookup failed"), "{failed}");
    h.history.lock().unwrap().1 = false;

    // Cancel a first-prompt lookup while relay reads are blocked. A late
    // result must not publish, and other ACP requests remain responsive.
    let created = h.new_session(6, &alpha_dir).await;
    let session = created["result"]["sessionId"].as_str().unwrap();
    let held = Arc::clone(&h.query_gate)
        .acquire_many_owned(4)
        .await
        .unwrap();
    h.client.send(prompt(7, session, "cancelled lookup")).await;
    let (pong, _) = h.client.request(8, "initialize", json!({})).await;
    assert!(pong["result"].is_object());
    h.client
        .send(json!({"jsonrpc":"2.0", "method":"session/cancel", "params":{"sessionId":session}}))
        .await;
    let (cancelled, _) = h.client.response(7).await;
    assert_eq!(cancelled["result"]["stopReason"], "cancelled");
    drop(held);
    // A retry resolves successfully; a stale cancelled lookup cannot post.
    h.client.send(prompt(9, session, "retry")).await;
    let posted = recv(&mut h.submitted).await;
    assert_eq!(posted.content, "retry");
    assert_eq!(channel_of(&posted), alpha);
    assert!(h.submitted.try_recv().is_err());
}

/// A workspace session needs the owner, the gateway, and the agent to be
/// posting members of the workspace channel, by the relay-signed roster.
#[tokio::test]
async fn workspace_sessions_need_every_member_in_the_channel() {
    let ids = Ids::new();
    let home = ids.home.path().to_owned();
    let owner = Keys::generate();
    let mut scope = ids.scope();
    scope.owner = owner.public_key();
    let mut h = start_scope(scope, Timing::default());
    h.relay_tx.send(RelayInbound::Live).await.unwrap();
    let relay = ids.signer.clone();
    let (owner_key, gateway, agent) = (
        owner.public_key(),
        ids.signer.public_key(),
        ids.agent.public_key(),
    );
    let stranger = Keys::generate();
    let cases: [(&str, &Keys, Vec<PublicKey>, Option<&str>); 5] = [
        (
            "left",
            &relay,
            vec![gateway, agent],
            Some("you (the owner)"),
        ),
        (
            "ungated",
            &relay,
            vec![owner_key, agent],
            Some("the Paseo gateway"),
        ),
        (
            "agentless",
            &relay,
            vec![owner_key, gateway],
            Some("the agent"),
        ),
        // A roster the relay did not sign admits no one.
        (
            "forged",
            &stranger,
            vec![owner_key, gateway, agent],
            Some("you (the owner)"),
        ),
        ("complete", &relay, vec![owner_key, gateway, agent], None),
    ];
    for (step, (slug, signer, members, refusal)) in cases.into_iter().enumerate() {
        let id = Uuid::new_v4();
        h.add([
            workspace(&owner, slug, id, 10 + step as u64),
            metadata(&relay, id),
            roster(signer, id, &members),
        ]);
        mkdirs(&home, &[&format!("workspaces/{slug}")]);
        let cwd = format!("{}/workspaces/{slug}", home.display());
        match refusal {
            Some(missing) => {
                let message = error_of(&h.refused_prompt(10 * step as u64, &cwd).await);
                assert!(message.contains(missing), "{slug}: {message}");
                assert!(message.contains("Nothing was posted"), "{slug}: {message}");
            }
            None => {
                let (_, root) = h.post_root(10 * step as u64, &cwd, "hello").await;
                assert_eq!(channel_of(&root), id);
            }
        }
    }
    assert!(h.submitted.try_recv().is_err(), "refusals posted nothing");
}

/// `/fresh` routes the new root again from the session's working
/// directory: it follows a moved workspace, links the old root in the old
/// root's channel, and on a failed lookup posts nothing and stays ended.
#[tokio::test]
async fn fresh_routes_again_and_links_the_old_root_in_its_channel() {
    let ids = Ids::new();
    let home = ids.home.path().to_owned();
    let mut h = start(&ids, Timing::default());
    h.relay_tx.send(RelayInbound::Live).await.unwrap();
    let relay = ids.signer.clone();
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    let members = [ids.signer.public_key(), ids.agent.public_key()];
    h.add([workspace(&ids.signer, "alpha", first, 10)]);
    h.add(channel(&relay, first, &members));
    h.add(channel(&relay, second, &members));
    mkdirs(&home, &["workspaces/alpha"]);
    let cwd = format!("{}/workspaces/alpha", home.display());

    let (session, mut root) = h.post_root(1, &cwd, "first").await;
    let mut request = 2;
    // Each step: the thread's session ends (the notice arrives in the
    // root's own channel), then `/fresh` posts a new root.
    for (step, (moved_to, expected)) in [(None, first), (Some(second), second)]
        .into_iter()
        .enumerate()
    {
        h.inject(thread_message(
            &ids.agent,
            channel_of(&root),
            &root.id.to_hex(),
            ENDED_NOTICE,
        ))
        .await;
        let (ended, _) = h.client.response(request).await;
        assert_eq!(ended["result"]["stopReason"], "end_turn", "step {step}");
        if let Some(channel) = moved_to {
            h.add([workspace(&ids.signer, "alpha", channel, 20)]);
        }
        request += 1;
        h.client.send(prompt(request, &session, "/fresh")).await;
        let fresh = recv(&mut h.submitted).await;
        assert!(tag(&fresh, "e").is_empty(), "/fresh posts a root");
        assert_eq!(channel_of(&fresh), expected, "step {step}");
        assert_eq!(
            tag_value(&fresh, "paseo-workspace").as_deref(),
            Some("alpha")
        );
        assert!(
            fresh.content.contains(&link(channel_of(&root), &root)),
            "{}",
            fresh.content
        );
        root = fresh;
    }

    // The latest root ends. A `/fresh` cancelled during its lookup, or whose
    // lookup fails, posts nothing and leaves the session ended, so a retry
    // works.
    h.inject(thread_message(
        &ids.agent,
        second,
        &root.id.to_hex(),
        ENDED_NOTICE,
    ))
    .await;
    let (ended, _) = h.client.response(request).await;
    assert_eq!(ended["result"]["stopReason"], "end_turn");
    let held = Arc::clone(&h.query_gate)
        .acquire_many_owned(4)
        .await
        .unwrap();
    h.client
        .send(prompt(request + 3, &session, "/fresh never posted"))
        .await;
    h.client
        .send(
            json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": session}}),
        )
        .await;
    let (cancelled, _) = h.client.response(request + 3).await;
    assert_eq!(cancelled["result"]["stopReason"], "cancelled");
    // The lookup completes after the cancel; its result is dropped.
    drop(held);
    h.history.lock().unwrap().1 = true;
    let (failed, _) = h
        .client
        .request(
            request + 1,
            "session/prompt",
            prompt(0, &session, "/fresh")["params"].clone(),
        )
        .await;
    assert!(error_of(&failed).contains("workspace lookup failed"));
    assert!(
        h.submitted.try_recv().is_err(),
        "a failed lookup posts nothing"
    );
    h.history.lock().unwrap().1 = false;
    h.client.send(prompt(request + 2, &session, "/fresh")).await;
    let retried = recv(&mut h.submitted).await;
    assert_eq!(channel_of(&retried), second);
    assert!(!retried.content.contains("never posted"));
    assert!(
        retried.content.contains(&link(second, &root)),
        "{}",
        retried.content
    );
}

#[tokio::test]
async fn bare_fresh_keeps_selected_text_in_the_original_channel() {
    let ids = Ids::new();
    let home = ids.home.path();
    let mut h = start(&ids, Timing::default());
    h.relay_tx.send(RelayInbound::Live).await.unwrap();
    let relay = &ids.signer;
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    let members = [relay.public_key(), ids.agent.public_key()];
    h.add([workspace(relay, "alpha", first, 10)]);
    h.add(channel(relay, first, &members));
    h.add(channel(relay, second, &members));
    mkdirs(home, &["workspaces/alpha"]);
    let cwd = home.join("workspaces/alpha");
    let (new, _) = h
        .client
        .request(1, "session/new", json!({"cwd": cwd}))
        .await;
    let session = new["result"]["sessionId"].as_str().unwrap();
    h.client.send(json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{
        "sessionId":session,"prompt":[
            {"type":"text","text":"Read this"},
            {"type":"resource","resource":{"uri":"buzz-upload:private.md","text":"first channel canary"}}
        ]
    }})).await;
    let original = recv(&mut h.submitted).await;
    assert_eq!(channel_of(&original), first);
    assert!(original.content.contains("first channel canary"));
    h.inject(thread_message(
        &ids.agent,
        first,
        &original.id.to_hex(),
        ENDED_NOTICE,
    ))
    .await;
    assert_eq!(
        h.client.response(2).await.0["result"]["stopReason"],
        "end_turn"
    );

    h.add([workspace(relay, "alpha", second, 20)]);
    h.client.send(prompt(3, session, "/fresh")).await;
    assert!(error_of(&h.client.response(3).await.0).contains("attach the files again"));
    assert!(h.submitted.try_recv().is_err());

    h.client.send(prompt(4, session, "/recover")).await;
    let recovered = recv(&mut h.submitted).await;
    assert_eq!(channel_of(&recovered), first);
    assert!(recovered.content.contains("first channel canary"));
}

/// New sessions respect [`MAX_SESSIONS`] and evict idle sessions when full.
#[tokio::test]
async fn new_sessions_obey_the_cap_and_evict_idle_sessions() {
    let ids = Ids::new();
    let home = ids.home.path().to_owned();
    // The relay is never live, so every prompt keeps running.
    let mut h = start(&ids, Timing::default());
    let relay = ids.signer.clone();
    let alpha = Uuid::new_v4();
    h.add([workspace(&ids.signer, "alpha", alpha, 10)]);
    h.add(channel(
        &relay,
        alpha,
        &[ids.signer.public_key(), ids.agent.public_key()],
    ));
    mkdirs(&home, &["workspaces/alpha"]);
    let cwd = format!("{}/workspaces/alpha", home.display());
    for i in 0..MAX_SESSIONS as u64 - 1 {
        let created = h.new_session(1000 + i, "/tmp").await;
        let session = created["result"]["sessionId"].as_str().unwrap().to_owned();
        h.client.send(prompt(2000 + i, &session, "running")).await;
    }

    for id in 1..=4 {
        h.client
            .send(json!({"jsonrpc": "2.0", "id": id, "method": "session/new", "params": {"cwd": cwd, "mcpServers": []}}))
            .await;
    }
    let mut created = Vec::new();
    for id in 1..=4 {
        let (frame, _) = h.client.response(id).await;
        created.push(frame["result"]["sessionId"].as_str().unwrap().to_owned());
    }
    // Only one slot was free: each creation evicted the previous idle
    // session, so exactly one of the four remains.
    for (i, session) in created.iter().enumerate() {
        h.client.send(prompt(10 + i as u64, session, "hello")).await;
    }
    let (_, notes) = h.client.request(99, "authenticate", json!({})).await;
    let unknown = notes
        .iter()
        .filter(|frame| {
            frame["error"]["message"]
                .as_str()
                .is_some_and(|message| message.starts_with("unknown session"))
        })
        .count();
    assert_eq!(unknown, 3, "{notes:?}");
}

/// At [`MAX_SESSIONS`], unresolved session creation follows normal idle
/// eviction, and a refused first prompt posts nothing.
#[tokio::test]
async fn unresolved_sessions_at_the_cap_still_obey_eviction() {
    let ids = Ids::new();
    let home = ids.home.path().to_owned();
    let mut h = start(&ids, Timing::default());
    h.relay_tx.send(RelayInbound::Live).await.unwrap();
    mkdirs(&home, &["workspaces/gone"]);
    let gone = format!("{}/workspaces/gone", home.display());
    let mut sessions = Vec::new();
    for i in 0..MAX_SESSIONS as u64 {
        let created = h.new_session(1000 + i, "/tmp").await;
        sessions.push(created["result"]["sessionId"].as_str().unwrap().to_owned());
    }

    let deleted = error_of(&h.refused_prompt(1, &gone).await);
    assert!(
        deleted.contains("not an active Paseo workspace"),
        "{deleted}"
    );
    h.history.lock().unwrap().1 = true;
    let failed = error_of(&h.refused_prompt(2, &gone).await);
    assert!(failed.contains("workspace lookup failed"), "{failed}");
    h.history.lock().unwrap().1 = false;

    // New unresolved sessions use the normal idle-eviction policy.
    for (id, session) in [(3, &sessions[2]), (4, &sessions[3])] {
        h.client.send(prompt(id, session, "still here")).await;
        let posted = recv(&mut h.submitted).await;
        assert_eq!(posted.content, "still here");
    }
}

/// Whether restore's `importCwd` accepts `cwd`: an existing directory
/// strictly under `home`, outside hidden directories, reached without links.
fn importable(home: &Path, cwd: &Path) -> bool {
    let relative = cwd.strip_prefix(home).ok();
    relative.is_some_and(|relative| {
        !relative.as_os_str().is_empty()
            && relative
                .components()
                .all(|part| !part.as_os_str().to_string_lossy().starts_with('.'))
    }) && cwd.canonicalize().ok().as_deref() == Some(cwd)
        && cwd.is_dir()
}

/// `session/list` places every root by the section 4.5 order from relay
/// state alone, so a restarted bridge, and the restore run that lists
/// through one, report the same directories across each transition.
#[tokio::test]
async fn placement_holds_across_bridge_restarts_and_transitions() {
    let ids = Ids::new();
    let home = ids.home.path().canonicalize().unwrap();
    let legacy = ids.channel;
    let (alpha, elsewhere) = (Uuid::new_v4(), Uuid::new_v4());
    let agent = ids.agent.public_key().to_hex();
    let outsider = Keys::generate();
    mkdirs(
        &home,
        &[
            "code/voltagecloud/ghost-kitchen",
            "workspaces/alpha",
            "workspaces/older",
            "workspaces/newer",
            "workspaces/retired",
        ],
    );
    let root = |author: &Keys, mentions: &[&str], extra: &[[&str; 2]], text: &str| {
        let mut builder =
            buzz_sdk::build_message(legacy, text, None, mentions, false, &[], &[]).unwrap();
        let tags: Vec<Tag> = extra.iter().map(|tag| Tag::parse(*tag).unwrap()).collect();
        builder = builder.tags(tags);
        builder.sign_with_keys(author).unwrap()
    };
    let tagged = root(
        &ids.signer,
        &[&agent],
        &[["paseo-workspace", "alpha"]],
        "tagged",
    );
    let retained = root(
        &ids.signer,
        &[&agent],
        &[["paseo-workspace", "retired"]],
        "retained",
    );
    let missing = root(
        &ids.signer,
        &[&agent],
        &[
            ["paseo-workspace", "gone"],
            ["paseo-project", "voltagecloud/ghost-kitchen"],
        ],
        "missing",
    );
    let project_root = root(
        &ids.signer,
        &[&agent],
        &[["paseo-project", "voltagecloud/ghost-kitchen"]],
        "project",
    );
    let untagged = root(&ids.signer, &[&agent], &[], "untagged");
    // A teammate's root names alpha, which it cannot choose; the agent
    // joined its thread.
    let joined = root(&outsider, &[], &[["paseo-workspace", "alpha"]], "joined");
    let joined_reply = thread_message(&ids.agent, legacy, &joined.id.to_hex(), "joining");
    let relay = Keys::generate();
    let history = vec![
        metadata(&relay, legacy),
        metadata(&relay, alpha),
        metadata(&relay, elsewhere),
        workspace(&ids.signer, "alpha", alpha, 10),
        workspace(&ids.signer, "older", legacy, 11),
        workspace(&ids.signer, "newer", legacy, 12),
        tagged.clone(),
        retained.clone(),
        missing.clone(),
        project_root.clone(),
        untagged.clone(),
        joined.clone(),
        joined_reply,
    ];
    let dir = |path: &str| home.join(path);
    let fixed = [
        // Step 1, live and retained; a recorded workspace without a
        // directory goes to `~/buzz`, before step 2 is tried.
        (&tagged, dir("workspaces/alpha")),
        (&retained, dir("workspaces/retired")),
        (&missing, dir("buzz")),
        // Step 2.
        (&project_root, dir("code/voltagecloud/ghost-kitchen")),
    ];
    // Step 3 picks the newest workspace on the root's channel. Moving it
    // away leaves the older one; deleting that leaves step 4.
    let moved = workspace(&ids.signer, "newer", elsewhere, 20);
    let is_older = |event: &Event| event.kind.as_u16() == 30621 && tag(event, "d")[0][1] == "older";
    let phases = [
        (history.clone(), dir("workspaces/newer")),
        (
            history
                .iter()
                .cloned()
                .chain([moved.clone()])
                .collect::<Vec<_>>(),
            dir("workspaces/older"),
        ),
        (
            history
                .iter()
                .filter(|event| !is_older(event))
                .cloned()
                .chain([moved])
                .collect(),
            dir("buzz"),
        ),
    ];
    for (phase, (events, bound)) in phases.into_iter().enumerate() {
        let expected: Vec<(&Event, PathBuf)> = fixed
            .iter()
            .cloned()
            .chain([(&untagged, bound.clone()), (&joined, bound.clone())])
            .collect();
        // Two bridge processes over the same relay state: the second one is
        // the restart, or the bridge a restore run lists through.
        for run in 0..2 {
            let mut scope = ids.scope();
            scope.home = home.clone();
            let mut h = start_scope(scope, Timing::default());
            h.history.lock().unwrap().0 = events.clone();
            let listed = h.sessions(1).await;
            assert_eq!(
                listed.len(),
                expected.len(),
                "phase {phase} run {run}: {listed:?}"
            );
            for (root, cwd) in &expected {
                let got = &listed[&root.id.to_hex()];
                assert_eq!(got, cwd, "phase {phase} run {run}: {}", root.content);
                assert!(importable(&home, got), "{}", got.display());
            }
        }
    }
}

/// The fake relay narrows a multi-value `#h` before its limit, as the
/// relay's SQL channel predicate does.
#[test]
fn fake_relay_applies_a_multi_value_channel_filter_before_its_limit() {
    let author = Keys::generate();
    let (first, second, other) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let message = |channel: Uuid, at: u64| {
        buzz_sdk::build_message(channel, "m", None, &[], false, &[], &[])
            .unwrap()
            .custom_created_at(Timestamp::from(at))
            .sign_with_keys(&author)
            .unwrap()
    };
    let events = [message(first, 1), message(second, 2), message(other, 3)];
    let page = fake_query_page(
        &events,
        &json!({"kinds": [9], "#h": [first.to_string(), second.to_string()], "limit": 1}),
    );
    assert_eq!(page.iter().map(channel_of).collect::<Vec<_>>(), [second]);
}

#[path = "thread_mode_tests.rs"]
mod thread_mode_tests;

#[path = "thread_view_tests.rs"]
mod thread_view_tests;

/// A relay-signed roster with explicit roles.
fn roster_with_roles(relay: &Keys, channel: Uuid, members: &[(PublicKey, &str)]) -> Event {
    let mut tags = vec![vec!["d".to_owned(), channel.to_string()]];
    for (member, role) in members {
        tags.push(vec![
            "p".into(),
            member.to_hex(),
            String::new(),
            (*role).into(),
        ]);
    }
    signed(relay, 39002, tags, 1)
}

impl Harness {
    /// Drop every roster of `channel`, so a test can replace it.
    fn drop_roster(&self, channel: Uuid) {
        self.history.lock().unwrap().0.retain(|event| {
            event.kind.as_u16() != 39002 || tag(event, "d")[0][1] != channel.to_string()
        });
    }
}

/// The reader (`owner`, never the gateway), the gateway (`ids.signer`, which
/// is also the fake relay's identity), and the agent.
struct Shared {
    ids: Ids,
    owner: Keys,
    mate: Keys,
    channel: Uuid,
}

impl Shared {
    fn new() -> Self {
        Self {
            ids: Ids::new(),
            owner: Keys::generate(),
            mate: Keys::generate(),
            channel: Uuid::new_v4(),
        }
    }

    fn scope(&self, agent: bool) -> Scope {
        let mut scope = self.ids.scope();
        scope.owner = self.owner.public_key();
        scope.agent = agent.then(|| self.ids.agent.public_key());
        scope.channel = None;
        scope
    }

    /// The channel's metadata, its roster, and its teammate's workspace record.
    fn events(&self, roles: [&str; 3]) -> Vec<Event> {
        let relay = &self.ids.signer;
        vec![
            metadata(relay, self.channel),
            roster_with_roles(
                relay,
                self.channel,
                &[
                    (self.owner.public_key(), roles[0]),
                    (self.ids.signer.public_key(), roles[1]),
                    (self.ids.agent.public_key(), roles[2]),
                    (self.mate.public_key(), "member"),
                ],
            ),
            workspace(&self.mate, "theirs", self.channel, 10),
        ]
    }

    fn cwd(&self) -> String {
        format!(
            "{}/workspaces/@{}",
            self.ids.home.path().display(),
            self.channel
        )
    }
}

/// Starting an owned session must not wait on the reader's full set of
/// shared rosters. The narrower lookup must not hide channels in later lists.
#[tokio::test]
async fn owned_route_checks_its_roster_without_discovering_shared_channels() {
    use super::super::workspaces::{resolve, Cache};

    let s = Shared::new();
    let scope = s.scope(true);
    let h = start_scope(s.scope(true), Timing::default());
    let owned = Uuid::new_v4();
    h.add(s.events(["member"; 3]));
    h.add([workspace(&s.owner, "mine", owned, 20)]);
    h.add(channel(
        &s.ids.signer,
        owned,
        &[
            scope.owner,
            s.ids.signer.public_key(),
            s.ids.agent.public_key(),
        ],
    ));
    let cache = Cache::trusting(&scope);
    let cwd = scope.home.join("workspaces/mine");
    let route = resolve(&*h.relay, &scope, &cache, cwd.to_str())
        .await
        .unwrap();
    assert_eq!(route.channel, owned);
    {
        let filters = h.relay.query_filters.lock().unwrap();
        assert!(filters.iter().any(|q| q["kinds"] == json!([39002])
            && q["#d"] == json!([owned.to_string()])
            && q["consistency"] == "strong"));
        assert!(!filters
            .iter()
            .any(|q| q["kinds"] == json!([39002]) && q.get("#p").is_some()));
    }

    let listing = cache.recent(&*h.relay, scope.owner).await.unwrap();
    assert!(listing
        .shared
        .iter()
        .any(|entry| entry.channel == s.channel));
}

/// A channel shared by a teammate routes new roots by its `@<uuid>`
/// directory alone, and only while the reader still sees it as shared: an
/// outsider's record, a teammate's workspace slug, and a teammate who left
/// confer nothing.
#[tokio::test]
async fn shared_channels_route_by_directory_only_while_shared() {
    let s = Shared::new();
    let home = s.ids.home.path().to_owned();
    let outsider = Keys::generate();
    let other = Uuid::new_v4();
    mkdirs(
        &home,
        &[
            &format!("workspaces/@{}", s.channel),
            &format!("workspaces/@{other}"),
            "workspaces/theirs",
        ],
    );
    let mut h = start_scope(s.scope(true), Timing::default());
    h.relay_tx.send(RelayInbound::Live).await.unwrap();
    h.add(s.events(["member"; 3]));
    // The reader belongs to `other`, but only an outsider bound it.
    h.add([
        metadata(&s.ids.signer, other),
        roster_with_roles(
            &s.ids.signer,
            other,
            &[
                (s.owner.public_key(), "member"),
                (s.ids.signer.public_key(), "member"),
                (s.ids.agent.public_key(), "member"),
            ],
        ),
        workspace(&outsider, "evil", other, 11),
    ]);

    let (_, root) = h.post_root(10, &s.cwd(), "hello").await;
    assert_eq!(channel_of(&root), s.channel);
    assert_eq!(tag_value(&root, "paseo-workspace"), None);

    // The teammate's slug names no directory of ours; the outsider's channel
    // is not shared.
    for (step, cwd, want) in [
        (
            20,
            format!("{}/workspaces/theirs", home.display()),
            "not an active Paseo workspace",
        ),
        (
            30,
            format!("{}/workspaces/@{other}", home.display()),
            "not a currently shared channel",
        ),
    ] {
        let message = error_of(&h.refused_prompt(step, &cwd).await);
        assert!(message.contains(want), "{message}");
        assert!(message.contains("Nothing was posted"), "{message}");
    }

    // The teammate leaves: nothing binds the channel for us any more.
    h.drop_roster(s.channel);
    h.add([roster_with_roles(
        &s.ids.signer,
        s.channel,
        &[
            (s.owner.public_key(), "member"),
            (s.ids.signer.public_key(), "member"),
            (s.ids.agent.public_key(), "member"),
        ],
    )]);
    let message = error_of(&h.refused_prompt(40, &s.cwd()).await);
    assert!(
        message.contains("not a currently shared channel"),
        "{message}"
    );
    assert!(h.submitted.try_recv().is_err(), "refusals posted nothing");
}

/// A guest can list and read a shared workspace, but the bridge refuses to
/// post as a guest owner, a guest gateway, or a guest agent.
#[tokio::test]
async fn guests_read_a_shared_workspace_and_cannot_post() {
    let s = Shared::new();
    let home = s.ids.home.path().canonicalize().unwrap();
    mkdirs(&home, &[&format!("workspaces/@{}", s.channel)]);
    let mut scope = s.scope(true);
    scope.home = home.clone();
    for (roles, who) in [
        (["guest", "member", "member"], "you (the owner)"),
        (["member", "guest", "member"], "the Paseo gateway"),
        (["member", "member", "guest"], "the agent"),
    ] {
        let mut h = start_scope(scope.clone(), Timing::default());
        h.relay_tx.send(RelayInbound::Live).await.unwrap();
        h.add(s.events(roles));
        let cwd = s.cwd().replace(
            &s.ids.home.path().display().to_string(),
            &home.display().to_string(),
        );
        let message = error_of(&h.refused_prompt(1, &cwd).await);
        assert!(message.contains("read-only in this channel"), "{message}");
        assert!(message.contains(who), "{who}: {message}");
        assert!(h.submitted.try_recv().is_err());
    }

    // Thread mode lists the teammate's root for a guest reader.
    let mut thread_scope = s.scope(false);
    thread_scope.home = home.clone();
    let mut h = start_scope(thread_scope, Timing::default());
    h.relay_tx.send(RelayInbound::Live).await.unwrap();
    h.add(s.events(["guest", "member", "member"]));
    let root = buzz_sdk::build_message(s.channel, "hi", None, &[], false, &[], &[])
        .unwrap()
        .sign_with_keys(&s.mate)
        .unwrap();
    h.add([root.clone()]);
    let listed = h.sessions(1).await;
    assert_eq!(
        listed.get(&root.id.to_hex()),
        Some(&home.join(format!("workspaces/@{}", s.channel))),
        "{listed:?}"
    );
}

/// An owned binding keeps the channel: the owner's directory routes and
/// places, and the `@<uuid>` directory is not shared. Records from a gateway
/// that has since been revoked still bind, for owned and shared channels.
#[tokio::test]
async fn owned_bindings_win_and_revoked_gateways_still_bind() {
    use buzz_sdk::gateway::Delegation;
    let s = Shared::new();
    let home = s.ids.home.path().canonicalize().unwrap();
    let (old_gateway, mate_gateway) = (Keys::generate(), Keys::generate());
    let (rotated, via_gateway) = (Uuid::new_v4(), Uuid::new_v4());
    mkdirs(
        &home,
        &[
            &format!("workspaces/@{}", s.channel),
            &format!("workspaces/@{via_gateway}"),
            "workspaces/mine",
            "workspaces/rot",
        ],
    );
    let mut scope = s.scope(true);
    scope.home = home.clone();
    let mut h = start_scope(scope, Timing::default());
    h.relay_tx.send(RelayInbound::Live).await.unwrap();
    h.add(s.events(["member"; 3]));
    h.add([workspace(&s.owner, "mine", s.channel, 20)]);
    let members = |channel: Uuid| {
        h.add([
            metadata(&s.ids.signer, channel),
            roster_with_roles(
                &s.ids.signer,
                channel,
                &[
                    (s.owner.public_key(), "member"),
                    (s.ids.signer.public_key(), "member"),
                    (s.ids.agent.public_key(), "member"),
                    (s.mate.public_key(), "member"),
                ],
            ),
        ]);
    };
    members(rotated);
    members(via_gateway);
    let granted = |owner: &Keys, gateway: &Keys| {
        Delegation::grant(gateway.public_key(), 1_000_000, 100)
            .unwrap()
            .sign_with_keys(owner)
            .unwrap()
    };
    let revoked = |owner: &Keys, gateway: &Keys| {
        Delegation::revoke(gateway.public_key(), 200)
            .unwrap()
            .sign_with_keys(owner)
            .unwrap()
    };
    let by_gateway = |gateway: &Keys, owner: &Keys, slug: &str, channel: Uuid| {
        let mut tags = vec![
            vec!["d".to_owned(), slug.to_owned()],
            vec!["buzz-channel".to_owned(), channel.to_string()],
            vec!["buzz-paseo".to_owned(), "workspace".to_owned()],
            vec!["buzz-owner".to_owned(), owner.public_key().to_hex()],
        ];
        tags.sort();
        signed(gateway, 30621, tags, 30)
    };
    h.add([
        granted(&s.owner, &old_gateway),
        revoked(&s.owner, &old_gateway),
        by_gateway(&old_gateway, &s.owner, "rot", rotated),
        granted(&s.mate, &mate_gateway),
        revoked(&s.mate, &mate_gateway),
        by_gateway(&mate_gateway, &s.mate, "theirs-via", via_gateway),
    ]);

    let at = |path: &str| format!("{}/workspaces/{path}", home.display());
    // Owned: the directory routes and records its slug; `@<uuid>` of an
    // owned channel is refused.
    let (_, root) = h.post_root(10, &at("mine"), "owned").await;
    assert_eq!(
        (channel_of(&root), tag_value(&root, "paseo-workspace")),
        (s.channel, Some("mine".into()))
    );
    // `home` is canonical (on macOS the temp folder is under a symlink), so
    // the owned channel's `@<uuid>` path is built from it, not `s.cwd()`.
    let message = error_of(&h.refused_prompt(20, &at(&format!("@{}", s.channel))).await);
    assert!(
        message.contains("not a currently shared channel"),
        "{message}"
    );
    // The owner's own revoked gateway still binds its record.
    let (_, root) = h.post_root(30, &at("rot"), "rotated").await;
    assert_eq!(channel_of(&root), rotated);
    // A teammate's revoked gateway still confers the shared channel.
    let (_, root) = h
        .post_root(40, &at(&format!("@{via_gateway}")), "shared")
        .await;
    assert_eq!(channel_of(&root), via_gateway);
    assert_eq!(tag_value(&root, "paseo-workspace"), None);
}

/// A failed workspace or membership read posts nothing, with no fallback.
#[tokio::test]
async fn failed_reads_post_nothing_for_shared_channels() {
    let s = Shared::new();
    mkdirs(s.ids.home.path(), &[&format!("workspaces/@{}", s.channel)]);
    let mut h = start_scope(s.scope(true), Timing::default());
    h.relay_tx.send(RelayInbound::Live).await.unwrap();
    h.add(s.events(["member"; 3]));
    h.history.lock().unwrap().1 = true;
    let message = error_of(&h.refused_prompt(1, &s.cwd()).await);
    assert!(message.contains("lookup failed"), "{message}");
    assert!(h.submitted.try_recv().is_err());
}
