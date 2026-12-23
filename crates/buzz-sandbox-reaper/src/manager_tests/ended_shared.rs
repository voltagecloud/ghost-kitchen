//! A teammate's task never recovers an ended thread. The owner's or a live
//! delegated gateway's mention does (`mentions/tests/ended.rs`), and so does a
//! verified handoff or result between the owner's own agents.
use super::*;
use buzz_backend_kubernetes::lifecycle::{
    CHECKPOINT, ENDED_AT, ENDED_REASON, GENERATION, LIFECYCLE, LIFECYCLE_ENDED, RECOVERED_FROM,
};

/// An admitted shared task in a thread whose session ended gets the ordinary
/// `session_ended` refusal; the tombstone and its checkpoint stay for the
/// owner. Mutation: let the shared branch of `start_mention` request recovery
/// → the task restores the checkpoint and this test fails.
#[tokio::test]
async fn shared_tasks_never_recover_an_ended_thread() {
    let relay = Relay::start().await;
    let cluster = buzz_backend_kubernetes::sandbox_fake::Shared::default();
    let mut manager = super::super::manager();
    manager.client = buzz_backend_kubernetes::sandbox_fake::client(&cluster);
    manager.config.shared_tasks = true;
    manager.defaults = std::sync::Arc::new(
        json!({"image": format!("example.invalid/agent@sha256:{}", "a".repeat(64)),
        "pod_options": {"active_deadline_seconds": 3600}})
        .as_object()
        .unwrap()
        .clone(),
    );
    crate::mobile_launch::Registration::new(
        owner().public_key(),
        agent().public_key(),
        json!({"relay_url": relay.url,
            "private_key_nsec": agent().secret_key().to_bech32().unwrap(),
            "auth_tag": tag(&owner(), &agent(), ""),
            "launch": {"command": "codex-acp", "args": [], "env": {},
                "owner_pubkey": owner().public_key()}}),
    )
    .unwrap()
    .save(manager.client.clone(), NAMESPACE)
    .await
    .unwrap();
    let channel = uuid::Uuid::new_v4();
    let created = Timestamp::now().as_secs() - 100;
    let mention = |signer: &Keys, root: Option<&Event>| {
        let mut tags = vec![
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::public_key(agent().public_key()),
        ];
        if let Some(root) = root {
            tags.push(Tag::parse(["e", &root.id.to_hex(), "", "root"]).unwrap());
        }
        event(signer, 9, tags, "@agent task", Timestamp::now().as_secs())
    };
    let root = mention(&owner(), None);
    let started = manager
        .start_mention(
            owner().public_key(),
            agent().public_key(),
            &relay.url,
            &root,
            None,
        )
        .await;
    assert_eq!(started["ok"], true, "{started}");
    let generation = {
        let mut state = cluster.lock().unwrap();
        let sandbox = state.sandboxes.values_mut().next().unwrap();
        let generation = sandbox["metadata"]["annotations"][GENERATION].clone();
        let key = format!(
            "dev/{}/6f9619ff-8b86-d011-b42d-00cf4fc964ff.tar.gz",
            generation.as_str().unwrap()
        );
        sandbox["spec"]["operatingMode"] = json!("Suspended");
        let annotations = &mut sandbox["metadata"]["annotations"];
        annotations[LIFECYCLE] = json!(LIFECYCLE_ENDED);
        annotations[ENDED_REASON] = json!("completed");
        // Ended well before the task, so only the branch keeps it ended.
        annotations[ENDED_AT] = json!(chrono::DateTime::from_timestamp(created as i64, 0)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
        annotations[CHECKPOINT] = json!(key);
        state.pods.clear();
        generation
    };

    // The relay state under which the stranger's task is admitted.
    let auth = buzz_sdk::nip_oa::parse_auth_tag(&tag(&owner(), &agent(), "")).unwrap();
    let mut events = vec![event(&agent(), 0, vec![auth], "{}", created)];
    for key in [&owner(), &stranger()] {
        events.push(event(key, 0, vec![], "{}", created));
    }
    events.push(
        buzz_sdk::sharing::Grant::builder(agent().public_key(), channel, true)
            .unwrap()
            .custom_created_at(Timestamp::from(created))
            .sign_with_keys(&owner())
            .unwrap(),
    );
    let mut roster = vec![Tag::parse(["d", &channel.to_string()]).unwrap()];
    let mut humans = vec![];
    for (key, role) in [
        (owner().public_key(), "member"),
        (stranger().public_key(), "member"),
        (agent().public_key(), "bot"),
    ] {
        roster.push(Tag::parse(["p", &key.to_hex(), "", role]).unwrap());
        if role == "member" {
            humans.push(Tag::parse(["member", &key.to_hex(), role]).unwrap());
        }
    }
    events.push(event(&manager_keys(), 39002, roster, "", created));
    events.push(event(&manager_keys(), 13534, humans, "", created));
    events.push(event(
        &manager_keys(),
        39000,
        vec![
            Tag::parse(["d", &channel.to_string()]).unwrap(),
            Tag::parse(["t", "stream"]).unwrap(),
        ],
        "",
        created,
    ));
    let task = mention(&stranger(), Some(&root));
    events.extend([root.clone(), task.clone()]);
    *relay.events.lock().unwrap() = events;

    let refused = tokio::time::timeout(
        Duration::from_secs(10),
        manager.start_mention(
            owner().public_key(),
            agent().public_key(),
            &relay.url,
            &task,
            None,
        ),
    )
    .await
    .unwrap();
    assert_eq!(refused["code"], "session_ended", "{refused}");
    let state = cluster.lock().unwrap();
    let sandbox = state.sandboxes.values().next().unwrap();
    assert_eq!(
        sandbox["metadata"]["annotations"][LIFECYCLE],
        LIFECYCLE_ENDED
    );
    assert_eq!(sandbox["metadata"]["annotations"][GENERATION], generation);
    assert!(!state.secrets.keys().any(|name| name.ends_with("-recovery")));
}

/// How the addressed agent's session stands when a trigger arrives.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stands {
    /// Tombstoned this many seconds after the trigger was sent.
    Ended(&'static str, i64),
    /// Its process or Pod is gone and the reaper has not recorded that yet.
    Exited,
}

/// The coordinator and the worker are the owner's, in a shared channel, and
/// both started with full credentials. Mutations: give a result `Recovers::No`
/// -> its rows get `session_ended`; judge a result as a new managed start ->
/// they get `deny_only_unconfigured`; drop `unless_stopped` -> the stopped
/// rows recover.
#[tokio::test]
async fn an_owners_agents_restore_each_others_ended_sessions() {
    use buzz_sdk::sharing::task;
    for to_coordinator in [true, false] {
        for stands in [
            Stands::Ended("completed", -3600),
            // It ended while the trigger was on its way.
            Stands::Ended("completed", 1),
            Stands::Ended("lost", -5),
            Stands::Ended("stopped", -3600),
            Stands::Exited,
        ] {
            let row = format!("to coordinator: {to_coordinator}, {stands:?}");
            let Setup {
                relay,
                cluster,
                manager,
                developer,
                channel,
                mut initial,
                ..
            } = setup().await;
            let deny = Arc::new(super::super::deny_only::FakeRelay::default());
            let manager = manager.with_deny_relay(deny.clone()).with_sandbox_defaults(
                json!({"image": format!("example.invalid/agent@sha256:{}", "a".repeat(64)),
                    "pod_options": {"active_deadline_seconds": 3600}})
                .as_object()
                .unwrap()
                .clone(),
            );
            let (coordinator, worker) = (other_agent(), agent());
            let now = Timestamp::now().as_secs();
            let auth = buzz_sdk::nip_oa::parse_auth_tag(&tag(&owner(), &coordinator, "")).unwrap();
            initial.push(event(&coordinator, 0, vec![auth], "{}", now - 100));
            for persona in [&coordinator, &worker] {
                deny.share(persona.public_key(), channel, true);
                crate::mobile_launch::Registration::new(
                    owner().public_key(),
                    persona.public_key(),
                    json!({"relay_url": relay.url,
                        "launch": {"command": "codex-acp", "args": [], "env": {},
                            "owner_pubkey": owner().public_key()},
                        "private_key_nsec": persona.secret_key().to_bech32().unwrap(),
                        "auth_tag": tag(&owner(), persona, "")}),
                )
                .unwrap()
                .save(manager.client.clone(), NAMESPACE)
                .await
                .unwrap();
            }
            let start = async |target: &Keys, trigger: &Event| {
                relay.events.lock().unwrap().push(trigger.clone());
                *relay.reader.lock().unwrap() = target.public_key();
                manager
                    .start_mention(
                        owner().public_key(),
                        target.public_key(),
                        &relay.url,
                        trigger,
                        None,
                    )
                    .await
            };
            relay.events.lock().unwrap().extend(initial);
            let root = event(
                &owner(),
                9,
                vec![
                    Tag::parse(["h", &channel.to_string()]).unwrap(),
                    Tag::public_key(coordinator.public_key()),
                ],
                "delegate",
                now - 2,
            );
            let started = start(&coordinator, &root).await;
            assert_eq!(started["ok"], true, "{row}: {started}");
            let coordinator_box = cluster
                .lock()
                .unwrap()
                .sandboxes
                .keys()
                .next()
                .unwrap()
                .clone();
            let pod = {
                let state = cluster.lock().unwrap();
                let secret = state.sandboxes[&coordinator_box]["spec"]["podTemplate"]["spec"]
                    ["containers"][0]["envFrom"][0]["secretRef"]["name"]
                    .as_str()
                    .unwrap();
                let raw = base64::engine::general_purpose::STANDARD
                    .decode(
                        state.secrets[secret]["data"]["BUZZ_CODER_SECRET"]
                            .as_str()
                            .unwrap(),
                    )
                    .unwrap();
                Keys::parse(std::str::from_utf8(&raw).unwrap()).unwrap()
            };
            let handoff = |text: &str| {
                let handoff = task::handoff(
                    &root,
                    coordinator.public_key(),
                    worker.public_key(),
                    text,
                    now,
                )
                .unwrap()
                .sign_with_keys(&coordinator)
                .unwrap();
                task::bind_session(handoff, &coordinator, &pod).unwrap()
            };
            let first = handoff("review");
            let started = start(&worker, &first).await;
            assert_eq!(started["ok"], true, "{row}: {started}");
            let worker_box = cluster
                .lock()
                .unwrap()
                .sandboxes
                .keys()
                .find(|name| **name != coordinator_box)
                .unwrap()
                .clone();

            let (target, name, trigger) = if to_coordinator {
                let result = task::complete(
                    &first,
                    worker.public_key(),
                    "reviewed",
                    task::Completion::Reported,
                    false,
                    now,
                )
                .unwrap()
                .sign_with_keys(&worker)
                .unwrap();
                (&coordinator, &coordinator_box, result)
            } else {
                (&worker, &worker_box, handoff("review again"))
            };
            let before = {
                let mut state = cluster.lock().unwrap();
                match stands {
                    Stands::Ended(reason, after) => {
                        let sandbox = state.sandboxes.get_mut(name).unwrap();
                        sandbox["spec"]["operatingMode"] = json!("Suspended");
                        let annotations = &mut sandbox["metadata"]["annotations"];
                        let generation = annotations[GENERATION].as_str().unwrap().to_owned();
                        annotations[LIFECYCLE] = json!(LIFECYCLE_ENDED);
                        annotations[ENDED_REASON] = json!(reason);
                        let at = trigger.created_at.as_secs() as i64 + after;
                        annotations[ENDED_AT] = json!(chrono::DateTime::from_timestamp(at, 0)
                            .unwrap()
                            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
                        annotations[CHECKPOINT] = json!(format!(
                            "dev/{generation}/6f9619ff-8b86-d011-b42d-00cf4fc964ff.tar.gz"
                        ));
                        state.pods.remove(name);
                    }
                    // The fake sets one container status for every Pod, and a
                    // handoff needs its sender's session alive.
                    Stands::Exited if to_coordinator => {
                        state.container_status =
                            Some(json!({"state": {"terminated": {"exitCode": 0}}}));
                    }
                    Stands::Exited => {
                        state.pods.remove(name);
                    }
                }
                state.sandboxes[name].clone()
            };
            let result = start(target, &trigger).await;
            let after = cluster.lock().unwrap().sandboxes[name].clone();
            match stands {
                Stands::Ended("stopped", _) => {
                    assert_eq!(result["code"], "session_ended", "{row}: {result}");
                    assert!(result.get("restoring").is_none(), "{row}: {result}");
                    assert_eq!(after, before, "{row}");
                }
                Stands::Ended(..) => {
                    assert_eq!(result["ok"], true, "{row}: {result}");
                    let annotations = &after["metadata"]["annotations"];
                    assert!(annotations.get(LIFECYCLE).is_none(), "{row}");
                    assert_eq!(
                        annotations[RECOVERED_FROM], before["metadata"]["annotations"][GENERATION],
                        "{row}"
                    );
                    let account = |sandbox: &Value| {
                        sandbox["spec"]["podTemplate"]["spec"]["serviceAccountName"].clone()
                    };
                    assert_eq!(account(&after), account(&before), "{row}");
                }
                Stands::Exited => {
                    assert_eq!(result["restoring"], true, "{row}: {result}");
                    assert_eq!(after, before, "{row}");
                }
            }

            // A thread counts as full only with a session, none of them deny-only.
            let full = async |developer: &crate::manager::Developer, root: &str| {
                crate::deny_only::thread_ran_full(
                    &manager.client,
                    developer,
                    target.public_key(),
                    &channel.to_string(),
                    root,
                )
                .await
                .unwrap()
            };
            assert!(full(&developer, &root.id.to_hex()).await, "{row}");
            assert!(!full(&developer, &"0".repeat(64)).await, "{row}");
        }
    }
}
