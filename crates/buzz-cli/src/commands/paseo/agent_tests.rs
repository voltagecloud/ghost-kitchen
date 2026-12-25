use super::*;
use crate::commands::paseo::team::tests::{channel_rows, serve, snapshot, tag_value, Fake, Shared};
use crate::error::{error_json, exit_code};
use nostr::Keys;
use std::sync::{Arc, Mutex};

const CHANNEL: &str = "6c2f4a8e-3b1d-4c5e-9f7a-2d8b0e1c4a6f";

fn input(name: &str, harness: &str) -> String {
    json!({"name": name, "instructions": "  Review pull requests.  ", "harness": harness, "channel_id": CHANNEL})
        .to_string()
}

fn agent(key: &Keys, name: &str) -> Agent {
    Agent {
        pubkey: key.public_key(),
        name: name.into(),
        channels: 0,
    }
}

#[test]
fn plans_are_validated_before_any_read() {
    let plan = parse_plan(&input("  dev01-reviewer ", "claude")).unwrap();
    assert_eq!(plan.name, "dev01-reviewer");
    assert_eq!(plan.instructions, "Review pull requests.");
    assert_eq!(plan.harness, "claude");
    assert_eq!(plan.channel.to_string(), CHANNEL);
    assert_eq!(
        parse_plan(&input("a", "buzz-agent")).unwrap().harness,
        "buzz-agent"
    );
    let refused = |text: String| {
        let error = parse_plan(&text).unwrap_err();
        assert_eq!(exit_code(&error), 1);
        assert_eq!(
            error_json(&error),
            json!({
                "error": "user_error", "message": error.to_string(), "retryable": false,
                "agent_add": {"outcome": "before_write", "code": "invalid_agent_plan"}
            })
        );
        error.to_string()
    };
    for bad in [
        input("", "codex"),
        input("   ", "codex"),
        input(&"n".repeat(MAX_NAME_CHARS + 1), "codex"),
        input("line\nbreak", "codex"),
        input("ok", "gpt"),
        json!({"name": "ok", "instructions": "x".repeat(MAX_INSTRUCTIONS_BYTES + 1), "harness": "codex", "channel_id": CHANNEL}).to_string(),
        json!({"name": "ok", "instructions": "", "harness": "codex", "channel_id": "not-a-uuid"}).to_string(),
        json!({"name": "ok", "instructions": "", "harness": "codex", "channel_id": CHANNEL, "extra": 1}).to_string(),
    ] {
        assert!(refused(bad.clone()).contains("invalid_agent_plan"), "{bad}");
    }
    assert!(parse_plan(&input(&"n".repeat(MAX_NAME_CHARS), "codex")).is_ok());
}

#[test]
fn duplicate_names_ignore_case_archived_agents_and_the_add_itself() {
    let (ada, bea) = (Keys::generate(), Keys::generate());
    let agents = vec![agent(&ada, "Reviewer"), agent(&bea, "builder")];
    let none = HashSet::new();
    assert!(name_taken(" reviewer ", &agents, &none, None));
    assert!(!name_taken("reviewer-2", &agents, &none, None));
    // An archived agent's name is free; the add's own identity never collides.
    let archived: HashSet<String> = [ada.public_key().to_hex()].into();
    assert!(!name_taken("REVIEWER", &agents, &archived, None));
    assert!(!name_taken(
        "Reviewer",
        &agents,
        &none,
        Some(ada.public_key())
    ));
    assert!(name_taken(
        "BUILDER",
        &agents,
        &none,
        Some(ada.public_key())
    ));
}

#[test]
fn only_listed_attested_agents_can_be_archived() {
    let (owner, gateway, ada, stranger) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let owned = channel_agents::Owned {
        agents: vec![agent(&ada, "Ada")],
        gateways: [gateway.public_key()].into(),
    };
    let refused = |key: &Keys| {
        owned_target(owner.public_key(), &owned, key.public_key())
            .unwrap_err()
            .to_string()
    };
    assert!(refused(&owner).contains("agent_is_owner"));
    assert!(refused(&gateway).contains("agent_is_gateway"));
    assert!(refused(&stranger).contains("agent_not_owned"));
    assert_eq!(
        owned_target(owner.public_key(), &owned, ada.public_key())
            .unwrap()
            .name,
        "Ada"
    );
}

#[test]
fn outcome_fails_only_when_the_agent_did_not_deploy() {
    assert!(outcome(&json!({"failed": []})).is_ok());
    let error = outcome(&json!({"failed": [{"name": "a", "error": "x"}]})).unwrap_err();
    assert!(error.to_string().contains("same --id"), "{error}");
}

/// One agent added on its own, against the relay and Sandbox manager
/// doubles the team import tests use: it joins the chosen channel, creates
/// no channel, leaves the team's journal alone, and a retry after a lost
/// deploy reply reuses the same identity, welcome thread and request.
#[tokio::test]
async fn add_seats_one_agent_without_a_team_channel_and_retries_the_same_identity() {
    let owner = Keys::generate();
    let manager_keys = Keys::generate();
    let fake: Shared = Arc::new(Mutex::new(Fake {
        manager: Some(manager_keys.clone()),
        channel_rows: channel_rows(
            &manager_keys,
            owner.public_key(),
            Uuid::parse_str(CHANNEL).unwrap(),
            "stream",
            "member",
            false,
            "member",
        )
        .to_vec(),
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
    let owner_hex = owner.public_key().to_hex();

    // An existing starter-style team, imported first.
    let team = team::parse_snapshot(&snapshot(), Some("dev")).unwrap();
    let options = team::Options {
        adopt_journal_manager: false,
        first_channel_only: false,
        keep_private: true,
        channel: None,
        model: None,
        journal_dir: directory.path().to_owned(),
        existing_channel: None,
    };
    team::import(&client, &manager, &team, options)
        .await
        .unwrap();
    let team_journal = Journal::path(
        directory.path(),
        "dev-Asgard",
        client.relay_url(),
        &owner_hex,
    );
    let team_bytes = std::fs::read(&team_journal).unwrap();
    let (creates_before, events_before, deploys_before) = {
        let fake = fake.lock().unwrap();
        let creates = fake
            .events
            .iter()
            .filter(|e| e.kind.as_u16() == 9007)
            .count();
        (creates, fake.events.len(), fake.deploys.len())
    };

    // First attempt: the manager's reply is lost.
    let id = Uuid::new_v4();
    let plan = parse_plan(&input("dev-reviewer", "codex")).unwrap();
    fake.lock().unwrap().lose_reply = true;
    let lost = commit(&client, &manager, id, &plan, directory.path())
        .await
        .unwrap();
    assert_eq!(lost["agents"][0]["deployed"], false);
    assert!(outcome(&lost).is_err());
    let path = journal_path(directory.path(), id, client.relay_url(), &owner_hex);
    let journal = Journal::load(&path).unwrap().unwrap();
    assert_eq!(journal.channel_id.unwrap().to_string(), CHANNEL);
    assert!(!journal.channel_created, "the add never creates a channel");
    let pubkey = journal.members[0].pubkey.clone();
    assert!(!earlier(Some(&journal), &plan).unwrap().unwrap().1);
    let (first_root, first_request) = {
        let fake = fake.lock().unwrap();
        assert_eq!(
            fake.events
                .iter()
                .filter(|e| e.kind.as_u16() == 9007)
                .count(),
            creates_before,
            "no team channel is created"
        );
        let new = &fake.events[events_before..];
        let join = new.iter().find(|e| e.kind.as_u16() == 9000).unwrap();
        assert_eq!(tag_value(join, "h"), Some(CHANNEL));
        assert_eq!(tag_value(join, "p"), Some(pubkey.as_str()));
        let grant = new.iter().find(|e| e.kind.as_u16() == 30180).unwrap();
        assert_eq!(grant.pubkey, owner.public_key());
        assert!(buzz_sdk::sharing::Grant::parse(grant).unwrap().enabled);
        let welcome = new.iter().find(|e| e.kind.as_u16() == 9).unwrap();
        assert_eq!(tag_value(welcome, "h"), Some(CHANNEL));
        assert!(
            welcome.content.starts_with("@dev-reviewer welcome. Reply"),
            "{}",
            welcome.content
        );
        let (event, payload) = &fake.deploys[deploys_before];
        assert_eq!(event.pubkey.to_hex(), pubkey);
        assert_eq!(
            payload["provider_config"]["sandbox"],
            json!({"channel_id": CHANNEL, "thread_root": welcome.id.to_hex()})
        );
        let env = &payload["agent"]["launch"]["policy_env"];
        assert_eq!(payload["agent"]["launch"]["command"], "codex-acp");
        assert_eq!(env["BUZZ_ACP_SYSTEM_PROMPT"], "Review pull requests.");
        assert!(
            env.get("BUZZ_ACP_TEAM_INSTRUCTIONS").is_none(),
            "no team section"
        );
        let opened = buzz_session_control::open_request(event, &manager_keys).unwrap();
        (welcome.id, opened.request.request_id)
    };

    // Retry: the same identity, welcome thread and request ID.
    fake.lock().unwrap().lose_reply = false;
    let events_retry = fake.lock().unwrap().events.len();
    let report = commit(&client, &manager, id, &plan, directory.path())
        .await
        .unwrap();
    assert_eq!(report["agents"][0]["deployed"], true);
    assert_eq!(report["agents"][0]["pubkey"], pubkey);
    assert_eq!(report["agents"][0]["harness"], "codex");
    assert_eq!(report["channel_id"], CHANNEL);
    assert!(outcome(&report).is_ok());
    {
        let fake = fake.lock().unwrap();
        let (event, payload) = fake.deploys.last().unwrap();
        let opened = buzz_session_control::open_request(event, &manager_keys).unwrap();
        assert_eq!(opened.request.request_id, first_request);
        assert_eq!(
            payload["provider_config"]["sandbox"]["thread_root"],
            first_root.to_hex()
        );
        // Only the saved welcome is reposted; nothing else is republished.
        let new: Vec<u16> = fake.events[events_retry..]
            .iter()
            .map(|e| e.kind.as_u16())
            .collect();
        assert_eq!(new, vec![9]);
        assert_eq!(fake.events.last().unwrap().id, first_root);
    }
    let journal = Journal::load(&path).unwrap().unwrap();
    assert_eq!(journal.members.len(), 1);
    assert_eq!(journal.members[0].pubkey, pubkey);
    assert!(earlier(Some(&journal), &plan).unwrap().unwrap().1);

    // The team's journal is untouched, and the catalog lists the new agent.
    assert_eq!(std::fs::read(&team_journal).unwrap(), team_bytes);
    let catalog = team::list_deployed(
        directory.path(),
        client.relay_url(),
        &owner_hex,
        &manager_keys.public_key().to_hex(),
    )
    .unwrap();
    assert!(catalog.contains(&json!({"name": "dev-reviewer", "pubkey": pubkey})));
    assert_eq!(catalog.len(), team.members.len() + 1);

    // A deployed add only reports again: it skips the relay checks, so here
    // it reaches the manager connection (which needs WSS). A new add ID runs
    // the checks first, and this relay double cannot answer them.
    let manager_hex = manager_keys.public_key().to_hex();
    let input_text = input("dev-reviewer", "codex");
    let again = add(&client, &manager_hex, id, &input_text, directory.path())
        .await
        .unwrap_err();
    assert!(again.to_string().contains("WSS relay"), "{again}");
    assert_eq!(
        error_json(&again)["agent_add"],
        json!({"outcome":"before_write","code":"invalid_manager"})
    );
    let fresh = add(
        &client,
        &manager_hex,
        Uuid::new_v4(),
        &input_text,
        directory.path(),
    )
    .await
    .unwrap_err();
    assert!(fresh.to_string().contains("agent_"), "{fresh}");

    // Another name or channel under the same ID is refused before any write.
    let deploys = fake.lock().unwrap().deploys.len();
    let events = fake.lock().unwrap().events.len();
    let renamed = parse_plan(&input("dev-other", "codex")).unwrap();
    let error = commit(&client, &manager, id, &renamed, directory.path())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("agent_add_differs"), "{error}");
    assert_eq!(
        error_json(&error)["agent_add"],
        json!({"outcome":"before_write","code":"agent_add_differs"})
    );
    assert!(earlier(Some(&journal), &renamed)
        .unwrap_err()
        .to_string()
        .contains("agent_add_differs"));
    let mut moved = plan.clone();
    moved.channel = Uuid::new_v4();
    let error = commit(&client, &manager, id, &moved, directory.path())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("agent_add_differs"), "{error}");
    // The importer checks this after the profile/listing phase. Only the
    // earlier journal check proves that this invocation has not written.
    assert_eq!(
        error_json(&error)["agent_add"],
        json!({"outcome":"unconfirmed"})
    );
    let early = earlier(Some(&journal), &moved).unwrap_err();
    assert!(early.to_string().contains("agent_add_differs"));
    assert_eq!(
        error_json(&early)["agent_add"],
        json!({"outcome":"before_write","code":"agent_add_differs"})
    );
    assert_eq!(fake.lock().unwrap().deploys.len(), deploys);
    assert_eq!(fake.lock().unwrap().events.len(), events);
    assert_eq!(Journal::load(&path).unwrap().unwrap().members.len(), 1);
}
