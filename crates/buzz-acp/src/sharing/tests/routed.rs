use super::*;
use crate::config::{BoundSession, RespondTo};
use buzz_sdk::sharing::task;

#[tokio::test]
async fn owner_account_checks_a_bound_handoff_at_the_listener_and_again_at_dispatch() {
    let directory = tempfile::tempdir().unwrap();
    let manager = Keys::generate();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let (fixture, _) = fixture(url.clone(), manager.public_key(), directory.path().into());
    let owner = Keys::generate();
    let sender = Keys::generate();
    let worker = fixture.keys.public_key();
    let channel = fixture.scope.channel;
    let root = EventBuilder::new(Kind::Custom(9), "task")
        .tags([
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::public_key(sender.public_key()),
        ])
        .sign_with_keys(&owner)
        .unwrap();
    let now = Timestamp::now().as_secs();
    let plain = task::handoff(&root, sender.public_key(), worker, "code", now)
        .unwrap()
        .sign_with_keys(&sender)
        .unwrap();
    let signed = task::bind_session(plain.clone(), &sender, &Keys::generate()).unwrap();
    let mut config = crate::build_mcp_servers_tests::test_config();
    config.keys = fixture.keys.clone();
    config.relay_url = url;
    config.bound_session = Some(BoundSession::Thread {
        channel_id: channel,
        thread_root: root.id.to_hex(),
    });
    config.respond_to = RespondTo::Owner;
    config.account_continuation = true;
    let mut rest = fixture.rest;
    rest.auth_tag_json = Some(buzz_sdk::nip_oa::compute_auth_tag(&owner, &worker, "").unwrap());
    let lookup = |name: &str| match name {
        "BUZZ_CODER_MANAGER" => Some(manager.public_key().to_hex()),
        "BUZZ_CODER_SECRET" => Some("pod-private".into()),
        _ => None,
    };
    let mut client = Client::with_env(&config, &rest, lookup).unwrap().unwrap();
    client.outbox = fixture.outbox;
    client.wake_receipt_path = fixture.wake_receipt_path;
    assert!(!client.accepts(&plain));
    assert!(client.accepts(&signed));
    let teammate = EventBuilder::new(Kind::Custom(9), "work")
        .tags([
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::public_key(worker),
            Tag::parse(["e", &root.id.to_hex(), "", "root"]).unwrap(),
        ])
        .sign_with_keys(&Keys::generate())
        .unwrap();
    assert!(!client.accepts(&teammate));
    let review = task::handoff(&signed, worker, sender.public_key(), "review", now)
        .unwrap()
        .sign_with_keys(&client.keys)
        .unwrap();
    let answer = task::complete(
        &review,
        sender.public_key(),
        "done",
        task::Completion::Reported,
        false,
        now,
    )
    .unwrap()
    .sign_with_keys(&sender)
    .unwrap();
    assert!(client.accepts(&answer));
    let human = owner.public_key();
    for response in [
        json!({"human":human}),
        json!({"owner_handoff":true}),
        json!({"human":human,"owner_handoff":false}),
        json!({"human":worker,"owner_handoff":true}),
    ] {
        assert!(matches!(
            client.approved(&answer, &response),
            Ok(Admission::Refused(_))
        ));
    }
    assert!(Client::with_env(&config, &rest, |_| None)
        .unwrap()
        .is_none());
    assert!(Client::with_env(&config, &rest, |name| {
        if name == crate::job_env::SCOPE {
            Some("job".into())
        } else {
            lookup(name)
        }
    })
    .unwrap()
    .is_none());
    config.deny_only = true;
    assert!(Client::with_env(&config, &rest, lookup).unwrap().is_none());
    config.deny_only = false;
    config.account_continuation = false;
    assert!(Client::with_env(&config, &rest, lookup).unwrap().is_none());

    let requests = Arc::new(Mutex::new(Vec::new()));
    let server = admission_server(
        listener,
        manager,
        requests.clone(),
        3,
        move |attempt| json!({"ok":true, "human":human, "owner_handoff":attempt < 2}),
    );
    let (rest, rest_server) =
        crate::author_gate_tests::nip11_server(json!({"self":client.manager})).await;
    let channels = crate::pool::ChannelInfoResolver::new(
        std::collections::HashMap::from([(
            channel,
            crate::relay::ChannelInfo {
                name: "shared".into(),
                channel_type: "stream".into(),
                description: None,
            },
        )]),
        rest.clone(),
    );
    let mut gate = crate::InboundAuthorGate::connect(&rest, &worker.to_hex(), "owner-route").await;
    let client = Arc::new(client);
    gate.enable_sharing(Some(client.clone()));
    let admitted = crate::authorize_normal_listener_event(
        &mut gate,
        crate::relay::BuzzEvent {
            channel_id: channel,
            connection_generation: 0,
            event: signed.clone(),
        },
        &RespondTo::Owner,
        &Default::default(),
        &crate::OwnerCache::new(Some(human.to_hex())),
        &channels,
        &rest,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(admitted.into_parts().1, sender.public_key().to_hex());
    let mut ctx = crate::pool::tests::make_prompt_context_no_owner();
    ctx.sharing = Some(client);
    ctx.agent_owner_pubkey = Some(human);
    use crate::pool::{dispatch_admission, DispatchAdmission};
    assert!(matches!(
        dispatch_admission(&ctx, &signed).await,
        DispatchAdmission::Allowed
    ));
    assert!(matches!(
        dispatch_admission(&ctx, &answer).await,
        DispatchAdmission::Refused(_)
    ));
    server.await.unwrap();
    rest_server.abort();
    assert_eq!(requests.lock().unwrap().len(), 3);
}

/// Answers NIP-11 with `relay` as the signer and every query with no events,
/// so the gateway check runs and finds no delegation.
async fn relay_without_gateways(
    relay: PublicKey,
) -> (crate::relay::RestClient, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let (mut head, mut length) = (String::new(), 0);
            loop {
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                head.push_str(&line);
            }
            stream.read_exact(&mut vec![0; length]).await.unwrap();
            let body = if head.starts_with("POST") {
                "[]".into()
            } else {
                json!({ "self": relay }).to_string()
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let rest = crate::relay::RestClient {
        http: reqwest::Client::new(),
        base_url,
        keys: Keys::generate(),
        auth_tag_json: None,
    };
    (rest, server)
}

/// A thread-bound Sandbox on a routed account, with and without the parent
/// Pod's handoff credentials. The owner's own message that starts a thread
/// reaches one prompt batch. A teammate's mention, and workflow tags signed by
/// a key other than the relay, are never queued, fail the dispatch recheck,
/// and never reach the manager.
#[tokio::test]
async fn routed_owner_account_queues_an_owner_thread_start_once_and_denies_others() {
    let owner = Keys::generate();
    let agent = Keys::generate();
    let relay = Keys::generate().public_key();
    let manager = Keys::generate().public_key();
    let channel = uuid::Uuid::new_v4();
    let worker = agent.public_key();
    let addressed = [
        Tag::parse(["h", &channel.to_string()]).unwrap(),
        Tag::public_key(worker),
    ];
    let workflow = [
        Tag::parse(["buzz:workflow", "true"]).unwrap(),
        Tag::parse(["buzz:workflow-owner", &owner.public_key().to_hex()]).unwrap(),
        Tag::parse(["buzz:workflow-mention", &worker.to_hex()]).unwrap(),
    ];
    let message = |signer: &Keys, extra: &[Tag]| {
        EventBuilder::new(Kind::Custom(9), "synthetic task")
            .tags(addressed.iter().chain(extra).cloned())
            .sign_with_keys(signer)
            .unwrap()
    };
    let cases = [
        ("owner", message(&owner, &[]), true),
        (
            "forged workflow",
            message(&Keys::generate(), &workflow),
            false,
        ),
        ("teammate", message(&Keys::generate(), &[]), false),
    ];

    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", socket.local_addr().unwrap());
    let (rest, server) = relay_without_gateways(relay).await;
    let channels = crate::pool::ChannelInfoResolver::new(
        std::collections::HashMap::from([(
            channel,
            crate::relay::ChannelInfo {
                name: "shared".into(),
                channel_type: "stream".into(),
                description: None,
            },
        )]),
        rest.clone(),
    );
    let owner_cache = crate::OwnerCache::new(Some(owner.public_key().to_hex()));

    for handoff_credentials in [true, false] {
        for (name, event, delivered) in &cases {
            let case = format!("{name}, handoff credentials: {handoff_credentials}");
            let directory = tempfile::tempdir().unwrap();
            let mut config = crate::build_mcp_servers_tests::test_config();
            config.keys = agent.clone();
            config.relay_url = url.clone();
            config.bound_session = Some(BoundSession::Thread {
                channel_id: channel,
                thread_root: event.id.to_hex(),
            });
            config.respond_to = RespondTo::Owner;
            config.subscribe_mode = crate::config::SubscribeMode::Mentions;
            config.session_policy = crate::scope::SessionPolicy::Thread;
            config.account_continuation = true;
            assert_eq!(config.sharing_manager, None);
            let mut auth = rest.clone();
            auth.auth_tag_json =
                Some(buzz_sdk::nip_oa::compute_auth_tag(&owner, &worker, "").unwrap());
            let sharing = Client::with_env(&config, &auth, |name| match name {
                "BUZZ_CODER_MANAGER" if handoff_credentials => Some(manager.to_hex()),
                "BUZZ_CODER_SECRET" if handoff_credentials => Some("synthetic".into()),
                _ => None,
            })
            .unwrap()
            .map(|mut client| {
                client.outbox = Arc::new(Mutex::new(notices::Outbox::new(directory.path().into())));
                client.wake_receipt_path = notices::wake_receipt_path_for(directory.path());
                Arc::new(client)
            });
            assert_eq!(sharing.is_some(), handoff_credentials, "{case}");
            let gateways = crate::gateway_access_for(
                &config,
                Some(&owner.public_key().to_hex()),
                rest.clone(),
            );
            assert!(gateways.is_some(), "{case}");
            let mut gate =
                crate::InboundAuthorGate::connect(&rest, &worker.to_hex(), "routed").await;
            gate.enable_sharing(sharing.clone());
            gate.enable_gateways(gateways.clone());

            let mut queue = crate::queue::EventQueue::new(crate::config::DedupMode::Queue);
            let authorized = crate::authorize_normal_listener_event(
                &mut gate,
                crate::relay::BuzzEvent {
                    channel_id: channel,
                    connection_generation: 0,
                    event: event.clone(),
                },
                &config.respond_to,
                &config.respond_to_allowlist,
                &owner_cache,
                &channels,
                &rest,
            )
            .await
            .unwrap();
            assert_eq!(authorized.is_some(), *delivered, "listener: {case}");
            if let Some(authorized) = authorized {
                let queued = crate::admit_to_queue(
                    authorized,
                    &crate::startup_subscription_rules(&config).unwrap(),
                    &worker.to_hex(),
                    &config,
                    &rest,
                    &channels,
                    sharing.as_ref(),
                    &mut Default::default(),
                    &gate,
                    None,
                    &mut queue,
                )
                .await;
                assert!(queued.is_some(), "queue: {case}");
            }

            let mut ctx = crate::pool::tests::make_prompt_context_no_owner();
            ctx.agent_owner_pubkey = Some(owner.public_key());
            ctx.sharing = sharing;
            ctx.gateways = gateways;
            use crate::pool::{dispatch_admission, DispatchAdmission};
            let dispatch = dispatch_admission(&ctx, event).await;
            assert_eq!(
                matches!(dispatch, DispatchAdmission::Allowed),
                *delivered,
                "dispatch: {case}"
            );
            assert!(
                !matches!(dispatch, DispatchAdmission::Retry(_)),
                "dispatch must decide, not retry: {case}"
            );

            let batch = queue.flush_next();
            assert_eq!(batch.is_some(), *delivered, "batch: {case}");
            if let Some(mut batch) = batch {
                assert_eq!(crate::pool::dispatch_refusal(&ctx, &mut batch).await, None);
                assert_eq!(batch.events.len(), 1, "{case}");
                assert_eq!(batch.events[0].event.id, event.id, "{case}");
                queue.mark_complete(batch.scope.clone());
                assert!(
                    queue.flush_next().is_none(),
                    "one delivery, one batch: {case}"
                );
            }
        }
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(100), socket.accept())
            .await
            .is_err(),
        "no case may consult the manager"
    );
    server.abort();
}
