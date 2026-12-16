//! Real relay + production manager and harness, with only Kubernetes/model simulated.
use super::*;
use base64::Engine;

#[tokio::test]
#[ignore = "requires isolated local relay and built buzz-acp/buzz binaries"]
async fn two_gateways_deliver_a_teammate_hint_to_running_harness_and_reconnect_history() {
    let relay = std::env::var("BUZZ_MENTION_TEST_RELAY").unwrap();
    let url = url::Url::parse(&relay).unwrap();
    assert_eq!(url.scheme(), "ws");
    assert!(matches!(url.host_str(), Some("127.0.0.1" | "localhost")));
    let acp = PathBuf::from(std::env::var("BUZZ_SHARING_TEST_ACP").unwrap());
    let cli = PathBuf::from(std::env::var("BUZZ_SHARING_TEST_CLI").unwrap());
    assert!(acp.is_file() && cli.is_file());
    tokio::time::timeout(Duration::from_secs(100), journey(&relay, &acp, &cli))
        .await
        .expect("gateway hint journey timed out");
}

async fn journey(relay: &str, acp: &Path, cli: &Path) {
    let (owner, peer, agent) = (keys("33"), keys("44"), keys("22"));
    let channel = uuid::Uuid::new_v4();
    let cluster = sandbox_fake::Shared::default();
    let config = ManagerConfig::parse(&json!({"version":1,"shared_tasks":true,"checkpoint_bucket":"fixture-checkpoints","developers":{
        "dev":{"owner_pubkey":owner.public_key(),"namespace":NS,"profile_secret_arn":"arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/profile-AbCdEf"},
        "peer":{"owner_pubkey":peer.public_key(),"namespace":"buzz-agent-staging-peer","profile_secret_arn":"arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/peer/profile-AbCdEf"}}}).to_string()).unwrap();
    // Run the production daemon Secret writer against the existing fake API.
    // No real manager enrollment, cloud Pod, device or model service is implied.
    let secrets = crate::paseo::DaemonSecrets::new(
        sandbox_fake::client(&cluster),
        crate::paseo::RELAY_ENDPOINT,
        relay,
    )
    .unwrap();
    let mut gateways = Vec::new();
    for human in [&owner, &peer] {
        let developer = config.developer(&human.public_key()).unwrap();
        secrets.reserve_gateway(developer, None).await.unwrap();
        secrets
            .write(
                developer,
                &crate::profile::tests::valid(&developer.id, &developer.owner.to_hex()),
            )
            .await
            .unwrap();
        let encoded = cluster.lock().unwrap().secrets[&format!("paseo-daemon-{}", developer.id)]
            ["data"]["BUZZ_PRIVATE_KEY"]
            .as_str()
            .unwrap()
            .to_owned();
        let raw = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        gateways.push(Keys::parse(std::str::from_utf8(&raw).unwrap()).unwrap());
    }
    let (gateway, teammate) = (&gateways[0], &gateways[1]);
    let mut phone = NostrWsConnection::connect_authenticated(relay, &owner, None)
        .await
        .unwrap();
    for key in [
        peer.public_key(),
        keys("11").public_key(),
        gateway.public_key(),
        teammate.public_key(),
    ] {
        publish(
            &mut phone,
            EventBuilder::new(Kind::Custom(9030), "").tag(Tag::public_key(key)),
            &owner,
        )
        .await;
    }
    publish(
        &mut phone,
        buzz_sdk::build_create_channel(
            channel,
            &format!("gateway-hint-{channel}"),
            Some(buzz_sdk::Visibility::Private),
            Some(buzz_sdk::ChannelKind::Stream),
            None,
            None,
            false,
        )
        .unwrap(),
        &owner,
    )
    .await;
    for key in [
        peer.public_key(),
        gateway.public_key(),
        teammate.public_key(),
        agent.public_key(),
    ] {
        publish(
            &mut phone,
            buzz_sdk::build_add_member(channel, &key.to_hex(), None).unwrap(),
            &owner,
        )
        .await;
    }
    for (key, name) in [
        (&owner, "Ada"),
        (&peer, "Ben"),
        (gateway, "Ada (Paseo)"),
        (teammate, "Ben (Paseo)"),
    ] {
        let mut socket = NostrWsConnection::connect_authenticated(relay, key, None)
            .await
            .unwrap();
        publish(
            &mut socket,
            EventBuilder::new(
                Kind::Metadata,
                json!({"display_name":name,"name":name}).to_string(),
            ),
            key,
        )
        .await;
    }
    for (human, daemon) in [(&owner, gateway), (&peer, teammate)] {
        let mut socket = NostrWsConnection::connect_authenticated(relay, human, None)
            .await
            .unwrap();
        publish(
            &mut socket,
            buzz_sdk::gateway::Delegation::grant(
                daemon.public_key(),
                Timestamp::now().as_secs() + 3600,
                Timestamp::now().as_secs(),
            )
            .unwrap(),
            human,
        )
        .await;
    }
    let auth = buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap();
    let tag = buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap();
    let mut agent_socket = NostrWsConnection::connect_authenticated(relay, &agent, Some(&tag))
        .await
        .unwrap();
    publish(
        &mut agent_socket,
        EventBuilder::new(Kind::Metadata, "{}").tag(tag),
        &agent,
    )
    .await;
    publish(
        &mut phone,
        buzz_sdk::sharing::Grant::builder(agent.public_key(), channel, true).unwrap(),
        &owner,
    )
    .await;
    publish(
        &mut phone,
        EventBuilder::new(Kind::Custom(30177), "{}").tags([
            Tag::parse(["d", &agent.public_key().to_hex()]).unwrap(),
            Tag::parse(["runtime", "voltage.remote-workspace/sandbox"]).unwrap(),
        ]),
        &owner,
    )
    .await;
    Registration::new(owner.public_key(),agent.public_key(),json!({"relay_url":relay,"private_key_nsec":agent.secret_key().to_bech32().unwrap(),"auth_tag":auth,
        "launch":{"command":"codex-acp","args":[],"env":{},"policy_env":{"BUZZ_ACP_SESSION_POLICY":"thread"},"owner_pubkey":owner.public_key()}})).unwrap().save(sandbox_fake::client(&cluster),NS).await.unwrap();
    let manager = Arc::new(Manager::new(keys("11"),config,sandbox_fake::client(&cluster),crate::enroll::tests::offline(Default::default()).with_paseo(secrets))
        .with_sandbox_defaults(json!({"image":format!("example.invalid/agent@sha256:{}","a".repeat(64)),"pod_options":{"active_deadline_seconds":3600}}).as_object().unwrap().clone()));
    let cancel = CancellationToken::new();
    let server = {
        let (manager, cancel, relay) = (manager.clone(), cancel.clone(), relay.to_owned());
        tokio::spawn(async move {
            crate::serve::run_services(manager, &relay, None, true, cancel.cancelled()).await;
        })
    };
    wait_for(|| {
        cluster
            .lock()
            .unwrap()
            .secrets
            .values()
            .any(|s| s["data"]["inbox.json"].is_string())
    })
    .await;
    let mut first = NostrWsConnection::connect_authenticated(relay, gateway, None)
        .await
        .unwrap();
    let root = publish(
        &mut first,
        EventBuilder::new(Kind::Custom(9), "Start existing shared thread").tags([
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::public_key(agent.public_key()),
        ]),
        gateway,
    )
    .await;
    wait_for(|| cluster.lock().unwrap().sandboxes.len() == 1).await;
    let directory = tempfile::Builder::new()
        .prefix("buzz-gateway-hint-")
        .tempdir()
        .unwrap()
        .keep();
    std::fs::write(directory.join("hold-first-turn"), "").unwrap();
    eprintln!("Harness evidence: {}", directory.display());
    let mut second = NostrWsConnection::connect_authenticated(relay, teammate, None)
        .await
        .unwrap();
    let mut process = harness((acp, cli), &directory, relay, (&owner, &agent), &root, None);
    wait_for(|| directory.join("model-busy").is_file()).await;
    assert!(
        process.try_wait().unwrap().is_none(),
        "agent must already be running"
    );
    let marker = format!("SHARED_GATEWAY_HINT:{}", uuid::Uuid::new_v4());
    let hint = publish(
        &mut second,
        EventBuilder::new(Kind::Custom(9), &marker).tags([
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::public_key(agent.public_key()),
            Tag::parse(["e", &root.id.to_hex(), "", "root"]).unwrap(),
            Tag::parse(["e", &root.id.to_hex(), "", "reply"]).unwrap(),
        ]),
        teammate,
    )
    .await;
    assert!(
        directory.join("model-busy").is_file(),
        "hint must be published during the running model turn"
    );
    std::fs::write(directory.join("release-first-turn"), "").unwrap();
    let reply = wait_message(
        &mut first,
        channel,
        agent.public_key(),
        &format!("shared fixture received {marker}"),
    )
    .await;
    let captured = std::fs::read_to_string(directory.join("model-prompts.jsonl")).unwrap();
    let prompts: Vec<Value> = captured
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let hint_prompt = prompts
        .iter()
        .flat_map(|prompt| prompt["params"]["prompt"].as_array().unwrap())
        .filter_map(|block| block["text"].as_str())
        .find(|text| {
            text.lines()
                .any(|line| line == format!("Event ID: {}", hint.id))
        })
        .expect("hint must cross the actual ACP model boundary");
    assert!(hint_prompt
        .lines()
        .any(|line| line == format!("Content: {marker}")));
    assert!(
        hint_prompt
            .lines()
            .any(|line| line.starts_with("From: Ben (Paseo) (npub:")
                && line.contains(&format!("hex: {}", teammate.public_key()))),
        "actual signer and readable attribution reach the same model event block"
    );
    assert_eq!(
        std::fs::read_to_string(directory.join("model-turns")).unwrap(),
        "2"
    );
    assert_eq!(
        cluster.lock().unwrap().sandboxes.len(),
        1,
        "one fake Sandbox observed; process continuity is checked separately"
    );
    assert!(process.try_wait().unwrap().is_none());
    drop(first);
    drop(second);
    for key in [gateway, teammate] {
        let mut reconnected = NostrWsConnection::connect_authenticated(relay, key, None)
            .await
            .unwrap();
        let history = channel_events(&mut reconnected, channel).await;
        for expected in [&hint, &reply] {
            let actual = history
                .iter()
                .filter(|event| event.id == expected.id)
                .collect::<Vec<_>>();
            assert_eq!(actual.len(), 1, "one signed event after reconnect");
            actual[0].verify().unwrap();
            assert_eq!(actual[0].pubkey, expected.pubkey);
            assert!(actual[0]
                .tags
                .iter()
                .any(|tag| tag.as_slice().get(1) == Some(&root.id.to_hex())
                    && tag.as_slice().first().map(String::as_str) == Some("e")));
        }
        let output = Command::new(cli)
            .kill_on_drop(true)
            .args([
                "--format",
                "json",
                "messages",
                "thread",
                "--channel",
                &channel.to_string(),
                "--event",
                &root.id.to_hex(),
            ])
            .env_remove("BUZZ_AUTH_TAG")
            .env("BUZZ_PRIVATE_KEY", key.secret_key().to_secret_hex())
            .env("BUZZ_RELAY_URL", relay)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "CLI history: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let rows: Vec<Event> = serde_json::from_slice(&output.stdout).unwrap();
        assert!(rows
            .iter()
            .any(|event| event.id == hint.id && event.pubkey == teammate.public_key()));
        assert!(rows
            .iter()
            .any(|event| event.id == reply.id && event.pubkey == agent.public_key()));
    }
    eprintln!("PASS gateway-hint channel={channel} root={} hint={} hint_signer={} reply={} reply_signer={} gateway_owner={} gateway_peer={}",root.id,hint.id,teammate.public_key(),reply.id,agent.public_key(),gateway.public_key(),teammate.public_key());
    stop(process).await;
    cancel.cancel();
    tokio::time::timeout(BOUND, server).await.unwrap().unwrap();
}
