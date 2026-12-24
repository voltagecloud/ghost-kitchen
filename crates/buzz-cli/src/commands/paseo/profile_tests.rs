use super::*;
use crate::commands::paseo::test_prompt::Script;
use crate::commands::paseo::verify_pairing_gateway;
use axum::{http::HeaderMap, routing::get, Json, Router};
use nostr::Keys;

/// A fake GitHub `/user` that accepts one token.
async fn github() -> String {
    let app = Router::new().route(
        "/user",
        get(|headers: HeaderMap| async move {
            if headers.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer ghp_good")
            {
                Ok(Json(json!({"login": "ada-l", "name": "Ada Lovelace"})))
            } else {
                Err(axum::http::StatusCode::UNAUTHORIZED)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

fn base() -> Map<String, Value> {
    let mut base = Map::new();
    base.insert("version".into(), json!(1));
    base.insert("developer".into(), json!("ada"));
    base
}

fn local() -> Local {
    Local {
        git_email: Some("ada@example.com".into()),
        via_profile: SHARED_VIA_PROFILE.into(),
        via_explicit: false,
    }
}

fn keygen(login: &str) -> Result<SigningKey, CliError> {
    assert_eq!(login, "ada-l");
    Ok(SigningKey {
        private: "-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END OPENSSH PRIVATE KEY-----\n"
            .into(),
        public: "ssh-ed25519 AAAA buzz-agents ada-l".into(),
    })
}

const MODEL_SKIPS: [(&str, Option<&str>); 4] = [
    ("Anthropic API key", None),
    ("Codex access token", None),
    ("OpenAI API key", None),
    ("OpenRouter API key", None),
];

#[tokio::test]
async fn new_profile_prefills_identity_explains_each_credential_and_checks_github() {
    let api = github().await;
    let mut steps = vec![
        ("GitHub token", Some("ghp_good")),
        ("GitHub owner", None),
        ("Git name", None),
        ("Git email", None),
        ("1Password service account token", Some("ops_fixture")),
        ("Claude subscription token", Some("sk-ant-oat01-fixture")),
    ];
    steps.extend(MODEL_SKIPS);
    let mut script = Script::new(&steps);
    let collected = new_profile(&mut script, base(), &local(), &api, keygen)
        .await
        .unwrap();
    assert!(script.finished());
    assert_eq!(
        collected.profile,
        json!({
            "version": 1,
            "developer": "ada",
            "git": {
                "name": "Ada Lovelace",
                "email": "ada@example.com",
                "ssh_signing_key": keygen("ada-l").unwrap().private,
            },
            "github": {"login": "ada-l", "token": "ghp_good"},
            "via": {"profile": SHARED_VIA_PROFILE, "op_token": "ops_fixture"},
            "models": {"claude_oauth_token": "sk-ant-oat01-fixture"},
        })
    );
    assert_eq!(
        collected.signing_public.as_deref(),
        Some("ssh-ed25519 AAAA buzz-agents ada-l")
    );
    let guidance = script.notes.join("\n");
    for helper in [
        "github.com/settings/personal-access-tokens/new",
        "Select only the repositories your agents need.",
        "Service Account",
        "claude setup-token",
        "chatgpt.com/admin/access-tokens",
        "openrouter.ai/keys",
    ] {
        assert!(guidance.contains(helper), "missing helper: {helper}");
    }
    assert!(!guidance.contains("ghp_good") && !guidance.contains("ops_fixture"));

    // Rows: a token GitHub refuses, and an exclusive credential pair, both
    // fail before anything is enrolled.
    let mut refused = Script::new(&[("GitHub token", Some("ghp_bad"))]);
    let error = new_profile(&mut refused, base(), &local(), &api, keygen)
        .await
        .err()
        .unwrap();
    assert!(
        error.to_string().contains("GitHub did not accept"),
        "{error}"
    );
    let mut both = Script::new(&[
        ("GitHub token", Some("ghp_good")),
        ("GitHub owner", None),
        ("Git name", None),
        ("Git email", None),
        ("1Password service account token", Some("ops_fixture")),
        ("Claude subscription token", Some("sk-ant-oat01-fixture")),
        ("Anthropic API key", Some("sk-ant-api-fixture")),
        ("Codex access token", None),
        ("OpenAI API key", None),
        ("OpenRouter API key", None),
    ]);
    let error = new_profile(&mut both, base(), &local(), &api, keygen)
        .await
        .err()
        .unwrap();
    assert!(error.to_string().contains("enter only one"), "{error}");
}

#[tokio::test]
async fn update_sends_only_the_credentials_typed() {
    let api = github().await;
    let mut steps = vec![
        ("New GitHub token", Some("ghp_good")),
        ("GitHub owner", None),
        ("New 1Password service account token", None),
        ("Claude subscription token", None),
    ];
    steps.extend(MODEL_SKIPS[..3].iter().copied());
    steps.push(("OpenRouter API key", Some("sk-or-fixture")));
    let mut script = Script::new(&steps.clone());
    let collected = updated_profile(&mut script, base(), &api, &local(), None)
        .await
        .unwrap();
    assert!(script.finished());
    assert_eq!(
        collected.profile,
        json!({
            "version": 1,
            "developer": "ada",
            "github": {"login": "ada-l", "token": "ghp_good"},
            "models": {"openrouter_api_key": "sk-or-fixture"},
        })
    );
    assert!(collected.signing_public.is_none());

    // --via-profile replaces the stored via profile, and
    // --replace-signing-key sends a new key and returns its public half.
    let explicit = Local {
        via_explicit: true,
        via_profile: "version = 1\n".into(),
        ..local()
    };
    let mut script = Script::new(&steps);
    let collected = updated_profile(&mut script, base(), &api, &explicit, Some(keygen_any))
        .await
        .unwrap();
    assert_eq!(
        collected.profile["via"],
        json!({"profile": "version = 1\n"})
    );
    assert_eq!(
        collected.profile["git"],
        json!({"ssh_signing_key": keygen("ada-l").unwrap().private})
    );
    assert_eq!(
        collected.signing_public.as_deref(),
        Some("ssh-ed25519 AAAA buzz-agents ada-l")
    );
}

fn keygen_any(_: &str) -> Result<SigningKey, CliError> {
    keygen("ada-l")
}

#[test]
fn pairing_offer_renders_as_a_qr_code() {
    let code = super::super::qr("https://app.paseo.sh/#offer=fixture").unwrap();
    assert!(code.lines().count() > 10);
}

#[test]
fn pairing_refuses_rotated_gateway_before_releasing_link() {
    let expected = Keys::generate().public_key();
    let rotated = Keys::generate().public_key();
    assert!(
        verify_pairing_gateway(&json!({"gateway_pubkey": expected.to_hex()}), expected).is_ok()
    );
    assert!(
        verify_pairing_gateway(&json!({"gateway_pubkey": rotated.to_hex()}), expected).is_err()
    );
    assert!(verify_pairing_gateway(&json!({}), expected).is_err());
}

#[test]
fn generated_signing_keys_are_distinct_openssh_ed25519_pairs() {
    let first = generate_signing_key("fixture").unwrap();
    let second = generate_signing_key("fixture").unwrap();
    let private = ssh_key::PrivateKey::from_openssh(&first.private).unwrap();
    let public = ssh_key::PublicKey::from_openssh(&first.public).unwrap();
    assert_eq!(private.public_key(), &public);
    assert_eq!(private.algorithm(), ssh_key::Algorithm::Ed25519);
    assert_eq!(public.comment().as_bytes(), b"buzz-agents fixture");
    assert!(!private.is_encrypted());
    assert_ne!(first.public, second.public);
}

#[test]
fn structured_model_updates_remove_explicit_credentials_and_keep_blanks() {
    let mut inputs = Inputs::parse_inline(
        r#"{"claude_oauth_token":"CLEAR","anthropic_api_key":"replacement","openai_api_key":""}"#,
    )
    .unwrap();
    let models = model_credentials(&mut inputs, true).unwrap();
    assert_eq!(models.get("claude_oauth_token"), Some(&Value::Null));
    assert_eq!(models.get("anthropic_api_key"), Some(&json!("replacement")));
    assert!(!models.contains_key("openai_api_key"));
}

#[test]
fn presence_omits_pairing_and_credentials_and_rejects_missing_summaries() {
    let response = json!({"profile": {"github": {"token": true}, "models": ["openai_api_key", "SECRET_VALUE"], "unexpected": "SECRET_VALUE"}, "paseo": {"password": "SECRET_VALUE"}});
    let output = presence(&response).unwrap();
    assert_eq!(output["github_token"], true);
    assert_eq!(output["op_token"], Value::Null);
    assert_eq!(output["models"], json!(["openai_api_key"]));
    assert!(!output.to_string().contains("SECRET_VALUE"));
    assert_eq!(
        presence(&json!({"profile": null})).unwrap()["stored"],
        false
    );
    assert!(presence(&json!({})).is_err());
    assert!(presence(&json!({"profile": "invalid"})).is_err());
}

#[cfg(unix)]
#[test]
fn generated_signing_key_is_readable_by_openssh_when_available() {
    use std::os::unix::fs::OpenOptionsExt;
    let key = generate_signing_key("interop-fixture").unwrap();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("signing-key");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .unwrap();
    std::io::Write::write_all(&mut file, key.private.as_bytes()).unwrap();
    let output = match std::process::Command::new("ssh-keygen")
        .args(["-y", "-f"])
        .arg(path)
        .stdin(std::process::Stdio::null())
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => panic!("could not run the optional OpenSSH interoperability check: {error}"),
    };
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout)
            .unwrap()
            .split_whitespace()
            .take(2)
            .collect::<Vec<_>>(),
        key.public.split_whitespace().take(2).collect::<Vec<_>>()
    );
}

#[test]
fn structured_via_is_inline_and_invalid_paths_are_rejected() {
    let source = SHARED_VIA_PROFILE;
    validate_via(source).unwrap();
    let mut inputs = Inputs::parse_inline(
        &json!({"via_profile": source, "paseo_via_profile": source}).to_string(),
    )
    .unwrap();
    assert!(inputs.inline_via());
    let collected = Local::collect(None, &mut inputs);
    assert!(collected.via_explicit);
    assert_eq!(collected.via_profile, source.trim());
    assert!(Inputs::parse_inline(r#"{"via_profile":"/some/private/file.toml"}"#).is_err());
    assert!(Inputs::parse_inline(r#"{"paseo_via_profile":"invalid toml"}"#).is_err());
    assert!(validate_via("[services]\n").is_err());
}

#[test]
fn presence_keeps_nonsecret_identity() {
    let summary = presence(&json!({"profile":{"github":{"login":"ada"},"git":{"name":"Ada","email":"ada@example.test"}}})).unwrap();
    assert_eq!(summary["github_login"], "ada");
    assert_eq!(summary["git_name"], "Ada");
    assert_eq!(summary["git_email"], "ada@example.test");
}

#[test]
fn dedicated_login_requires_the_original_owner_and_exact_approved_target() {
    let owner = "a".repeat(64);
    let relay = "wss://relay.example.invalid";
    let manager = "5555555555555555555555555555555555555555555555555555555555555555";
    let fields = json!({
        "codex_login": json!({"auth_mode":"chatgpt","tokens":{"id_token":"SYNTHETIC_ID","access_token":"SYNTHETIC_ACCESS","refresh_token":"SYNTHETIC_ONLY","account_id":"SYNTHETIC_ACCOUNT"}}).to_string(),
        "codex_login_owner": owner, "codex_login_relay": relay, "codex_login_manager": manager,
    }).to_string();
    assert!(Inputs::parse_inline(&fields)
        .unwrap()
        .chatgpt_login(&owner, relay, manager)
        .unwrap()
        .is_some());
    assert!(Inputs::parse_inline(&fields)
        .unwrap()
        .chatgpt_login(&owner, "https://relay.example.invalid", manager)
        .unwrap()
        .is_some());
    assert!(Inputs::parse_inline(&fields)
        .unwrap()
        .chatgpt_login(&"b".repeat(64), relay, manager)
        .is_err());
    assert!(Inputs::parse_inline(&fields)
        .unwrap()
        .chatgpt_login(&owner, "wss://other.invalid", manager)
        .is_err());
    assert!(Inputs::parse_inline(&fields)
        .unwrap()
        .chatgpt_login(&owner, relay, &"b".repeat(64))
        .is_err());
    assert!(Inputs::parse_inline("{}")
        .unwrap()
        .chatgpt_login(&owner, relay, manager)
        .unwrap()
        .is_none());
}

#[test]
fn structured_cli_paths_remain_legacy_while_plugin_inline_mode_refuses_paths() {
    let text = json!({"via_profile": "/fixture/profile.toml", "paseo_via_profile": "/fixture/daemon.toml"}).to_string();
    let mut legacy = Inputs::parse(&text).unwrap();
    assert!(!legacy.inline_via());
    assert_eq!(legacy.via_profile_text(), None);
    assert_eq!(
        legacy.via_profile_path().as_deref(),
        Some("/fixture/profile.toml")
    );
    assert_eq!(
        legacy
            .secret("paseo_via_profile", "fixture")
            .unwrap()
            .as_deref(),
        Some("/fixture/daemon.toml")
    );
    assert!(Inputs::parse_inline(&text).is_err());
    let inline = json!({"via_profile": SHARED_VIA_PROFILE}).to_string();
    let mut plugin = Inputs::parse_inline(&inline).unwrap();
    assert!(plugin.inline_via());
    assert_eq!(plugin.via_profile_path(), None);
    assert_eq!(
        plugin.via_profile_text().as_deref(),
        Some(SHARED_VIA_PROFILE.trim())
    );
}

#[test]
fn daemon_presence_accepts_only_explicit_booleans_and_excludes_pairing_values() {
    let response = json!({"profile": null, "paseo": {"credential_presence":{"github_read_token":true,"via_profile":false,"op_token":"SECRET_NOT_A_BOOLEAN"},"password":"PRIVATE_PAIRING","offer":"PRIVATE_OFFER"}});
    let value = presence(&response).unwrap();
    assert_eq!(value["paseo_github_read_token"], true);
    assert_eq!(value["paseo_via_profile"], false);
    assert_eq!(value["paseo_op_token"], Value::Null);
    assert!(!value.to_string().contains("PRIVATE"));
    assert!(!value.to_string().contains("SECRET"));
    assert_eq!(value["gateway_pubkey"], Value::Null);
    let older =
        presence(&json!({"profile": null, "paseo": {"password":"PRIVATE_PAIRING"}})).unwrap();
    for name in [
        "paseo_github_read_token",
        "paseo_via_profile",
        "paseo_op_token",
    ] {
        assert_eq!(older[name], Value::Null);
    }
}

#[test]
fn structured_stdin_keeps_both_existing_inline_documents_without_the_new_flag() {
    let text = json!({"via_profile": SHARED_VIA_PROFILE, "paseo_via_profile": SHARED_VIA_PROFILE, "paseo_op_token":"SYNTHETIC_ONLY"}).to_string();
    let mut inputs = Inputs::parse(&text).unwrap();
    assert!(inputs.inline_via());
    assert_eq!(inputs.via_profile_path(), None);
    assert_eq!(
        inputs.via_profile_text().as_deref(),
        Some(SHARED_VIA_PROFILE.trim())
    );
    assert_eq!(
        inputs
            .secret("paseo_via_profile", "fixture")
            .unwrap()
            .as_deref(),
        Some(SHARED_VIA_PROFILE.trim())
    );
    assert!(
        inputs.inline_via(),
        "mode survives consuming the daemon field"
    );
}

#[test]
fn presence_reports_the_enrolled_gateway_without_pairing_values() {
    let gateway = nostr::Keys::generate().public_key().to_hex();
    let response = json!({"profile": null, "paseo": {"gateway_pubkey": gateway, "password": "PRIVATE_PAIRING", "offer_url": "PRIVATE_OFFER", "server_id": "PRIVATE_SERVER"}});
    let value = presence(&response).unwrap();
    assert_eq!(value["gateway_pubkey"], json!(gateway));
    assert!(!value.to_string().contains("PRIVATE"));
    // Anything but a public key is no gateway.
    for invalid in [json!("not-a-key"), json!(42), Value::Null] {
        let value =
            presence(&json!({"profile": null, "paseo": {"gateway_pubkey": invalid}})).unwrap();
        assert_eq!(value["gateway_pubkey"], Value::Null);
    }
    assert_eq!(
        presence(&json!({"profile": null})).unwrap()["gateway_pubkey"],
        Value::Null
    );
}

#[test]
fn pairing_json_carries_the_link_and_its_qr_modules() {
    let secret = super::super::Secret {
        password: Zeroizing::new("PRIVATE_PASSWORD".into()),
        link: Zeroizing::new(
            "https://app.paseo.sh/#connect=relay%3A%2F%2Frelay.example%3A443%2Fsrv%3Fkey%3Dk%26ssl%3Dtrue%26password%3DPRIVATE_PASSWORD".into(),
        ),
    };
    let output = super::super::pairing_json(&secret).unwrap();
    let value: Value = serde_json::from_str(output.as_str()).unwrap();
    assert_eq!(value["link"], json!(secret.link.as_str()));
    let rows: Vec<&str> = value["qr"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row.as_str().unwrap())
        .collect();
    // A square of 0/1 modules, version 1 (21) or larger in steps of 4.
    assert!(rows.len() >= 21 && (rows.len() - 21).is_multiple_of(4));
    assert!(rows
        .iter()
        .all(|row| row.len() == rows.len() && row.bytes().all(|b| b == b'0' || b == b'1')));
    // The three finder patterns sit in the corners, dark side out.
    let last = rows.len() - 7;
    for (y, x) in [(0, 0), (0, last), (last, 0)] {
        assert_eq!(&rows[y][x..x + 7], "1111111");
        assert_eq!(&rows[y + 1][x..x + 7], "1000001");
        assert_eq!(&rows[y + 3][x..x + 7], "1011101");
        assert_eq!(&rows[y + 6][x..x + 7], "1111111");
    }
    // Only the link and the modules: no password field of its own.
    assert_eq!(value.as_object().unwrap().len(), 2);
}

#[tokio::test]
async fn owner_token_changes_are_partial_and_need_no_login() {
    for (value, expected) in [
        ("github_pat_fixture", json!("github_pat_fixture")),
        ("CLEAR", Value::Null),
    ] {
        let input = json!({"github_owner": "Example-Org", "github_owner_token": value});
        let mut prompt = Inputs::parse(&input.to_string()).unwrap();
        // An unreachable GitHub API: an owner-only patch must not look up a login.
        let change = updated_profile(&mut prompt, base(), "", &local(), None)
            .await
            .unwrap();
        assert_eq!(
            change.profile["github"],
            json!({"owner_tokens": {"example-org": expected}})
        );
    }
}

#[tokio::test]
async fn owner_tokens_are_validated_without_echoing_them() {
    for (owner, token) in [
        ("example-org", "ghp_classicfixture"),
        ("example-org", "github_pat_"),
        ("example-org", "github_pat_bad fixture"),
        ("-bad", "github_pat_fixture"),
        ("a/b", "github_pat_fixture"),
    ] {
        let input = json!({"github_owner": owner, "github_owner_token": token});
        let mut prompt = Inputs::parse(&input.to_string()).unwrap();
        let error = updated_profile(&mut prompt, base(), "", &local(), None)
            .await
            .err()
            .expect("refused")
            .to_string();
        assert!(!error.contains("fixture"), "{error}");
    }
    for input in [
        json!({"github_owner": "example-org"}),
        json!({"github_owner_token": "github_pat_fixture"}),
    ] {
        assert!(Inputs::parse(&input.to_string()).is_err());
    }
}

#[test]
fn presence_lists_token_owner_names_only() {
    let shown = presence(&json!({"profile": {"github": {
        "token_owners": ["example-org", "github_pat_leak", 7],
        "owner_tokens": {"example-org": "github_pat_leak"},
    }}}))
    .unwrap();
    assert_eq!(shown["github_token_owners"], json!(["example-org"]));
    assert!(!shown.to_string().contains("github_pat_"));
    let older = presence(&json!({"profile": {"github": {}}})).unwrap();
    assert_eq!(older["github_token_owners"], Value::Null);
}

#[tokio::test]
async fn the_terminal_update_adds_an_owner_token() {
    let mut steps = vec![
        ("New GitHub token", None),
        ("GitHub owner", Some("Example-Org")),
        ("Token for that owner", Some("github_pat_fixture")),
        ("New 1Password service account token", None),
    ];
    steps.extend(
        [
            "Claude subscription token",
            "Anthropic API key",
            "Codex access token",
            "OpenAI API key",
            "OpenRouter API key",
        ]
        .map(|label| (label, None)),
    );
    let mut script = Script::new(&steps);
    let change = updated_profile(&mut script, base(), "", &local(), None)
        .await
        .unwrap();
    assert!(script.finished());
    assert_eq!(
        change.profile["github"],
        json!({"owner_tokens": {"example-org": "github_pat_fixture"}})
    );
}
