use super::*;
use crate::enroll::tests::daemon_secrets;
use buzz_backend_kubernetes::sandbox_fake;
use http::{Method, Request};
use kube::client::Body;
use std::sync::Arc;

const RESERVATION: &str = "paseo-daemon-dev";
const ACTIVE: &str = "paseo-daemon-dev";
const RELAY: &str = "wss://relay.example.invalid";

fn developer() -> Developer {
    Developer {
        id: "dev".into(),
        owner: Keys::generate().public_key(),
        namespace: "buzz-agent-staging-dev".into(),
        region: "us-west-2".into(),
        deny_only: None,
        job_controller: None,
        staging_test: None,
        profile_secret_arn: "profile-dev".into(),
    }
}

fn profile(developer: &Developer) -> Value {
    crate::profile::tests::valid(&developer.id, &developer.owner.to_hex())
}

/// Both clients must observe absence and issue a create before either write wins.
fn racing_secrets(cluster: &sandbox_fake::Shared) -> (DaemonSecrets, DaemonSecrets) {
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let puts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let client = sandbox_fake::client(cluster);
    let client = kube::Client::new(
        tower::service_fn(move |request: Request<Body>| {
            let client = client.clone();
            let barrier = barrier.clone();
            let puts = puts.clone();
            async move {
                if request.method() == Method::POST
                    || (request.method() == Method::PUT
                        && puts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2)
                {
                    tokio::time::timeout(std::time::Duration::from_secs(3), barrier.wait())
                        .await
                        .expect("both writers must attempt to create");
                }
                client.send(request).await
            }
        }),
        "agents",
    );
    let secrets = || DaemonSecrets::new(client.clone(), RELAY_ENDPOINT, RELAY).unwrap();
    (secrets(), secrets())
}

#[tokio::test]
async fn simultaneous_operators_and_enrollments_adopt_the_committed_identity() {
    let cluster = sandbox_fake::Shared::default();
    let developer = developer();
    let (a, b) = racing_secrets(&cluster);
    let (first, second) = tokio::join!(
        a.reserve_gateway(&developer, None),
        b.reserve_gateway(&developer, None)
    );
    let key = first.unwrap();
    assert_eq!(key, second.unwrap());
    let before = cluster.lock().unwrap().secrets.clone();
    assert_eq!(before.len(), 1);
    assert_eq!(
        before[RESERVATION]["metadata"]["annotations"][STATE_ANNOTATION],
        RESERVED
    );
    assert_eq!(before[RESERVATION]["data"].as_object().unwrap().len(), 1);
    assert_eq!(a.status(&developer).await.unwrap(), (true, None));
    daemon_secrets(&cluster)
        .refresh_agents(&developer)
        .await
        .unwrap();
    assert_eq!(
        cluster.lock().unwrap().secrets[RESERVATION]["data"],
        before[RESERVATION]["data"]
    );
    let keys = a
        .gateway_keys(&[(developer.owner, developer.clone())])
        .await
        .unwrap();
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].key, key);
    assert_eq!(keys[0].owner, developer.owner);

    let profile = profile(&developer);
    let (one, two) = tokio::join!(a.write(&developer, &profile), b.write(&developer, &profile));
    let one = one.unwrap();
    assert_eq!(
        one,
        two.unwrap(),
        "the loser preserves the winner's pairing"
    );
    assert_eq!(one["gateway_pubkey"], key.to_hex());
    assert_eq!(a.status(&developer).await.unwrap(), (true, Some(one)));
    assert_eq!(a.reserve_gateway(&developer, None).await.unwrap(), key);
    let stored = cluster.lock().unwrap().secrets[RESERVATION].clone();
    assert_eq!(
        stored["data"][GATEWAY_KEY],
        before[RESERVATION]["data"][GATEWAY_KEY]
    );
    assert_eq!(
        stored["metadata"]["annotations"][STATE_ANNOTATION],
        super::ACTIVE
    );
}

#[tokio::test]
async fn simultaneous_operators_for_different_owners_cannot_claim_the_same_developer() {
    let cluster = sandbox_fake::Shared::default();
    let (a, b) = racing_secrets(&cluster);
    let first = developer();
    let second = Developer {
        owner: Keys::generate().public_key(),
        ..first.clone()
    };
    let (one, two) = tokio::join!(
        a.reserve_gateway(&first, None),
        b.reserve_gateway(&second, None)
    );
    let (winner, key, loser, error) = match (one, two) {
        (Ok(key), Err(error)) => (first, key, second, error),
        (Err(error), Ok(key)) => (second, key, first, error),
        _ => panic!("only one owner can reserve the gateway"),
    };
    assert_eq!(error, Failed(RefusalCode::GatewayBindingMismatch));
    assert_eq!(a.reserve_gateway(&winner, None).await.unwrap(), key);
    assert_reassigned(&a, &loser, Failed(RefusalCode::GatewayBindingMismatch)).await;
    assert_eq!(
        cluster.lock().unwrap().secrets[ACTIVE]["metadata"]["annotations"][STATE_ANNOTATION],
        RESERVED
    );

    daemon_secrets(&cluster)
        .write(&winner, &profile(&winner))
        .await
        .unwrap();
    // The activated Secret retains the same owner fence.
    let active = cluster.lock().unwrap().secrets[ACTIVE].clone();
    assert_reassigned(&a, &loser, Failed(RefusalCode::GatewayBindingMismatch)).await;
    assert_eq!(cluster.lock().unwrap().secrets[ACTIVE], active);
}

async fn assert_reassigned(secrets: &DaemonSecrets, developer: &Developer, error: Failed) {
    assert_eq!(
        secrets.reserve_gateway(developer, None).await,
        Err(error.clone())
    );
    assert_eq!(
        secrets.enrollment_gateway(developer).await,
        Err(error.clone())
    );
    assert_eq!(secrets.status(developer).await, Err(error.clone()));
    assert_eq!(secrets.refresh_agents(developer).await, Err(error.clone()));
    assert_eq!(
        secrets.write(developer, &profile(developer)).await,
        Err(error.clone())
    );
    assert!(
        matches!(secrets.gateway_keys(&[(developer.owner, developer.clone())]).await,
        Err(failure) if failure == error)
    );
}

#[tokio::test]
async fn retries_after_lost_create_responses_reuse_the_persisted_keys() {
    let cluster = sandbox_fake::Shared::default();
    let developer = developer();
    cluster.lock().unwrap().fail_secret_create_responses = 1;
    assert!(daemon_secrets(&cluster)
        .reserve_gateway(&developer, None)
        .await
        .is_err());
    let before = cluster.lock().unwrap().secrets.clone();
    assert!(before.contains_key(RESERVATION));
    assert_eq!(
        before[ACTIVE]["metadata"]["annotations"][STATE_ANNOTATION],
        RESERVED
    );
    let secrets = daemon_secrets(&cluster);
    let key = secrets.reserve_gateway(&developer, None).await.unwrap();
    assert_eq!(cluster.lock().unwrap().secrets, before);

    // Simulate a committed PUT whose response was lost: only the transport
    // fails, so the next attempt must retain the committed pairing.
    let client = sandbox_fake::client(&cluster);
    let failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let intercepted = failed.clone();
    let client = kube::Client::new(
        tower::service_fn(move |request: Request<Body>| {
            let client = client.clone();
            let failed = failed.clone();
            async move {
                let put = request.method() == Method::PUT;
                let response = client.send(request).await?;
                if put && !failed.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    return Ok::<_, kube::Error>(http::Response::builder().status(500).body(Body::from(
                    json!({"apiVersion":"v1","kind":"Status","code":500,"reason":"InternalError","message":"lost response"}).to_string().into_bytes()
                )).unwrap());
                }
                Ok(response)
            }
        }),
        "agents",
    );
    let writer = DaemonSecrets::new(client, RELAY_ENDPOINT, RELAY).unwrap();
    assert!(writer
        .write(&developer, &profile(&developer))
        .await
        .is_err());
    assert!(intercepted.load(std::sync::atomic::Ordering::SeqCst));
    let pairing = secrets.status(&developer).await.unwrap().1.unwrap();
    assert_eq!(pairing["gateway_pubkey"], key.to_hex());
    assert_eq!(
        daemon_secrets(&cluster)
            .write(&developer, &profile(&developer))
            .await
            .unwrap(),
        pairing
    );
}

#[tokio::test]
async fn legacy_adoption_is_metadata_only_before_manager_turn_on() {
    let cluster = sandbox_fake::Shared::default();
    let developer = developer();
    let secrets = daemon_secrets(&cluster);
    let key = secrets.reserve_gateway(&developer, None).await.unwrap();
    let pairing = secrets
        .write(&developer, &profile(&developer))
        .await
        .unwrap();
    let legacy = {
        let mut state = cluster.lock().unwrap();
        let active = state.secrets.get_mut(ACTIVE).unwrap();
        active["metadata"]
            .as_object_mut()
            .unwrap()
            .remove("annotations");
        active["metadata"]["annotations"] = json!({"operator.example/retained": "yes"});
        active["metadata"]["labels"]["operator.example/retained"] = json!("yes");
        active.clone()
    };
    assert_reassigned(
        &secrets,
        &developer,
        Failed(RefusalCode::LegacyGatewayAdoptionRequired),
    )
    .await;
    let reassigned = Developer {
        owner: Keys::generate().public_key(),
        ..developer.clone()
    };
    assert_reassigned(
        &secrets,
        &reassigned,
        Failed(RefusalCode::LegacyGatewayAdoptionRequired),
    )
    .await;
    assert!(secrets
        .reserve_gateway(&developer, Some(Keys::generate().public_key()))
        .await
        .is_err());
    assert_eq!(cluster.lock().unwrap().secrets[ACTIVE], legacy);
    assert_eq!(
        secrets
            .reserve_gateway(&developer, Some(key))
            .await
            .unwrap(),
        key
    );
    let adopted = cluster.lock().unwrap().secrets[ACTIVE].clone();
    assert_eq!(
        adopted["data"], legacy["data"],
        "old manager and daemon env is byte-for-byte unchanged"
    );
    assert_eq!(adopted["metadata"]["uid"], legacy["metadata"]["uid"]);
    assert_eq!(adopted["metadata"]["labels"], legacy["metadata"]["labels"]);
    assert_eq!(
        adopted["metadata"]["annotations"]["operator.example/retained"],
        "yes"
    );
    assert_eq!(
        adopted["metadata"]["annotations"][OWNER_ANNOTATION],
        developer.owner.to_hex()
    );
    // The existing daemon reader consumes only data and ignores annotations.
    let old_env = read_env(&serde_json::from_value(legacy).unwrap()).unwrap();
    let adopted_env = read_env(&serde_json::from_value(adopted.clone()).unwrap()).unwrap();
    assert_eq!(old_env, adopted_env);
    assert_eq!(
        super::super::pairing(&adopted_env, RELAY_ENDPOINT).unwrap(),
        pairing
    );
    // New manager reads and refreshes succeed after the pre-deploy adoption.
    assert_eq!(
        secrets.status(&developer).await.unwrap(),
        (true, Some(pairing.clone()))
    );
    secrets.refresh_agents(&developer).await.unwrap();
    assert_eq!(
        secrets
            .gateway_keys(&[(developer.owner, developer.clone())])
            .await
            .unwrap()[0]
            .key,
        key
    );
    assert_eq!(
        secrets
            .write(&developer, &profile(&developer))
            .await
            .unwrap(),
        pairing
    );
    assert_reassigned(
        &secrets,
        &reassigned,
        Failed(RefusalCode::GatewayBindingMismatch),
    )
    .await;
}

#[tokio::test]
async fn activation_refuses_a_reservation_replaced_during_preparation() {
    let cluster = sandbox_fake::Shared::default();
    let developer = developer();
    let secrets = daemon_secrets(&cluster);
    let old_key = secrets.reserve_gateway(&developer, None).await.unwrap();
    let listed = Arc::new(tokio::sync::Barrier::new(2));
    let resume = Arc::new(tokio::sync::Barrier::new(2));
    let client = sandbox_fake::client(&cluster);
    let writer = {
        let listed = listed.clone();
        let resume = resume.clone();
        let client = kube::Client::new(
            tower::service_fn(move |request: Request<Body>| {
                let client = client.clone();
                let listed = listed.clone();
                let resume = resume.clone();
                async move {
                    if request.method() == Method::GET
                        && request
                            .uri()
                            .path()
                            .ends_with("/buzz-agent-staging-dev/secrets")
                    {
                        listed.wait().await;
                        resume.wait().await;
                    }
                    client.send(request).await
                }
            }),
            "agents",
        );
        DaemonSecrets::new(client, RELAY_ENDPOINT, RELAY).unwrap()
    };
    let current_profile = profile(&developer);
    let attempt = writer.write(&developer, &current_profile);
    let rotate = async {
        listed.wait().await;
        cluster.lock().unwrap().secrets.remove(RESERVATION).unwrap();
        let new_key = secrets.reserve_gateway(&developer, None).await.unwrap();
        resume.wait().await;
        new_key
    };
    let (failed, new_key) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        tokio::join!(attempt, rotate)
    })
    .await
    .unwrap();
    assert_ne!(old_key, new_key);
    assert_eq!(failed, Err(Failed(RefusalCode::GatewayReservationChanged)));
    assert_eq!(
        cluster.lock().unwrap().secrets[ACTIVE]["metadata"]["annotations"][STATE_ANNOTATION],
        RESERVED
    );
    let activated = secrets.write(&developer, &current_profile).await.unwrap();
    assert_eq!(activated["gateway_pubkey"], new_key.to_hex());
}

#[tokio::test]
async fn enrollment_conflict_cannot_replay_credentials_into_a_replacement_identity() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let live = sandbox_fake::Shared::default();
    let replacement = sandbox_fake::Shared::default();
    let developer = developer();
    let mut profile = profile(&developer);
    let mut keys = Vec::new();
    for cluster in [&live, &replacement] {
        let secrets = daemon_secrets(cluster);
        keys.push(secrets.reserve_gateway(&developer, None).await.unwrap());
        secrets.write(&developer, &profile).await.unwrap();
    }
    assert_ne!(keys[0], keys[1]);
    let committed = replacement.lock().unwrap().secrets.clone();
    let intercepted = Arc::new(AtomicBool::new(false));
    let client = sandbox_fake::client(&live);
    let apiserver = {
        let live = live.clone();
        let committed = committed.clone();
        let intercepted = intercepted.clone();
        kube::Client::new(
            tower::service_fn(move |request: Request<Body>| {
                let (client, live, committed, intercepted) = (
                    client.clone(),
                    live.clone(),
                    committed.clone(),
                    intercepted.clone(),
                );
                async move {
                    if request.method() == Method::PUT && !intercepted.swap(true, Ordering::SeqCst)
                    {
                        live.lock().unwrap().secrets = committed;
                        let status = json!({
                            "apiVersion": "v1",
                            "kind": "Status",
                            "status": "Failure",
                            "reason": "Conflict",
                            "message": "replacement",
                            "code": 409,
                        });
                        return Ok(http::Response::builder()
                            .status(409)
                            .body(Body::from(status.to_string().into_bytes()))
                            .unwrap());
                    }
                    client.send(request).await
                }
            }),
            "agents",
        )
    };
    let secrets = DaemonSecrets::new(apiserver, RELAY_ENDPOINT, RELAY).unwrap();
    profile["models"]["claude_oauth_token"] = json!("sk-ant-oat01-stale");
    let result = secrets
        .write_with_credentials(&developer, &profile, None, keys[0])
        .await;
    assert!(intercepted.load(Ordering::SeqCst));
    assert_eq!(result, Err(Failed(RefusalCode::GatewayReservationChanged)));
    assert_eq!(live.lock().unwrap().secrets, committed);
}

/// Enforce the current Terraform role before the fake API processes a request.
/// Missing unauthorized names must return 403, not the fake's permissive 404.
#[tokio::test]
async fn current_terraform_authorization_allows_same_slot_reservation_and_activation() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/paseo-staging-authorization.json")).unwrap();
    let role: k8s_openapi::api::rbac::v1::Role =
        serde_json::from_value(fixture["role"].clone()).unwrap();
    let rules = Arc::new(role.rules.unwrap());
    let denied = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let cluster = sandbox_fake::Shared::default();
    let fake = sandbox_fake::client(&cluster);
    let client = {
        let denied = denied.clone();
        let requests = requests.clone();
        kube::Client::new(
            tower::service_fn(move |request: Request<Body>| {
                let (rules, denied, requests, fake) = (
                    rules.clone(),
                    denied.clone(),
                    requests.clone(),
                    fake.clone(),
                );
                async move {
                    let path = request.uri().path();
                    if let Some(suffix) = path.strip_prefix("/api/v1/namespaces/buzz-paseo/secrets")
                    {
                        let name = suffix.strip_prefix('/');
                        let verb = match *request.method() {
                            Method::POST => "create",
                            Method::PUT => "update",
                            Method::GET if name.is_some() => "get",
                            _ => "unsupported",
                        };
                        requests
                            .lock()
                            .unwrap()
                            .push((verb.to_owned(), name.map(str::to_owned)));
                        let allowed = rules.iter().any(|rule| {
                            rule.verbs.iter().any(|v| v == verb)
                                && rule.resource_names.as_ref().is_none_or(|names| {
                                    name.is_some_and(|name| names.iter().any(|n| n == name))
                                })
                        });
                        if !allowed {
                            denied.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            return Ok(http::Response::builder().status(403).body(Body::from(json!({"apiVersion":"v1","kind":"Status","code":403,"reason":"Forbidden","message":"resource name denied"}).to_string().into_bytes())).unwrap());
                        }
                    }
                    fake.send(request).await
                }
            }),
            "agents",
        )
    };
    // Falsify the fixture: the old second-coordinate read fails even if absent.
    let api: Api<Secret> = Api::namespaced(client.clone(), "buzz-paseo");
    assert!(
        matches!(api.get_opt("paseo-gateway-dev").await, Err(kube::Error::Api(error)) if error.code == 403)
    );
    let secrets = DaemonSecrets::new(client.clone(), RELAY_ENDPOINT, RELAY).unwrap();
    let developer = developer();
    assert_eq!(secrets.status(&developer).await.unwrap(), (false, None));
    assert!(secrets
        .gateway_keys(&[(developer.owner, developer.clone())])
        .await
        .unwrap()
        .is_empty());
    let key = secrets.reserve_gateway(&developer, None).await.unwrap();
    let reserved = cluster.lock().unwrap().secrets[RESERVATION].clone();
    let required = fixture["required_runtime_keys"].as_array().unwrap();
    assert!(
        required
            .iter()
            .any(|key| reserved["data"].get(key.as_str().unwrap()).is_none()),
        "required env refs keep an unenrolled daemon from starting"
    );
    assert_eq!(secrets.status(&developer).await.unwrap(), (true, None));
    assert_eq!(
        secrets
            .gateway_keys(&[(developer.owner, developer.clone())])
            .await
            .unwrap()[0]
            .key,
        key
    );
    secrets.refresh_agents(&developer).await.unwrap();
    assert_eq!(
        cluster.lock().unwrap().secrets[RESERVATION]["data"],
        reserved["data"]
    );
    let paired = secrets
        .write(&developer, &profile(&developer))
        .await
        .unwrap();
    assert_eq!(paired["gateway_pubkey"], key.to_hex());
    let active = cluster.lock().unwrap().secrets[ACTIVE].clone();
    assert!(required
        .iter()
        .all(|key| active["data"].get(key.as_str().unwrap()).is_some()));
    assert_eq!(
        active["metadata"]["uid"], reserved["metadata"]["uid"],
        "activation replaces the same object atomically"
    );
    // Current Terraform names every configured developer, including those
    // without a daemon Deployment. Their missing Secret is an authorized 404.
    let sandbox = Developer {
        id: "sandbox".into(),
        owner: Keys::generate().public_key(),
        namespace: "buzz-agent-staging-sandbox".into(),
        ..developer.clone()
    };
    let (enrollment, _) =
        crate::enroll::tests::enrollment(&[("ghp_fixtureGitHubTokenDoNotLeak", "ada-l")]).await;
    let enrollment =
        enrollment.with_paseo(DaemonSecrets::new(client, RELAY_ENDPOINT, RELAY).unwrap());
    let described = enrollment.describe(&sandbox).await;
    assert_eq!(described["ok"], true);
    assert_eq!(described["paseo_enabled"], true);
    assert_eq!(described["paseo_gateway_reserved"], false);
    let reply = enrollment.run(&sandbox, profile(&sandbox)).await;
    assert_eq!(reply["ok"], true, "{reply}");
    assert!(reply.get("paseo").is_none());
    let bindings = enrollment
        .shared_daemon_keys(&[
            (developer.owner, developer.clone()),
            (sandbox.owner, sandbox.clone()),
        ])
        .await
        .unwrap();
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].key, key);
    assert!(!cluster
        .lock()
        .unwrap()
        .secrets
        .contains_key("paseo-daemon-sandbox"));
    assert_eq!(
        denied.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "only our deliberate forbidden probe is denied"
    );
    assert!(requests
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, name)| name.as_deref() != Some("paseo-gateway-dev"))
        .all(|(_, name)| name
            .as_deref()
            .is_none_or(|name| [ACTIVE, "paseo-daemon-sandbox"].contains(&name))));
}

#[tokio::test]
async fn registration_fences_an_activation_that_outlives_its_cancelled_caller() {
    let cluster = sandbox_fake::Shared::default();
    let developer = developer();
    let client = no_op_put_client(&cluster);
    let secrets = DaemonSecrets::new(client, RELAY_ENDPOINT, RELAY).unwrap();
    let key = secrets.reserve_gateway(&developer, None).await.unwrap();
    let captured = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (finished, result) = tokio::sync::oneshot::channel();
    let finished = Arc::new(std::sync::Mutex::new(Some(finished)));
    let client = sandbox_fake::client(&cluster);
    let delayed = {
        let captured = captured.clone();
        let release = release.clone();
        kube::Client::new(
            tower::service_fn(move |request: Request<Body>| {
                let (client, captured, release, finished) = (
                    client.clone(),
                    captured.clone(),
                    release.clone(),
                    finished.clone(),
                );
                async move {
                    if request.method() == Method::PUT {
                        let finished = finished.lock().unwrap().take().unwrap();
                        tokio::spawn(async move {
                            captured.notify_one();
                            release.notified().await;
                            let response = client.send(request).await.unwrap();
                            finished.send(response.status()).unwrap();
                        });
                        // The server has the request, but the caller never gets a reply.
                        return std::future::pending::<Result<http::Response<Body>, kube::Error>>()
                            .await;
                    }
                    client.send(request).await
                }
            }),
            "agents",
        )
    };
    let writer = DaemonSecrets::new(delayed, RELAY_ENDPOINT, RELAY).unwrap();
    let pending = {
        let developer = developer.clone();
        tokio::spawn(async move { writer.write(&developer, &profile(&developer)).await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(3), captured.notified())
        .await
        .unwrap();
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
    let agent = Keys::generate().public_key();
    Registration::new(developer.owner, agent, json!({"relay_url": RELAY}))
        .unwrap()
        .save(sandbox_fake::client(&cluster), &developer.namespace)
        .await
        .unwrap();
    let before = cluster.lock().unwrap().secrets[ACTIVE].clone();
    secrets.refresh_agents(&developer).await.unwrap();
    let after = cluster.lock().unwrap().secrets[ACTIVE].clone();
    assert_ne!(
        before["metadata"]["resourceVersion"],
        after["metadata"]["resourceVersion"]
    );
    assert_ne!(
        before["metadata"]["annotations"],
        after["metadata"]["annotations"]
    );
    release.notify_one();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(3), result)
            .await
            .unwrap()
            .unwrap(),
        http::StatusCode::CONFLICT
    );
    assert_eq!(secrets.status(&developer).await.unwrap(), (true, None));
    assert_eq!(
        secrets
            .write(&developer, &profile(&developer))
            .await
            .unwrap()["gateway_pubkey"],
        key.to_hex()
    );
    let active: Secret =
        serde_json::from_value(cluster.lock().unwrap().secrets[ACTIVE].clone()).unwrap();
    let env = read_env(&active).unwrap();
    let agents: Value = serde_json::from_str(&env[AGENTS_KEY]).unwrap();
    assert_eq!(agents[0]["agent"], agent.to_hex());
}

fn no_op_put_client(cluster: &sandbox_fake::Shared) -> kube::Client {
    // Kubernetes may return the existing object for an identical PUT.
    {
        let cluster = cluster.clone();
        let fake = sandbox_fake::client(&cluster);
        kube::Client::new(
            tower::service_fn(move |request: Request<Body>| {
                let (cluster, fake) = (cluster.clone(), fake.clone());
                async move {
                    if request.method() == Method::PUT {
                        use http_body_util::BodyExt;
                        let (parts, body) = request.into_parts();
                        let bytes = body.collect().await.unwrap().to_bytes();
                        let mut candidate: Secret = serde_json::from_slice(&bytes).unwrap();
                        let existing = cluster.lock().unwrap().secrets[ACTIVE].clone();
                        let stored: Secret = serde_json::from_value(existing.clone()).unwrap();
                        // Normalize the server-owned fields and stringData before
                        // detecting a no-op, as Kubernetes does before storage.
                        candidate.data.get_or_insert_with(BTreeMap::new).extend(
                            candidate
                                .string_data
                                .take()
                                .unwrap_or_default()
                                .into_iter()
                                .map(|(key, value)| {
                                    (key, k8s_openapi::ByteString(value.into_bytes()))
                                }),
                        );
                        candidate.metadata.uid = stored.metadata.uid;
                        candidate.metadata.creation_timestamp = stored.metadata.creation_timestamp;
                        if serde_json::to_value(candidate).unwrap() == existing {
                            return Ok(http::Response::builder()
                                .status(200)
                                .body(Body::from(existing.to_string().into_bytes()))
                                .unwrap());
                        }
                        return fake
                            .send(Request::from_parts(parts, Body::from(bytes)))
                            .await;
                    }
                    fake.send(request).await
                }
            }),
            "agents",
        )
    }
}

#[tokio::test]
async fn explicit_credential_clearance_fences_an_older_cancelled_setting() {
    let cluster = sandbox_fake::Shared::default();
    let developer = developer();
    let secrets = DaemonSecrets::new(no_op_put_client(&cluster), RELAY_ENDPOINT, RELAY).unwrap();
    let key = secrets.reserve_gateway(&developer, None).await.unwrap();
    secrets
        .write(&developer, &profile(&developer))
        .await
        .unwrap();
    let captured = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (finished, result) = tokio::sync::oneshot::channel();
    let finished = Arc::new(std::sync::Mutex::new(Some(finished)));
    let client = no_op_put_client(&cluster);
    let delayed = {
        let captured = captured.clone();
        let release = release.clone();
        kube::Client::new(
            tower::service_fn(move |request: Request<Body>| {
                let (client, captured, release, finished) = (
                    client.clone(),
                    captured.clone(),
                    release.clone(),
                    finished.clone(),
                );
                async move {
                    if request.method() == Method::PUT {
                        let finished = finished.lock().unwrap().take().unwrap();
                        tokio::spawn(async move {
                            captured.notify_one();
                            release.notified().await;
                            let response = client.send(request).await.unwrap();
                            finished.send(response.status()).unwrap();
                        });
                        return std::future::pending::<Result<http::Response<Body>, kube::Error>>()
                            .await;
                    }
                    client.send(request).await
                }
            }),
            "agents",
        )
    };
    let writer = DaemonSecrets::new(delayed, RELAY_ENDPOINT, RELAY).unwrap();
    let pending = {
        let developer = developer.clone();
        tokio::spawn(async move {
            let credentials = DaemonCredentials::parse(Some(
                &json!({"github_read_token": "github_pat_fixture_stale"}),
            ))
            .unwrap();
            writer
                .write_with_credentials(&developer, &profile(&developer), credentials.as_ref(), key)
                .await
        })
    };
    tokio::time::timeout(std::time::Duration::from_secs(3), captured.notified())
        .await
        .unwrap();
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
    let before = cluster.lock().unwrap().secrets[ACTIVE].clone();
    let credentials = DaemonCredentials::parse(Some(&json!({"github_read_token": null}))).unwrap();
    secrets
        .write_with_credentials(&developer, &profile(&developer), credentials.as_ref(), key)
        .await
        .unwrap();
    let after = cluster.lock().unwrap().secrets[ACTIVE].clone();
    assert_eq!(before["data"], after["data"], "clearance is a data no-op");
    assert_ne!(
        before["metadata"]["resourceVersion"],
        after["metadata"]["resourceVersion"]
    );
    release.notify_one();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(3), result)
            .await
            .unwrap()
            .unwrap(),
        http::StatusCode::CONFLICT
    );
    let active: Secret =
        serde_json::from_value(cluster.lock().unwrap().secrets[ACTIVE].clone()).unwrap();
    assert!(!read_env(&active).unwrap().contains_key(GIT_READ_TOKEN_KEY));
}
