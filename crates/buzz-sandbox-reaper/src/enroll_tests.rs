//! Enrollment steps 5 and 6 against a fake GitHub API and an in-memory
//! secret store. The admission refusals are in `manager_tests.rs`, and the
//! relay round trip in `serve_tests.rs`.

use super::*;
use std::collections::BTreeMap;
use std::sync::Mutex;

use axum::http::{HeaderMap, StatusCode};
use base64::{engine::general_purpose::STANDARD, Engine};
use buzz_backend_kubernetes::sandbox_fake;
use serde_json::json;

/// What a write received: ARN, region and secret string.
pub(crate) type Written = Arc<Mutex<Vec<(String, String, String)>>>;

/// An in-memory secret store that records every write, or fails each one.
pub(crate) struct FakeStore {
    pub(crate) written: Written,
    pub(crate) fail: Option<&'static str>,
}

impl ProfileStore for FakeStore {
    /// The last write is the current version.
    fn get<'a>(
        &'a self,
        _arn: &'a str,
        _region: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Stored>, StoreFailed>> + Send + 'a>> {
        Box::pin(async move {
            if let Some(label) = self.fail {
                return Err(StoreFailed(label));
            }
            let written = self.written.lock().unwrap();
            Ok(written.last().map(|(_, _, text)| Stored {
                text: Zeroizing::new(text.clone()),
                version_id: format!("version-{}", written.len()),
                created: Some("2026-10-23T12:00:00Z".into()),
            }))
        })
    }

    fn put<'a>(
        &'a self,
        arn: &'a str,
        region: &'a str,
        profile: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String, StoreFailed>> + Send + 'a>> {
        Box::pin(async move {
            if let Some(label) = self.fail {
                return Err(StoreFailed(label));
            }
            let mut written = self.written.lock().unwrap();
            written.push((arn.into(), region.into(), profile.into()));
            Ok(format!("version-{}", written.len()))
        })
    }
}

/// A fake `GET /user` that maps bearer tokens to logins; any other token
/// gets 401.
pub(crate) async fn fake_github(logins: &[(&str, &str)]) -> String {
    let logins: std::collections::HashMap<String, String> = logins
        .iter()
        .map(|(token, login)| (format!("Bearer {token}"), login.to_string()))
        .collect();
    let app = axum::Router::new().route(
        "/user",
        axum::routing::get(move |headers: HeaderMap| {
            let login = headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| logins.get(value).cloned());
            async move {
                match login {
                    Some(login) => (StatusCode::OK, json!({"login": login, "id": 1}).to_string()),
                    None => (
                        StatusCode::UNAUTHORIZED,
                        "{\"message\":\"Bad credentials\"}".into(),
                    ),
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

/// An enrollment whose GitHub is unreachable and whose store records writes.
pub(crate) fn offline(written: Written) -> Enrollment {
    Enrollment::new(
        GitHub::new("http://127.0.0.1:9").unwrap(),
        Arc::new(FakeStore {
            written,
            fail: None,
        }),
    )
}

/// The developer `dev` as the config file declares it.
fn developer() -> Developer {
    Developer {
        id: "dev".into(),
        owner: PublicKey::from_hex(&"a".repeat(64)).unwrap(),
        namespace: "buzz-agent-staging-dev".into(),
        profile_secret_arn:
            "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/profile-AbCdEf"
                .into(),
        region: "us-west-2".into(),
        deny_only: None,
        job_controller: None,
    }
}

fn profile() -> Value {
    crate::profile::tests::valid("dev", &"a".repeat(64))
}

#[tokio::test]
async fn sandbox_only_developer_can_enroll_on_a_hosted_manager() {
    let cluster = sandbox_fake::Shared::default();
    let owner = developer().owner;
    let hosted = nostr::Keys::generate().public_key();
    let config = json!({
        "version": 1,
        "checkpoint_bucket": "fixture-checkpoints",
        "paseo_daemons": true,
        "developers": {
            "dev": {
                "owner_pubkey": owner,
                "namespace": "buzz-agent-staging-dev",
                "profile_secret_arn": developer().profile_secret_arn,
            },
            "hosted": {
                "owner_pubkey": hosted,
                "namespace": "buzz-agent-staging-hosted",
                "profile_secret_arn": "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/hosted/profile-AbCdEf",
            },
        },
    });
    let (enrollment, written) = enrollment(&[("ghp_fixtureGitHubTokenDoNotLeak", "ada-l")]).await;
    let enrollment = enrollment.with_paseo(daemon_secrets(&cluster));
    let config = crate::manager::ManagerConfig::parse(&config.to_string()).unwrap();
    let sandbox = config.developer(&owner).unwrap();
    assert_eq!(enrollment.describe(sandbox).await["paseo_enabled"], true);
    assert_eq!(
        enrollment.describe(sandbox).await["paseo_gateway_reserved"],
        false
    );
    let reply = enrollment.run(sandbox, profile()).await;
    assert_eq!(reply["ok"], true, "{reply}");
    assert!(reply.get("paseo").is_none());
    assert!(cluster.lock().unwrap().secrets.is_empty());
    assert_eq!(written.lock().unwrap().len(), 1);
}

async fn enroll(github: &[(&str, &str)], fail: Option<&'static str>) -> (Value, Written) {
    let written = Written::default();
    let enrollment = Enrollment::new(
        GitHub::new(&fake_github(github).await).unwrap(),
        Arc::new(FakeStore {
            written: written.clone(),
            fail,
        }),
    );
    (enrollment.run(&developer(), profile()).await, written)
}

/// Step 6: the profile JSON, exactly, to the configured ARN and its region.
#[tokio::test]
async fn a_verified_profile_is_written_to_the_developers_secret() {
    // GitHub logins are case-insensitive.
    let (response, written) = enroll(&[("ghp_fixtureGitHubTokenDoNotLeak", "Ada-L")], None).await;
    assert_eq!(response["ok"], true);
    assert_eq!(response["version_id"], "version-1");
    assert_eq!(
        response["profile"]["github"],
        json!({"login": "ada-l", "token": true})
    );
    let written = written.lock().unwrap();
    assert_eq!(written.len(), 1);
    let (arn, region, text) = &written[0];
    assert_eq!(arn, &developer().profile_secret_arn);
    assert_eq!(region, "us-west-2");
    assert_eq!(serde_json::from_str::<Value>(text).unwrap(), profile());
}

#[tokio::test]
async fn shared_enrollment_refuses_new_gemini_auth_and_removes_the_legacy_field() {
    let developer = developer();
    let (enrollment, written) = enrollment(&[("ghp_fixtureGitHubTokenDoNotLeak", "ada-l")]).await;
    let mut legacy = profile();
    legacy["models"]["antigravity_oauth_token"] = json!("synthetic-legacy-sign-in");
    assert!(admit_profile(&json!({"profile": legacy}), &developer.owner, &developer).is_err());
    assert_eq!(
        enrollment.run(&developer, legacy.clone()).await["ok"],
        false
    );
    assert!(written.lock().unwrap().is_empty());

    written.lock().unwrap().push((
        developer.profile_secret_arn.clone(),
        developer.region.clone(),
        legacy.to_string(),
    ));
    for revision in 2..=3 {
        let update =
            json!({"version": 1, "owner_pubkey": developer.owner, "developer": developer.id});
        let reply = enrollment.run(&developer, update).await;
        assert_eq!(reply["ok"], true, "{reply}");
        let writes = written.lock().unwrap();
        assert_eq!(writes.len(), revision);
        let current: Value = serde_json::from_str(&writes[revision - 1].2).unwrap();
        assert_eq!(current, profile());
    }
}

/// Step 5: the token must belong to the profile's login, and nothing is
/// written otherwise.
#[tokio::test]
async fn a_token_for_another_login_or_none_is_refused_before_the_write() {
    for (github, message) in [
        (
            &[("ghp_fixtureGitHubTokenDoNotLeak", "someone-else")][..],
            "different login",
        ),
        (&[][..], "refused the profile's token"),
    ] {
        let (response, written) = enroll(github, None).await;
        assert_eq!(response["code"], "github_login_mismatch", "{response}");
        assert!(response["error"].as_str().unwrap().contains(message));
        assert!(written.lock().unwrap().is_empty());
    }
    let response = offline(Written::default())
        .run(&developer(), profile())
        .await;
    assert_eq!(response["code"], "github_login_mismatch");
    assert!(response["error"]
        .as_str()
        .unwrap()
        .contains("could not reach GitHub"));
}

// AWSCURRENT never advances during this test. Only the token supplied to
// the write can recover its immutable version.
struct LostReply {
    versions: Mutex<BTreeMap<String, String>>,
    readable: bool,
}

impl ProfileStore for LostReply {
    fn get<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Stored>, StoreFailed>> + Send + 'a>> {
        Box::pin(async { Ok(None) })
    }
    fn put<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String, StoreFailed>> + Send + 'a>> {
        panic!("enrollment must assign a version before writing")
    }
    fn put_versioned<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        version: &'a str,
        text: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String, StoreFailed>> + Send + 'a>> {
        Box::pin(async move {
            self.versions
                .lock()
                .unwrap()
                .insert(version.into(), text.into());
            Err(StoreFailed("timeout"))
        })
    }
    fn get_version<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        version: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Stored>, StoreFailed>> + Send + 'a>> {
        Box::pin(async move {
            if !self.readable {
                return Ok(None);
            }
            Ok(self
                .versions
                .lock()
                .unwrap()
                .get(version)
                .map(|text| Stored {
                    text: Zeroizing::new(text.clone()),
                    version_id: version.to_owned(),
                    created: None,
                }))
        })
    }
}

#[tokio::test]
async fn lost_write_response_is_reconciled_without_a_second_write() {
    for readable in [true, false] {
        let github = fake_github(&[("ghp_fixtureGitHubTokenDoNotLeak", "ada-l")]).await;
        let store = Arc::new(LostReply {
            versions: Mutex::default(),
            readable,
        });
        let enrollment = Enrollment::new(GitHub::new(&github).unwrap(), store.clone());
        let response = tokio::time::timeout(
            Duration::from_secs(15),
            enrollment.run(&developer(), profile()),
        )
        .await
        .unwrap();
        let versions = store.versions.lock().unwrap();
        assert_eq!(versions.len(), 1);
        assert_eq!(response["ok"], readable);
        if readable {
            assert!(versions.contains_key(response["version_id"].as_str().unwrap()));
        } else {
            assert_eq!(response["write_indeterminate"], true);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn waiting_for_another_enrollment_cannot_commit_after_client_timeout() {
    let writes = Written::default();
    let enrollment = offline(writes.clone());
    let _held = enrollment.lock.lock().await;
    let start = tokio::time::Instant::now();
    let response = enrollment
        .run_with_login(&developer(), json!({}), None)
        .await;
    assert_eq!(response["code"], "profile_store_failed");
    assert!(start.elapsed() < Duration::from_secs(45));
    assert!(writes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_write_is_profile_store_failed() {
    let (response, _) = enroll(
        &[("ghp_fixtureGitHubTokenDoNotLeak", "ada-l")],
        Some("access_denied"),
    )
    .await;
    assert_eq!(response["code"], "profile_store_failed");
    assert!(response["error"]
        .as_str()
        .unwrap()
        .contains("access_denied"));
}

#[test]
fn the_github_api_must_be_https_unless_loopback() {
    assert!(GitHub::new(DEFAULT_GITHUB_API_URL).is_ok());
    assert!(GitHub::new("http://127.0.0.1:8080/api/v3/").is_ok());
    assert!(GitHub::new("http://github.example.com").is_err());
    assert!(GitHub::new("not a url").is_err());
}

/// A profile without a developer ID is stored under the signing owner's.
#[test]
fn a_profile_without_a_developer_gets_the_owners() {
    let owner = nostr::Keys::generate().public_key();
    let mut sent = profile();
    sent.as_object_mut().unwrap().remove("developer");
    sent["owner_pubkey"] = json!(owner.to_hex());
    let admitted = admit_profile(&json!({"profile": sent}), &owner, &developer()).unwrap();
    assert_eq!(admitted["developer"], "dev");
}

/// An enrollment with a fake GitHub that knows `tokens`, and the store.
pub(crate) async fn enrollment(tokens: &[(&str, &str)]) -> (Enrollment, Written) {
    let written = Written::default();
    let enrollment = Enrollment::new(
        GitHub::new(&fake_github(tokens).await).unwrap(),
        Arc::new(FakeStore {
            written: written.clone(),
            fail: None,
        }),
    );
    (enrollment, written)
}

fn stored(written: &Written) -> Value {
    serde_json::from_str(&written.lock().unwrap().last().unwrap().2).unwrap()
}

/// A partial profile keeps what it does not name, and needs no GitHub check
/// when it carries no new token.
#[tokio::test]
async fn a_partial_profile_keeps_every_field_it_does_not_name() {
    // GitHub knows the first token only: the partial enroll must not ask it.
    let (enrollment, written) = enrollment(&[("ghp_fixtureGitHubTokenDoNotLeak", "ada-l")]).await;
    assert_eq!(enrollment.run(&developer(), profile()).await["ok"], true);
    let partial = json!({"version": 1, "developer": "dev", "owner_pubkey": "a".repeat(64),
        "models": {"codex_access_token": "at-fixtureCodexTokenDoNotLeak"}});
    let response = enrollment.run(&developer(), partial).await;
    assert_eq!(response["ok"], true, "{response}");
    let mut expected = profile();
    expected["models"]["codex_access_token"] = json!("at-fixtureCodexTokenDoNotLeak");
    assert_eq!(stored(&written), expected);
    assert_eq!(
        response["profile"]["models"],
        json!(["anthropic_api_key", "codex_access_token"])
    );
}

/// `null` removes a model credential, and setting one of an exclusive pair
/// replaces the other.
#[tokio::test]
async fn null_removes_a_model_credential_and_a_pair_replaces_its_other() {
    let (enrollment, written) = enrollment(&[("ghp_fixtureGitHubTokenDoNotLeak", "ada-l")]).await;
    enrollment.run(&developer(), profile()).await;
    let owner = "a".repeat(64);
    let partial = |models: Value| json!({"version": 1, "developer": "dev", "owner_pubkey": owner, "models": models});
    enrollment
        .run(
            &developer(),
            partial(json!({"claude_oauth_token": "sk-ant-oat01-fixture"})),
        )
        .await;
    assert_eq!(
        stored(&written)["models"],
        json!({"claude_oauth_token": "sk-ant-oat01-fixture"})
    );
    enrollment
        .run(&developer(), partial(json!({"claude_oauth_token": null})))
        .await;
    assert_eq!(stored(&written)["models"], json!({}));
}

/// A new token is checked against GitHub, and the merged profile is
/// validated, before anything is written.
#[tokio::test]
async fn a_new_token_and_the_merged_profile_are_checked_before_the_write() {
    let (enrollment, written) = enrollment(&[("ghp_fixtureGitHubTokenDoNotLeak", "ada-l")]).await;
    enrollment.run(&developer(), profile()).await;
    let owner = "a".repeat(64);
    let response = enrollment
        .run(
            &developer(),
            json!({"version": 1, "developer": "dev", "owner_pubkey": owner,
            "github": {"login": "ada-l", "token": "ghp_unknownToGitHub"}}),
        )
        .await;
    assert_eq!(response["code"], "github_login_mismatch", "{response}");
    let response = enrollment
        .run(
            &developer(),
            json!({"version": 1, "developer": "dev", "owner_pubkey": owner,
            "git": {"email": "not\nan email"}}),
        )
        .await;
    assert_eq!(response["error"], "Invalid Git identity", "{response}");
    assert_eq!(written.lock().unwrap().len(), 1);
}

/// With nothing stored, a partial profile is refused.
#[tokio::test]
async fn a_first_enroll_must_send_the_complete_profile() {
    let (enrollment, written) = enrollment(&[]).await;
    let response = enrollment
        .run(
            &developer(),
            json!({"version": 1, "developer": "dev", "owner_pubkey": "a".repeat(64),
            "models": {"codex_access_token": "at-fixture"}}),
        )
        .await;
    assert_eq!(response["code"], "invalid_profile");
    assert!(response["error"]
        .as_str()
        .unwrap()
        .contains("send the complete profile"));
    assert!(written.lock().unwrap().is_empty());
}

/// The developer's daemon Secret in the fake cluster, by key, decoded.
fn daemon_secret(cluster: &sandbox_fake::Shared) -> Option<(Value, BTreeMap<String, String>)> {
    let cluster = cluster.lock().unwrap();
    let secret = cluster.secrets.get("paseo-daemon-dev")?;
    let data = secret["data"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(key, value)| {
            let bytes = STANDARD.decode(value.as_str().unwrap()).unwrap();
            (key.clone(), String::from_utf8(bytes).unwrap())
        })
        .collect();
    Some((secret["metadata"].clone(), data))
}

/// The test relay's daemon Secrets, in `cluster`.
pub(crate) fn daemon_secrets(cluster: &sandbox_fake::Shared) -> DaemonSecrets {
    DaemonSecrets::new(
        sandbox_fake::client(cluster),
        paseo::RELAY_ENDPOINT,
        "wss://relay.example.invalid",
    )
    .unwrap()
}

/// With Paseo daemons on, the first enroll generates a pairing and stores
/// only in the narrow Secret. A failed daemon Secret write is reported, never a
/// silent success, and stores no profile. Later enrolls keep the pairing, so paired apps
/// survive, writes the Secret with the daemon's environment only (the
/// developer's registered agents, and of the model credentials only the
/// Claude subscription token), and returns the password and offer; so does
/// `profile`. Replacing the Secret works too.
#[tokio::test]
async fn paseo_pairing_is_kept_only_in_the_daemon_secret_and_returned() {
    use crate::mobile_launch::Registration;
    use nostr::nips::nip19::ToBech32;

    let cluster = sandbox_fake::Shared::default();
    let (owner, agent) = (
        nostr::Keys::parse(&"33".repeat(32)).unwrap(),
        nostr::Keys::parse(&"22".repeat(32)).unwrap(),
    );
    let launch = json!({"relay_url": "wss://relay.example.invalid",
        "private_key_nsec": agent.secret_key().to_bech32().unwrap(),
        "launch": {"policy_env": {"BUZZ_ACP_DISPLAY_NAME": "Brokkr"}}});
    Registration::new(owner.public_key(), agent.public_key(), launch)
        .unwrap()
        .save(sandbox_fake::client(&cluster), "buzz-agent-staging-dev")
        .await
        .unwrap();
    // Another community's registration is not this daemon's.
    let elsewhere = nostr::Keys::parse(&"55".repeat(32)).unwrap();
    Registration::new(
        owner.public_key(),
        elsewhere.public_key(),
        json!({"relay_url": "wss://other.example.invalid",
            "private_key_nsec": elsewhere.secret_key().to_bech32().unwrap()}),
    )
    .unwrap()
    .save(sandbox_fake::client(&cluster), "buzz-agent-staging-dev")
    .await
    .unwrap();
    let (enrollment, written) = enrollment(&[("ghp_fixtureGitHubTokenDoNotLeak", "ada-l")]).await;
    let enrollment = enrollment.with_paseo(daemon_secrets(&cluster));
    assert_eq!(
        enrollment.describe(&developer()).await["paseo_enabled"],
        true,
        "paseo_enabled reports manager capability even before reservation"
    );

    assert!(written.lock().unwrap().is_empty());
    assert!(daemon_secret(&cluster).is_none());
    let key = daemon_secrets(&cluster)
        .reserve_gateway(&developer(), None)
        .await
        .unwrap();
    let reserved = enrollment.describe(&developer()).await;
    assert_eq!(reserved["paseo_enabled"], true);
    assert_eq!(reserved["paseo_gateway_reserved"], true);
    assert!(
        reserved.get("paseo").is_none(),
        "reservation is not pairing readiness"
    );
    cluster.lock().unwrap().fail_secret_updates = 1;

    // A refusal leaves the profile unchanged, so a client that keeps what
    // it sent (a new signing key) for its retry never strands a stored one.
    let response = enrollment.run(&developer(), profile()).await;
    assert_eq!(response["code"], "paseo_store_failed", "{response}");
    assert!(response["error"].as_str().unwrap().contains("unchanged"));
    assert!(written.lock().unwrap().is_empty());
    assert!(daemon_secrets(&cluster)
        .status(&developer())
        .await
        .unwrap()
        .1
        .is_none());
    let response = enrollment.run(&developer(), profile()).await;
    assert_eq!(response["version_id"], "version-1", "{response}");
    assert_eq!(response["paseo"]["gateway_pubkey"], key.to_hex());
    assert!(stored(&written).get("paseo").is_none());
    let initial = daemon_secret(&cluster).unwrap().1;
    let pairing = json!({"password": initial["PASEO_PASSWORD"], "server_id": initial["PASEO_SERVER_ID"],
        "daemon_keypair": serde_json::from_str::<Value>(&initial["PASEO_DAEMON_KEYPAIR"]).unwrap()});
    assert_eq!(
        daemon_secret(&cluster).unwrap().1["PASEO_PASSWORD"],
        pairing["password"].as_str().unwrap()
    );

    // A failed Secret read must not generate a new identity or write a profile.
    cluster.lock().unwrap().fail_secret_reads = 1;
    let refused = enrollment.run(&developer(), profile()).await;
    assert_eq!(refused["code"], "paseo_store_failed", "{refused}");
    assert_eq!(written.lock().unwrap().len(), 1);
    assert_eq!(daemon_secret(&cluster).unwrap().1, initial);

    let partial = json!({"version": 1, "developer": "dev", "owner_pubkey": "a".repeat(64),
        "models": {"claude_oauth_token": "sk-ant-oat01-fixture"}});
    for version in ["version-2", "version-3"] {
        let response = enrollment.run(&developer(), partial.clone()).await;
        assert_eq!(response["version_id"], version, "{response}");
        assert!(stored(&written).get("paseo").is_none());
        let (metadata, env) = daemon_secret(&cluster).unwrap();
        assert_eq!(metadata["namespace"], "buzz-paseo");
        let agents = json!([{"id": format!("brokkr-{}", &agent.public_key().to_hex()[..8]), "label": "Brokkr",
            "agent": agent.public_key().to_hex()}]);
        assert_eq!(
            env,
            BTreeMap::from([
                (
                    "PASEO_PASSWORD".into(),
                    pairing["password"].as_str().unwrap().into()
                ),
                (
                    "PASEO_SERVER_ID".into(),
                    pairing["server_id"].as_str().unwrap().into()
                ),
                (
                    "PASEO_DAEMON_KEYPAIR".into(),
                    pairing["daemon_keypair"].to_string()
                ),
                ("BUZZ_PASEO_AGENTS".into(), agents.to_string()),
                (
                    "BUZZ_PRIVATE_KEY".into(),
                    initial["BUZZ_PRIVATE_KEY"].clone()
                ),
                (
                    "CLAUDE_CODE_OAUTH_TOKEN".into(),
                    "sk-ant-oat01-fixture".into()
                ),
            ])
        );
        let offer = crate::paseo::offer_url(
            pairing["server_id"].as_str().unwrap(),
            pairing["daemon_keypair"]["publicKeyB64"].as_str().unwrap(),
            paseo::RELAY_ENDPOINT,
        );
        let expected = json!({"password": pairing["password"],
            "server_id": pairing["server_id"], "offer_url": offer,
            "gateway_pubkey": nostr::Keys::parse(&initial["BUZZ_PRIVATE_KEY"]).unwrap().public_key().to_hex(),
            "credential_presence": {"github_read_token": false, "via_profile": false, "op_token": false}});
        assert_eq!(response["paseo"], expected);
        let described = enrollment.describe(&developer()).await;
        assert_eq!(described["paseo"], expected);
        assert_eq!(described["paseo_enabled"], true);
        assert_eq!(described["paseo_gateway_reserved"], true);
        // The daemon's secret key stays out of every reply.
        let secret = pairing["daemon_keypair"]["secretKeyB64"].as_str().unwrap();
        assert!(!response.to_string().contains(secret));
        assert!(!response.to_string().contains(&initial["BUZZ_PRIVATE_KEY"]));
        assert!(!stored(&written).to_string().contains(secret));
        assert!(!stored(&written)
            .to_string()
            .contains(&initial["BUZZ_PRIVATE_KEY"]));
    }

    // The agent list is derived and capped: more registrations than it holds
    // shorten it, and never block enrollment.
    for index in 0..70u8 {
        let extra = nostr::Keys::parse(&format!("{:064x}", 0x1000 + u32::from(index))).unwrap();
        Registration::new(
            owner.public_key(),
            extra.public_key(),
            json!({"relay_url": "wss://relay.example.invalid",
                "private_key_nsec": extra.secret_key().to_bech32().unwrap()}),
        )
        .unwrap()
        .save(sandbox_fake::client(&cluster), "buzz-agent-staging-dev")
        .await
        .unwrap();
    }
    let response = enrollment.run(&developer(), partial.clone()).await;
    assert_eq!(response["version_id"], "version-4", "{response}");
    let listed: Vec<Value> =
        serde_json::from_str(&daemon_secret(&cluster).unwrap().1["BUZZ_PASEO_AGENTS"]).unwrap();
    assert_eq!(listed.len(), 64);
}

#[tokio::test]
async fn paseo_agent_refresh_preserves_the_codex_credential() {
    use crate::mobile_launch::Registration;
    use nostr::nips::nip19::ToBech32;

    let cluster = sandbox_fake::Shared::default();
    let (enrollment, _) = enrollment(&[("ghp_fixtureGitHubTokenDoNotLeak", "ada-l")]).await;
    let enrollment = enrollment.with_paseo(daemon_secrets(&cluster));
    let owner = developer().owner;
    daemon_secrets(&cluster)
        .reserve_gateway(&developer(), None)
        .await
        .unwrap();
    let agent = nostr::Keys::parse(&"22".repeat(32)).unwrap();
    let mut configured = profile();
    configured["models"]["codex_access_token"] = json!("at-fixture");
    assert_eq!(enrollment.run(&developer(), configured).await["ok"], true);

    let initial = daemon_secret(&cluster).unwrap();
    assert_eq!(initial.1["CODEX_ACCESS_TOKEN"], "at-fixture");
    enrollment.agents_changed(&developer()).await.unwrap();
    assert!(
        daemon_secret(&cluster).unwrap() == initial,
        "an unchanged list rewrote the daemon Secret"
    );

    Registration::new(
        owner,
        agent.public_key(),
        json!({"relay_url": "wss://relay.example.invalid",
            "private_key_nsec": agent.secret_key().to_bech32().unwrap()}),
    )
    .unwrap()
    .save(sandbox_fake::client(&cluster), "buzz-agent-staging-dev")
    .await
    .unwrap();
    enrollment.agents_changed(&developer()).await.unwrap();

    let mut updated = daemon_secret(&cluster).unwrap().1;
    let agents: Value =
        serde_json::from_str(&updated.remove("BUZZ_PASEO_AGENTS").unwrap()).unwrap();
    assert_eq!(agents.as_array().unwrap().len(), 1);
    assert_eq!(agents[0]["agent"], agent.public_key().to_hex());
    let mut expected = initial.1;
    expected.remove("BUZZ_PASEO_AGENTS");
    assert!(
        updated == expected,
        "refresh changed a field outside the agent list"
    );
}

/// `profile` describes the stored profile, naming no credential value.
#[tokio::test]
async fn describe_names_what_is_stored_and_no_credential() {
    let (enrollment, _) = enrollment(&[("ghp_fixtureGitHubTokenDoNotLeak", "ada-l")]).await;
    assert_eq!(
        enrollment.describe(&developer()).await,
        json!({"ok": true, "developer": "dev", "profile": null, "paseo_enabled": false})
    );
    enrollment.run(&developer(), profile()).await;
    let described = enrollment.describe(&developer()).await;
    assert_eq!(
        described,
        json!({"ok": true, "developer": "dev", "paseo_enabled": false, "profile": {
            "version_id": "version-1",
            "updated_at": "2026-10-23T12:00:00Z",
            "git": {"name": "Ada Lovelace", "email": "ada@example.com", "signing_key": true},
            "github": {"login": "ada-l", "token": true},
            "via": {"profile": true, "op_token": true},
            "models": ["anthropic_api_key"],
        }})
    );
    let text = described.to_string();
    for secret in ["DoNotLeak", "PRIVATE KEY", "providers.op"] {
        assert!(!text.contains(secret), "{secret}");
    }
}

#[tokio::test]
async fn daemon_git_token_rotates_only_in_the_narrow_secret_and_partial_identity_fails_closed() {
    let cluster = sandbox_fake::Shared::default();
    let (enrollment, written) = enrollment(&[("ghp_fixtureGitHubTokenDoNotLeak", "ada-l")]).await;
    let enrollment = enrollment.with_paseo(daemon_secrets(&cluster));
    daemon_secrets(&cluster)
        .reserve_gateway(&developer(), None)
        .await
        .unwrap();
    let partial = json!({"version":1,"owner_pubkey":"a".repeat(64),"developer":"dev"});
    for (index, value) in [
        json!({"github_read_token":"github_pat_FirstReadOnlyFixture"}),
        json!({"github_read_token":"github_pat_RotatedReadOnlyFixture"}),
        Value::Null,
        json!({"github_read_token":null}),
    ]
    .into_iter()
    .enumerate()
    {
        let change = paseo::DaemonCredentials::parse((index != 2).then_some(&value)).unwrap();
        let reply = enrollment
            .run_with_daemon(
                &developer(),
                if index == 0 {
                    profile()
                } else {
                    partial.clone()
                },
                None,
                change,
            )
            .await;
        assert_eq!(reply["ok"], true, "{reply}");
        let env = daemon_secret(&cluster).unwrap().1;
        match index {
            0 => assert_eq!(
                env[paseo::GIT_READ_TOKEN_KEY],
                "github_pat_FirstReadOnlyFixture"
            ),
            1 | 2 => assert_eq!(
                env[paseo::GIT_READ_TOKEN_KEY],
                "github_pat_RotatedReadOnlyFixture"
            ),
            _ => assert!(!env.contains_key(paseo::GIT_READ_TOKEN_KEY)),
        }
        assert!(!stored(&written).to_string().contains("github_pat_"));
        assert!(!reply.to_string().contains("github_pat_"));
    }
    let original = daemon_secret(&cluster).unwrap().1;
    for key in [
        "PASEO_PASSWORD",
        "PASEO_SERVER_ID",
        "PASEO_DAEMON_KEYPAIR",
        "BUZZ_PRIVATE_KEY",
    ] {
        let broken = {
            let mut state = cluster.lock().unwrap();
            let secret = state.secrets.get_mut("paseo-daemon-dev").unwrap();
            secret["data"].as_object_mut().unwrap().remove(key);
            secret.clone()
        };
        let before = written.lock().unwrap().len();
        let reply = enrollment.run(&developer(), partial.clone()).await;
        assert_eq!(reply["code"], "paseo_store_failed", "{key}: {reply}");
        assert_eq!(written.lock().unwrap().len(), before);
        assert_eq!(
            daemon_secrets(&cluster).refresh_agents(&developer()).await,
            Err(paseo::Failed(if key == "BUZZ_PRIVATE_KEY" {
                RefusalCode::InvalidGatewayKey
            } else {
                RefusalCode::InvalidPairing
            }))
        );
        let mut state = cluster.lock().unwrap();
        assert_eq!(state.secrets["paseo-daemon-dev"], broken);
        state.secrets.get_mut("paseo-daemon-dev").unwrap()["data"][key] =
            Value::String(STANDARD.encode(&original[key]));
    }
}

#[tokio::test]
async fn daemon_via_pair_writes_rotates_preserves_and_clears_without_disclosure() {
    let cluster = sandbox_fake::Shared::default();
    let (enrollment, written) = enrollment(&[("ghp_fixtureGitHubTokenDoNotLeak", "ada-l")]).await;
    let enrollment = enrollment.with_paseo(daemon_secrets(&cluster));
    daemon_secrets(&cluster)
        .reserve_gateway(&developer(), None)
        .await
        .unwrap();
    for (index, value) in [
        Some(json!({"via_profile":"# first-daemon-profile\nversion = 1", "op_token":"first-daemon-token"})),
        Some(json!({"via_profile":"# rotated-daemon-profile\nversion = 1", "op_token":"rotated-daemon-token"})),
        None,
        Some(json!({"via_profile":null,"op_token":null})),
    ]
    .into_iter()
    .enumerate()
    {
        let change = paseo::DaemonCredentials::parse(value.as_ref()).unwrap();
        let reply = enrollment
            .run_with_daemon(&developer(), profile(), None, change)
            .await;
        assert_eq!(reply["ok"], true, "{reply}");
        let env = daemon_secret(&cluster).unwrap().1;
        // Index 2 omits the change and keeps the prior pair.
        let presence = &reply["paseo"]["credential_presence"];
        assert_eq!(presence["via_profile"], index != 3, "{reply}");
        assert_eq!(presence["op_token"], index != 3, "{reply}");
        assert_eq!(presence["github_read_token"], false);
        if index == 3 {
            assert!(!env.contains_key(paseo::VIA_PROFILE_KEY));
            assert!(!env.contains_key(paseo::OP_TOKEN_KEY));
        } else {
            let prefix = if index == 0 { "first" } else { "rotated" };
            assert_eq!(
                env[paseo::VIA_PROFILE_KEY],
                format!("# {prefix}-daemon-profile\nversion = 1")
            );
            assert_eq!(env[paseo::OP_TOKEN_KEY], format!("{prefix}-daemon-token"));
        }
        for secret in [
            "first-daemon-profile",
            "first-daemon-token",
            "rotated-daemon-profile",
            "rotated-daemon-token",
        ] {
            assert!(!reply.to_string().contains(secret));
            assert!(!stored(&written).to_string().contains(secret));
            assert!(!enrollment
                .describe(&developer())
                .await
                .to_string()
                .contains(secret));
        }
    }
    for value in [
        json!({"via_profile":"profile"}),
        json!({"op_token":"token"}),
        json!({"via_profile":null,"op_token":"token"}),
        json!({"via_profile":"profile","op_token":null}),
        json!({"via_profile":"","op_token":"token"}),
        json!({"via_profile":false,"op_token":"token"}),
    ] {
        assert!(paseo::DaemonCredentials::parse(Some(&value)).is_err());
    }
}

/// Replace the owner's work accounts in the fake cluster's store.
async fn save_work_accounts(
    cluster: &sandbox_fake::Shared,
    accounts: Vec<crate::work_accounts::Stored>,
) -> crate::work_accounts::Store {
    use crate::work_accounts::Store;
    let client = sandbox_fake::client(cluster);
    let developer = developer();
    let current = Store::load(client.clone(), &developer.namespace, developer.owner)
        .await
        .unwrap();
    Store::write(
        client,
        &developer.namespace,
        developer.owner,
        &current.revision,
        accounts,
        buzz_session_control::work_accounts::Pool::default(),
    )
    .await
    .unwrap()
}

fn work_account(
    c: char,
    provider: &str,
    status: buzz_session_control::work_accounts::Status,
    token: Option<&str>,
) -> crate::work_accounts::Stored {
    crate::work_accounts::Stored {
        id: format!("wa_{}", c.to_string().repeat(26)),
        provider: provider.into(),
        alias: format!("Account {c}"),
        org: None,
        status,
        created_at: u64::from(c as u8),
        gemini_login: None,
        grok_login: None,
        codex_worker: None,
        codex_grant: None,
        token: token.map(|token| serde_json::from_value(json!(token)).unwrap()),
        token_expires_at: None,
        max_data_tier: None,
    }
}

/// The owner's hosted work accounts reach the daemon Secret only under
/// `BUZZ_PASEO_WORK_ACCOUNTS`. A refresh without a Secret creates none; on a
/// reservation it changes no data; on an active Secret it replaces only that
/// key, writes nothing when it is current, and removes it when no account
/// has a token. Enrollment's whole-Secret write recomputes it from the store
/// and accepts a Secret that already has it.
/// Mutation: drop the key from `daemon_env`'s allowlist, or stop
/// `write_with_credentials` from passing it → an enroll here fails or
/// loses it; skip the unchanged check → the unchanged refresh writes.
#[tokio::test]
async fn hosted_work_accounts_refresh_only_their_key_and_survive_enrollment() {
    use buzz_session_control::work_accounts::Status;
    const CLAUDE: &str = "sk-ant-oat01-fixtureDaemonDelivery_1";
    const CODEX: &str = "at-fixture.daemon_delivery-1";
    let cluster = sandbox_fake::Shared::default();
    let (enrollment, written) = enrollment(&[("ghp_fixtureGitHubTokenDoNotLeak", "ada-l")]).await;
    let enrollment = enrollment.with_paseo(daemon_secrets(&cluster));
    let secrets = daemon_secrets(&cluster);
    let tokens = vec![
        work_account('d', "claude", Status::Ready, Some(CLAUDE)),
        work_account('c', "codex", Status::Pending, Some(CODEX)),
        work_account('e', "claude", Status::OnHold, Some(CLAUDE)),
        work_account('f', "claude", Status::Ready, None),
    ];
    let store = save_work_accounts(&cluster, tokens.clone()).await;
    let expected = crate::work_accounts::hosted_accounts(&store)
        .unwrap()
        .unwrap()
        .to_string();
    let listed: Value = serde_json::from_str(&expected).unwrap();
    let ids: Vec<&str> = listed["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [tokens[1].id.as_str(), tokens[0].id.as_str()]);

    secrets.refresh_work_accounts(&developer()).await.unwrap();
    assert!(
        daemon_secret(&cluster).is_none(),
        "a refresh created a Secret"
    );
    secrets.reserve_gateway(&developer(), None).await.unwrap();
    let reserved = daemon_secret(&cluster).unwrap().1;
    secrets.refresh_work_accounts(&developer()).await.unwrap();
    assert_eq!(daemon_secret(&cluster).unwrap().1, reserved);

    let reply = enrollment.run(&developer(), profile()).await;
    assert_eq!(reply["ok"], true, "{reply}");
    let enrolled = daemon_secret(&cluster).unwrap();
    assert_eq!(enrolled.1[paseo::WORK_ACCOUNTS_KEY], expected);
    for token in [CLAUDE, CODEX] {
        assert!(!reply.to_string().contains(token));
        assert!(!stored(&written).to_string().contains(token));
    }
    secrets.refresh_work_accounts(&developer()).await.unwrap();
    assert!(
        daemon_secret(&cluster).unwrap() == enrolled,
        "an unchanged list rewrote the daemon Secret"
    );

    // A changed store replaces only the key.
    let mut changed = tokens.clone();
    changed[1].token = None;
    let store = save_work_accounts(&cluster, changed).await;
    secrets.refresh_work_accounts(&developer()).await.unwrap();
    let mut after = daemon_secret(&cluster).unwrap().1;
    assert_eq!(
        after.remove(paseo::WORK_ACCOUNTS_KEY).unwrap(),
        *crate::work_accounts::hosted_accounts(&store)
            .unwrap()
            .unwrap()
    );
    let mut before = enrolled.1.clone();
    before.remove(paseo::WORK_ACCOUNTS_KEY);
    assert!(after == before, "refresh changed another key");

    // No deliverable token removes the key.
    save_work_accounts(
        &cluster,
        vec![work_account('f', "claude", Status::Ready, None)],
    )
    .await;
    secrets.refresh_work_accounts(&developer()).await.unwrap();
    assert!(daemon_secret(&cluster).unwrap().1 == before);

    // Enrollment recomputes the key from the store, and keeps it on the
    // next enrollment.
    save_work_accounts(&cluster, tokens).await;
    for _ in 0..2 {
        let reply = enrollment.run(&developer(), profile()).await;
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(
            daemon_secret(&cluster).unwrap().1[paseo::WORK_ACCOUNTS_KEY],
            expected
        );
    }
}

/// Enrollment needs no account store: an owner who never connected an
/// account enrolls with the key absent, and enrollment reads no routing
/// setting, so a manager with routing off or unconfigured (as here)
/// enrolls the same way. Only an existing store that cannot be read
/// blocks it, and fixing the store recovers.
/// Mutation: treat an absent store as an error → the first enroll fails;
/// ignore an invalid store → the second enroll succeeds.
#[tokio::test]
async fn enrollment_needs_no_account_store_and_refuses_only_an_unreadable_one() {
    use buzz_session_control::work_accounts::Status;
    let cluster = sandbox_fake::Shared::default();
    let (enrollment, written) = enrollment(&[("ghp_fixtureGitHubTokenDoNotLeak", "ada-l")]).await;
    let enrollment = enrollment.with_paseo(daemon_secrets(&cluster));
    daemon_secrets(&cluster)
        .reserve_gateway(&developer(), None)
        .await
        .unwrap();
    let reply = enrollment.run(&developer(), profile()).await;
    assert_eq!(reply["ok"], true, "{reply}");
    let enrolled = daemon_secret(&cluster).unwrap().1;
    assert!(!enrolled.contains_key(paseo::WORK_ACCOUNTS_KEY));
    assert_eq!(enrollment.reconcile_work_accounts([developer()]).await, 0);

    // A token on a revoked account is a store this manager cannot read.
    let mut invalid = work_account('d', "claude", Status::Revoked, None);
    invalid.token = Some(serde_json::from_value(json!("sk-ant-oat01-fixtureInvalid")).unwrap());
    save_work_accounts(&cluster, vec![invalid]).await;
    let versions = written.lock().unwrap().len();
    let reply = enrollment.run(&developer(), profile()).await;
    assert_eq!(reply["code"], "paseo_store_failed", "{reply}");
    assert!(daemon_secret(&cluster).unwrap().1 == enrolled);
    assert_eq!(
        written.lock().unwrap().len(),
        versions,
        "a profile was stored"
    );
    assert_eq!(enrollment.reconcile_work_accounts([developer()]).await, 1);

    let api: kube::Api<k8s_openapi::api::core::v1::Secret> =
        kube::Api::namespaced(sandbox_fake::client(&cluster), &developer().namespace);
    let name = crate::work_accounts::store_name(developer().owner);
    let mut secret = api.get(&name).await.unwrap();
    secret.data = None;
    secret.string_data = Some(BTreeMap::from([(
        "accounts.json".to_owned(),
        json!({"version": 1, "owner": developer().owner, "accounts": []}).to_string(),
    )]));
    api.replace(&name, &Default::default(), &secret)
        .await
        .unwrap();
    let reply = enrollment.run(&developer(), profile()).await;
    assert_eq!(reply["ok"], true, "{reply}");
    assert!(!daemon_secret(&cluster)
        .unwrap()
        .1
        .contains_key(paseo::WORK_ACCOUNTS_KEY));
}

#[tokio::test]
async fn scoped_credentials_are_verified_and_only_owner_names_are_reported() {
    let (enrollment, written) = enrollment(&[
        ("fixture-org", "example-user"),
        ("fixture-alt", "other-user"),
    ])
    .await;
    let mut initial = profile();
    initial["github"] =
        json!({"login":"example-user","token":null,"tokens":{"example-org":"fixture-org"}});
    let reply = enrollment.run(&developer(), initial).await;
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["profile"]["github"]["owners"], json!(["example-org"]));
    assert!(!reply.to_string().contains("fixture-org"));
    let mut patch = json!({"version":1,"developer":"dev","owner_pubkey":"a".repeat(64),
        "github":{"tokens":{"example-user":"fixture-alt"}}});
    let refused = enrollment.run(&developer(), patch.clone()).await;
    assert_eq!(refused["code"], "github_login_mismatch");
    patch["github"]["tokens"] = json!({"example-org":null});
    assert_eq!(enrollment.run(&developer(), patch).await["ok"], true);
    assert_eq!(stored(&written)["github"]["tokens"], json!({}));
}
