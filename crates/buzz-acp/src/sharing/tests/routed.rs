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
