//! Pairing generation and the offer URL, against vectors from the daemon
//! image itself (`ghcr.io/getpaseo/paseo@sha256:57048c43…`). The Secret
//! write and the enroll round trip are in `enroll_tests.rs`.

use super::*;

/// `nacl.box.keyPair.fromSecretKey(secret)` in the image's tweetnacl:
///
/// ```sh
/// docker run --rm --entrypoint node ghcr.io/getpaseo/paseo@sha256:57048c43… -e '
///   const nacl = require("/usr/local/lib/node_modules/@getpaseo/relay/node_modules/tweetnacl");
///   const kp = nacl.box.keyPair.fromSecretKey(Buffer.from(process.argv[1], "hex"));
///   console.log(Buffer.from(kp.publicKey).toString("base64"))' <secret hex>
/// ```
///
/// The first secret is RFC 7748 §6.1's Alice key. The second needs clamping
/// at both ends, so an unclamped multiplication fails it.
const KEYPAIRS: &[(&str, &str)] = &[
    (
        "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a",
        "hSDwCYkwp1R0i33ctD73Wg2/Og0mOBr066SpjqqbTmo=",
    ),
    (
        "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        "hHwNLDdSNPNl5mCVUYejc1oPdhPRYJ06ak2MU66qWiI=",
    ),
];

fn secret(hex: &str) -> [u8; 32] {
    let mut secret = [0u8; 32];
    for (i, byte) in secret.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
    }
    secret
}

#[test]
fn the_keypair_matches_tweetnacl() {
    for (hex, public) in KEYPAIRS {
        let secret = secret(hex);
        assert_eq!(
            keypair(&secret),
            json!({"v": 2, "publicKeyB64": public, "secretKeyB64": STANDARD.encode(secret)}),
            "{hex}"
        );
    }
}

/// The daemon's own `createConnectionOfferV2` and `encodeOfferToFragmentUrl`
/// (`dist/server/server/connection-offer.js`), run in the image with
/// `serverId: "srv_AAECAwQFBgcI"`, the first vector's public key, each
/// endpoint, `useTls: true` and `appBaseUrl: "https://app.paseo.sh"`:
///
/// ```sh
/// docker run --rm --entrypoint node ghcr.io/getpaseo/paseo@sha256:57048c43… --input-type=module -e '
///   import { createConnectionOfferV2, encodeOfferToFragmentUrl } from
///     "/usr/local/lib/node_modules/@getpaseo/server/dist/server/server/connection-offer.js";
///   const offer = await createConnectionOfferV2({ serverId: "srv_AAECAwQFBgcI",
///     daemonPublicKeyB64: "hSDw…", relay: { endpoint: "<endpoint>", useTls: true } });
///   console.log(encodeOfferToFragmentUrl({ offer, appBaseUrl: "https://app.paseo.sh" }))'
/// ```
#[test]
fn the_offer_url_matches_the_daemons() {
    for (endpoint, url) in [
        (
            RELAY_ENDPOINT,
            "https://app.paseo.sh/#offer=eyJ2IjoyLCJzZXJ2ZXJJZCI6InNydl9BQUVDQXdRRkJnY0kiLCJkYWVtb25QdWJsaWNLZXlCNjQiOiJoU0R3Q1lrd3AxUjBpMzNjdEQ3M1dnMi9PZzBtT0JyMDY2U3BqcXFiVG1vPSIsInJlbGF5Ijp7ImVuZHBvaW50IjoicmVsYXkuZXhhbXBsZS5pbnZhbGlkOjQ0MyIsInVzZVRscyI6dHJ1ZX19",
        ),
        (
            "paseo.example.test:8443",
            "https://app.paseo.sh/#offer=eyJ2IjoyLCJzZXJ2ZXJJZCI6InNydl9BQUVDQXdRRkJnY0kiLCJkYWVtb25QdWJsaWNLZXlCNjQiOiJoU0R3Q1lrd3AxUjBpMzNjdEQ3M1dnMi9PZzBtT0JyMDY2U3BqcXFiVG1vPSIsInJlbGF5Ijp7ImVuZHBvaW50IjoicGFzZW8uZXhhbXBsZS50ZXN0Ojg0NDMiLCJ1c2VUbHMiOnRydWV9fQ",
        ),
    ] {
        assert_eq!(offer_url("srv_AAECAwQFBgcI", KEYPAIRS[0].1, endpoint), url);
    }
}

#[test]
fn relay_endpoints_are_host_and_port_only() {
    for good in [RELAY_ENDPOINT, "paseo.example.test:8443", "10.0.0.1:443"] {
        assert!(is_relay_endpoint(good), "{good}");
    }
    for bad in [
        "relay.example.invalid",
        "wss://relay.example.invalid:443",
        "relay.example.invalid:443/ws",
        "user@relay.example.invalid:443",
        ":443",
        "relay.example.invalid:0",
        "relay.example.invalid:65536",
        "",
    ] {
        assert!(!is_relay_endpoint(bad), "{bad}");
    }
}

/// The daemon gets only its identity, agents, and selected model tokens.
#[test]
fn daemon_environment_preserves_identity_and_refuses_malformed_saved_fields() {
    let gateway = nostr::SecretKey::generate();
    let mut profile = crate::profile::tests::valid("dev", &"a".repeat(64));
    let agents = json!([]);
    let first = daemon_env(&profile, &agents, None, None, &gateway).unwrap();
    assert_eq!(first.len(), 5);
    let keys = nostr::Keys::parse(&first["BUZZ_PRIVATE_KEY"]).unwrap();
    assert_eq!(
        pairing(&first, RELAY_ENDPOINT).unwrap()["gateway_pubkey"],
        keys.public_key().to_hex()
    );
    profile["models"] = json!({"claude_oauth_token": "sk-ant-oat01-fixture", "codex_access_token": "at-fixture",
        "openai_api_key": "sk-fixture", "openrouter_api_key": "sk-or-fixture"});
    let mut legacy = first.clone();
    legacy.insert("CODEX_ACCESS_TOKEN".into(), "legacy-unused-token".into());
    let next = daemon_env(&profile, &agents, None, Some(legacy), &gateway).unwrap();
    assert_eq!(next.len(), 7);
    assert_eq!(next["CODEX_ACCESS_TOKEN"], "at-fixture");
    assert_eq!(profile["models"]["codex_access_token"], "at-fixture");
    assert!(!next.contains_key("OPENAI_API_KEY"));
    assert!(!next.contains_key("OPENROUTER_API_KEY"));
    let mut rotated = profile.clone();
    rotated["models"]["codex_access_token"] = json!("at-replacement");
    let replaced = daemon_env(&rotated, &agents, None, Some(next.clone()), &gateway).unwrap();
    assert_eq!(replaced["CODEX_ACCESS_TOKEN"], "at-replacement");
    rotated["models"]
        .as_object_mut()
        .unwrap()
        .remove("codex_access_token");
    let removed = daemon_env(&rotated, &agents, None, Some(replaced), &gateway).unwrap();
    assert!(!removed.contains_key("CODEX_ACCESS_TOKEN"));
    assert_eq!(removed["BUZZ_PRIVATE_KEY"], first["BUZZ_PRIVATE_KEY"]);
    for key in [
        "PASEO_PASSWORD",
        "PASEO_SERVER_ID",
        "PASEO_DAEMON_KEYPAIR",
        "BUZZ_PRIVATE_KEY",
    ] {
        assert_eq!(next[key], first[key]);
        let mut bad = first.clone();
        bad.insert(key.into(), "malformed".into());
        assert!(
            daemon_env(&profile, &agents, None, Some(bad), &gateway).is_err(),
            "{key}"
        );
        let mut missing = first.clone();
        missing.remove(key);
        assert_eq!(
            daemon_env(&profile, &agents, None, Some(missing), &gateway),
            Err(Failed(RefusalCode::InvalidPairing)),
            "{key}"
        );
    }
    let mut unexpected = first;
    unexpected.insert("GITHUB_TOKEN".into(), "sensitive".into());
    assert_eq!(
        daemon_env(&profile, &agents, None, Some(unexpected), &gateway),
        Err(Failed(RefusalCode::UnsupportedSecretKey))
    );
}

/// IDs the daemon accepts, unique and never a provider the image defines;
/// labels from the launch's display name, the last precedence tier winning.
#[test]
fn agent_ids_are_valid_unique_and_never_reserved() {
    let key = |c: char| c.to_string().repeat(64);
    let channel = "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10".to_owned();
    let entries = vec![
        ("Brokkr".to_owned(), key('2'), channel.clone()),
        ("Brokkr".to_owned(), key('1'), channel.clone()),
        ("Claude".to_owned(), key('3'), channel.clone()),
        ("Cursor".to_owned(), key('7'), channel.clone()),
        ("9 Lives!".to_owned(), key('4'), channel.clone()),
        ("Ünïcode only".to_owned(), key('5'), channel.clone()),
        ("日本".to_owned(), key('6'), channel.clone()),
    ];
    let entries = entries
        .into_iter()
        .map(|(label, agent, channel)| AgentEntry {
            label,
            agent,
            legacy_channel: Some(channel),
            created_at: None,
        })
        .collect();
    let ids: Vec<_> = agent_list(entries)
        .as_array()
        .unwrap()
        .iter()
        .map(|agent| agent["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        ids,
        [
            "agent-9-lives",
            "brokkr",
            "brokkr-22222222",
            "claude-33333333",
            "cursor-77777777",
            "n-code-only",
            "agent"
        ]
    );
    let payload = json!({"env_vars": {"BUZZ_ACP_DISPLAY_NAME": "Old"},
        "launch": {"policy_env": {"BUZZ_ACP_DISPLAY_NAME": " Policy "},
            "env": {"BUZZ_ACP_DISPLAY_NAME": "  "}}});
    assert_eq!(label(&payload, &key('a')), "Policy");
    assert_eq!(label(&json!({}), &key('a')), "Agent aaaaaaaa");
}

/// Generated pairings pass the profile validation, carry a public key that
/// belongs to their secret, and never repeat.
#[test]
fn generated_pairings_are_valid_consistent_and_fresh() {
    let first = generate().unwrap();
    let profile = crate::profile::tests::valid("dev", &"a".repeat(64));
    crate::profile::validate(&profile).unwrap();
    let decoded = STANDARD
        .decode(first["daemon_keypair"]["secretKeyB64"].as_str().unwrap())
        .unwrap();
    let secret: [u8; 32] = decoded.try_into().unwrap();
    assert_eq!(first["daemon_keypair"], keypair(&secret));
    let password = URL_SAFE_NO_PAD
        .decode(first["password"].as_str().unwrap())
        .unwrap();
    assert_eq!(password.len(), 32);
    let second = generate().unwrap();
    for field in ["password", "server_id", "daemon_keypair"] {
        assert_ne!(first[field], second[field], "{field}");
    }
}

#[test]
fn existing_partial_pairing_never_generates_a_replacement_identity() {
    let gateway = nostr::SecretKey::generate();
    let profile = crate::profile::tests::valid("dev", &"a".repeat(64));
    let agents = json!([]);
    let first = daemon_env(&profile, &agents, None, None, &gateway).unwrap();
    for mask in 0..7 {
        let mut partial = first.clone();
        for (index, key) in ["PASEO_PASSWORD", "PASEO_SERVER_ID", "PASEO_DAEMON_KEYPAIR"]
            .iter()
            .enumerate()
        {
            if mask & (1 << index) == 0 {
                partial.remove(*key);
            }
        }
        assert_eq!(
            daemon_env(&profile, &agents, None, Some(partial), &gateway),
            Err(Failed(RefusalCode::InvalidPairing)),
            "partial mask {mask}"
        );
    }
    assert_eq!(
        daemon_env(&profile, &agents, None, Some(BTreeMap::new()), &gateway),
        Err(Failed(RefusalCode::InvalidPairing))
    );
}

#[test]
fn narrow_git_read_token_is_preserved_without_copying_the_sandbox_token() {
    let gateway = nostr::SecretKey::generate();
    let mut profile = crate::profile::tests::valid("dev", &"a".repeat(64));
    let agents = json!([]);
    let first = daemon_env(&profile, &agents, None, None, &gateway).unwrap();
    assert!(!first.contains_key(GIT_READ_TOKEN_KEY));
    profile["github"]["token"] = json!("github_pat_sandbox_write_fixture");
    let mut saved = first.clone();
    saved.insert(
        GIT_READ_TOKEN_KEY.into(),
        "github_pat_selected_read_fixture".into(),
    );
    let renewed = daemon_env(&profile, &agents, None, Some(saved.clone()), &gateway).unwrap();
    assert_eq!(renewed[GIT_READ_TOKEN_KEY], saved[GIT_READ_TOKEN_KEY]);
    assert!(renewed
        .values()
        .all(|value| value != "github_pat_sandbox_write_fixture"));
    for invalid in [
        "",
        "gho_broad_fixture",
        "ghp_classic_fixture",
        "github_pat_",
        "github_pat_read\n",
        "github_pat_read!",
        "github_pat_read-token",
        "github_pat_read$()",
    ] {
        let mut bad = saved.clone();
        bad.insert(GIT_READ_TOKEN_KEY.into(), invalid.into());
        assert_eq!(
            daemon_env(&profile, &agents, None, Some(bad), &gateway),
            Err(Failed(RefusalCode::InvalidGitReadToken))
        );
    }
    let public = pairing(&renewed, RELAY_ENDPOINT).unwrap().to_string();
    assert!(!public.contains("github_pat_"));
}

fn entry(label: &str, agent: String, channel: Option<&str>, second: i64) -> AgentEntry {
    AgentEntry {
        label: label.into(),
        agent,
        legacy_channel: channel.map(str::to_owned),
        created_at: Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
            chrono::DateTime::from_timestamp(second, 0).unwrap(),
        )),
    }
}

fn ids(list: &Value) -> BTreeMap<String, String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|value| {
            (
                value["agent"].as_str().unwrap().into(),
                value["id"].as_str().unwrap().into(),
            )
        })
        .collect()
}

#[test]
fn adding_colliding_labels_keeps_existing_ids_even_with_same_second_descending_keys() {
    let channel = "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10";
    for same_second in [false, true] {
        let mut entries = vec![entry("Brokkr", "f".repeat(64), Some(channel), 1)];
        let mut before = BTreeMap::new();
        for index in (1..=9).rev() {
            entries.push(entry(
                "Brokkr",
                format!("{index:08x}{}", "a".repeat(56)),
                None,
                if same_second { 10 } else { 20 - index },
            ));
            let list = agent_list(entries.clone());
            let after = ids(&list);
            for (key, id) in before {
                assert_eq!(after[&key], id);
            }
            assert_eq!(after[&"f".repeat(64)], "brokkr");
            before = after;
        }
    }
}

#[test]
fn prefix_collisions_expand_both_keys_and_legacy_ids_win() {
    let key_a = format!("12345678{}", "a".repeat(56));
    let key_b = format!("12345678{}", "b".repeat(56));
    let list = agent_list(vec![
        entry("Same", key_a.clone(), None, 1),
        entry("Same", key_b.clone(), None, 2),
    ]);
    assert_eq!(ids(&list)[&key_a], format!("same-{key_a}"));
    assert_eq!(ids(&list)[&key_b], format!("same-{key_b}"));
    let list = agent_list(vec![
        entry("Same-12345678", "f".repeat(64), Some("legacy"), 1),
        entry("Same", key_a.clone(), None, 2),
    ]);
    assert_eq!(ids(&list)[&key_a], format!("same-{key_a}"));
    assert_eq!(ids(&list)[&"f".repeat(64)], "same-12345678");
}

#[test]
fn cap_keeps_legacy_first_then_oldest_second_then_key() {
    let original = || {
        (1..=MAX_AGENTS)
            .map(|i| entry("Same", format!("{i:08x}{}", "a".repeat(56)), None, 10))
            .collect::<Vec<_>>()
    };
    let before = agent_list(original());
    let mut entries = original();
    entries.push(entry("Aardvark", "0".repeat(64), None, 11));
    assert_eq!(
        agent_list(entries),
        before,
        "a later second never displaces a provider"
    );
    let mut entries = original();
    entries.push(entry("Same", "0".repeat(64), None, 10));
    let list = agent_list(entries);
    assert_eq!(list.as_array().unwrap().len(), MAX_AGENTS);
    assert!(
        ids(&list).contains_key(&"0".repeat(64)),
        "same-second smaller key displaces the largest key"
    );
    assert!(!ids(&list).contains_key(&format!("{:08x}{}", MAX_AGENTS, "a".repeat(56))));
    let mut entries = original();
    entries.push(entry("Zebra", "f".repeat(64), Some("legacy"), 20));
    let list = agent_list(entries);
    assert_eq!(list[0]["id"], "zebra", "legacy wins over registration age");
}

#[tokio::test]
async fn registrations_without_annotations_are_listed_and_invalid_ones_are_skipped() {
    use buzz_backend_kubernetes::sandbox_fake;
    use nostr::Keys;
    let state = sandbox_fake::Shared::default();
    let developer = Developer {
        id: "dev".into(),
        owner: nostr::PublicKey::from_hex(&"a".repeat(64)).unwrap(),
        namespace: "buzz-agent-staging-dev".into(),
        profile_secret_arn: String::new(),
        region: String::new(),
        deny_only: None,
        job_controller: None,
    };
    let relay = "wss://relay.example.invalid";
    let owner = Keys::parse(&"33".repeat(32)).unwrap().public_key();
    let agent = Keys::parse(&"22".repeat(32)).unwrap().public_key();
    let saved = Registration::new(owner, agent, json!({"relay_url": relay})).unwrap();
    saved
        .save(sandbox_fake::client(&state), &developer.namespace)
        .await
        .unwrap();
    let daemon = crate::enroll::tests::daemon_secrets(&state);
    let list = daemon.agents(&developer).await.unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["agent"], agent.to_hex());
    assert!(list[0].get("channel").is_none());
    let name = Registration::name(owner, agent, relay);
    state.lock().unwrap().secrets.get_mut(&name).unwrap()["metadata"]["annotations"] =
        json!({CHANNEL_ANNOTATION: "invalid"});
    assert_eq!(daemon.agents(&developer).await.unwrap(), list);
    state.lock().unwrap().secrets.get_mut(&name).unwrap()["metadata"]["annotations"] =
        json!({CHANNEL_ANNOTATION: "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10"});
    let legacy = daemon.agents(&developer).await.unwrap();
    assert_eq!(legacy[0]["channel"], "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10");
    assert_eq!(
        legacy[0]["id"],
        slug(&label(&saved.payload, &agent.to_hex()))
    );
    state.lock().unwrap().secrets.get_mut(&name).unwrap()["metadata"]["name"] = "wrong-name".into();
    assert_eq!(daemon.agents(&developer).await.unwrap(), json!([]));
}

#[test]
fn shared_namespace_registrations_select_one_provider_per_agent() {
    let key = "a".repeat(64);
    let legacy = entry("Same", key.clone(), Some("legacy"), 3);
    let new = entry("Same", key.clone(), None, 1);
    for entries in [vec![new.clone(), legacy.clone()], vec![legacy, new.clone()]] {
        assert_eq!(
            agent_list(entries),
            json!([{"id":"same", "label":"Same", "agent":key, "channel":"legacy"}])
        );
    }
    let later = entry("Renamed", key.clone(), None, 2);
    for entries in [
        vec![later.clone(), new.clone(), new.clone()],
        vec![new.clone(), later],
    ] {
        assert_eq!(
            agent_list(entries),
            json!([{"id":format!("same-{}", &key[..8]), "label":"Same", "agent":key}])
        );
    }
}

/// Presence reports only booleans, from non-empty allowlisted Secret values.
#[test]
fn pairing_reports_credential_presence_without_values() {
    let gateway = nostr::SecretKey::generate();
    let profile = crate::profile::tests::valid("dev", &"a".repeat(64));
    let mut env = daemon_env(&profile, &json!([]), None, None, &gateway).unwrap();
    let absent = pairing(&env, RELAY_ENDPOINT).unwrap();
    assert_eq!(
        absent["credential_presence"],
        json!({"github_read_token": false, "via_profile": false, "op_token": false})
    );
    let baseline = absent.as_object().unwrap().clone();
    env.insert(
        GIT_READ_TOKEN_KEY.into(),
        "github_pat_".to_owned() + &"x".repeat(40),
    );
    env.insert(VIA_PROFILE_KEY.into(), "# synthetic-via-profile".into());
    env.insert(OP_TOKEN_KEY.into(), "synthetic-op-token".into());
    let set = pairing(&env, RELAY_ENDPOINT).unwrap();
    assert_eq!(
        set["credential_presence"],
        json!({"github_read_token": true, "via_profile": true, "op_token": true})
    );
    for key in ["password", "server_id", "offer_url", "gateway_pubkey"] {
        assert_eq!(set[key], baseline[key]);
    }
    let text = set.to_string();
    for value in ["github_pat_", "synthetic-via-profile", "synthetic-op-token"] {
        assert!(!text.contains(value));
    }
    env.insert(GIT_READ_TOKEN_KEY.into(), String::new());
    env.remove(VIA_PROFILE_KEY);
    env.remove(OP_TOKEN_KEY);
    assert_eq!(
        pairing(&env, RELAY_ENDPOINT).unwrap()["credential_presence"],
        absent["credential_presence"]
    );
}

#[test]
fn owner_credential_failures_keep_their_wire_codes_and_preserve_saved_tokens() {
    let invalid_owner = json!({"github_owner":"bad/owner", "github_read_token":null});
    let Err(failure) = DaemonCredentials::parse(Some(&invalid_owner)) else {
        panic!("invalid owner was accepted");
    };
    assert_eq!(failure, Failed(RefusalCode::InvalidDaemonCredentials));
    assert_eq!(failure.to_string(), "invalid_daemon_credentials");

    let mut env = BTreeMap::from([(
        GIT_READ_TOKEN_KEY.to_owned(),
        json!({"MixedCase":"github_pat_fixture"}).to_string(),
    )]);
    let prior = env.clone();
    let remove = json!({"github_owner":"example-org", "github_read_token":null});
    let change = DaemonCredentials::parse(Some(&remove)).unwrap().unwrap();
    let failure = update_git(&mut env, &change).unwrap_err();
    assert_eq!(failure, Failed(RefusalCode::InvalidGitReadToken));
    assert_eq!(failure.to_string(), "invalid_git_read_token");
    assert!(env == prior);
}

#[test]
fn daemon_owner_edits_preserve_legacy_default() {
    let mut env = BTreeMap::from([(
        GIT_READ_TOKEN_KEY.to_owned(),
        "github_pat_default".to_owned(),
    )]);
    let prior = env.clone();
    for value in [
        json!("github_pat_first"),
        json!("github_pat_second"),
        Value::Null,
    ] {
        let change = DaemonCredentials::parse(Some(
            &json!({"github_owner":"Example-Org","github_read_token":value}),
        ))
        .unwrap()
        .unwrap();
        update_git(&mut env, &change).unwrap();
        assert!(
            read_tokens(&env)
                .unwrap()
                .get("example-org")
                .map(String::as_str)
                == value.as_str()
        );
    }
    assert!(env == prior);
}

#[test]
fn paseo_registration_deserializes_data_tier_without_unknown_field_error() {
    let owner = nostr::Keys::parse(&"11".repeat(32)).unwrap().public_key();
    let agent = nostr::Keys::parse(&"22".repeat(32)).unwrap().public_key();
    let raw = json!({
        "version": 2,
        "owner": owner,
        "agent": agent,
        "relay": RELAY_ENDPOINT,
        "payload": {
            "launch": {
                "command": "grok",
                "args": ["agent", "stdio"],
                "env": {},
                "policy_env": {}
            }
        },
        "data_tier": "public"
    });
    let parsed: PaseoRegistration = serde_json::from_value(raw).unwrap();
    assert_eq!(
        parsed.data_tier,
        Some(buzz_session_control::work_accounts::DataTier::Public)
    );
}
