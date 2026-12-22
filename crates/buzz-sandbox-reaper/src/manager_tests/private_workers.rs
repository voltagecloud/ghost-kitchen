//! Exercise the production admission-to-launch boundary, before any provider effect.
use super::*;

fn private_manager() -> Manager {
    let mut value = config_json(&[("dev", &owner())]);
    let agent = agent().public_key().to_hex();
    value["shared_tasks"] = true.into();
    value["private_workers"] = json!({agent.clone(): {
        "channel_id":"0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10",
        "relay_url":"wss://relay.example.invalid",
        "profile_secret_arn":format!("arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/silverbullet/agent/{agent}-AbCdEf"),
        "service_account":format!("silverbullet-{}", &agent[..12])
    }});
    Manager::new(
        manager_keys(),
        ManagerConfig::parse(&value.to_string()).unwrap(),
        buzz_backend_kubernetes::sandbox_fake::client(&Default::default()),
        crate::enroll::tests::offline(Default::default()),
    )
}

#[tokio::test]
async fn private_worker_wrong_channel_refuses_before_provider_effects() {
    let manager = private_manager();
    let mut sent = Sent::deploy();
    sent.payload["provider_config"]["sandbox"]["channel_id"] =
        uuid::Uuid::new_v4().to_string().into();
    let Admission::Start { job, .. } = manager.admit(&sent.event(), now()) else {
        panic!("not admitted")
    };
    assert_eq!(
        job.work.run(&manager).await["code"],
        "private_worker_denied"
    );
}

#[tokio::test]
async fn private_worker_relay_is_pinned_before_any_network_read() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let manager = private_manager();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let server = {
        let connections = connections.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                use tokio::io::AsyncWriteExt;
                connections.fetch_add(1, Ordering::SeqCst);
                let _ = stream
                    .write_all(b"HTTP/1.1 500 Error\r\nContent-Length: 0\r\n\r\n")
                    .await;
            }
        })
    };
    let mut sent = Sent::deploy();
    sent.payload["agent"]["relay_url"] = format!("ws://{address}").into();
    let Admission::Start { job, .. } = manager.admit(&sent.event(), now()) else {
        panic!("not admitted")
    };
    assert_eq!(
        job.work.run(&manager).await["code"],
        "private_worker_denied"
    );
    assert_eq!(connections.load(Ordering::SeqCst), 0);
    server.abort();
}

#[tokio::test]
async fn private_worker_cannot_accept_shared_tasks_even_when_globally_enabled() {
    let manager = private_manager();
    let trigger = EventBuilder::new(Kind::Custom(9), "synthetic")
        .sign_with_keys(&owner())
        .unwrap();
    let request = crate::shared_tasks::Request {
        relay_url: "wss://relay.example.invalid".into(),
        trigger,
        turn_running: false,
    };
    let result = manager
        .admit_shared(
            owner().public_key(),
            agent().public_key(),
            NAMESPACE,
            &request,
        )
        .await;
    assert_eq!(result["code"], "shared_task_denied");
}

#[test]
fn populated_operator_config_requires_every_private_worker_field() {
    let key = agent().public_key().to_hex();
    let mut value = config_json(&[("dev", &owner())]);
    value["private_workers"] = json!({key.clone(): {
        "channel_id":"0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10",
        "relay_url":"wss://relay.example.invalid",
        "profile_secret_arn":format!("arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/silverbullet/agent/{key}-AbCdEf"),
        "service_account":format!("silverbullet-{}", &key[..12])
    }});
    let parsed = ManagerConfig::parse(&value.to_string()).unwrap();
    assert_eq!(
        parsed.private_workers[&agent().public_key()].relay_url,
        "wss://relay.example.invalid"
    );
    for field in [
        "channel_id",
        "relay_url",
        "profile_secret_arn",
        "service_account",
    ] {
        let mut incomplete = value.clone();
        incomplete["private_workers"][&key]
            .as_object_mut()
            .unwrap()
            .remove(field);
        assert!(
            ManagerConfig::parse(&incomplete.to_string()).is_err(),
            "missing {field}"
        );
    }
}
