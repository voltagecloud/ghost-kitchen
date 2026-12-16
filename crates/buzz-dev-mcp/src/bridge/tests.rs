use super::*;

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

const MARKER: &str = "SYNTHETIC_CRED_MARKER_unit";

#[test]
fn credential_names_are_recognised() {
    for name in [
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CODEX_ACCESS_TOKEN",
        "CODEX_HOME",
        "CLAUDE_CONFIG_DIR",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "OP_SERVICE_ACCOUNT_TOKEN",
        "VIA_CONFIG",
        "CHATGPT_REFRESH_TOKEN_URL",
        "codex_home",
    ] {
        assert!(is_credential_name(name), "{name}");
    }
    for name in [
        "PATH",
        "HOME",
        "BUZZ_PRIVATE_KEY",
        "BUZZ_AUTH_TAG",
        "BUZZ_RELAY_URL",
    ] {
        assert!(!is_credential_name(name), "{name}");
    }
}

#[test]
fn child_env_is_built_from_allow_lists_only() {
    let server = map(&[
        ("PATH", "/usr/bin"),
        ("HOME", "/home/agent"),
        ("LANG", "C"),
        ("LC_ALL", "C"),
        ("CLAUDE_CODE_OAUTH_TOKEN", MARKER),
        ("CODEX_ACCESS_TOKEN", MARKER),
        ("OPENAI_API_KEY", MARKER),
        ("RANDOM_SERVER_VAR", "x"),
        ("BUZZ_TOOLS_ENV_ALLOW", "EXTRA_OK,EXTRA_TOKEN"),
        ("EXTRA_OK", "ok"),
        ("EXTRA_TOKEN", MARKER),
    ]);
    let client = map(&[
        ("BUZZ_RELAY_URL", "ws://relay"),
        ("BUZZ_PRIVATE_KEY", "nsec-synthetic"),
        ("CODEX_ACCESS_TOKEN", MARKER),
        ("CLAUDE_CONFIG_DIR", "/var/lib/buzz/claude-account"),
        ("CODEX_HOME", "/home/agent/.codex"),
        ("ARBITRARY", "x"),
        ("LD_PRELOAD", "/evil.so"),
    ]);
    let env = build_child_env(&server, &client, Path::new("/home/agent"));
    assert_eq!(env.get("PATH").map(String::as_str), Some("/usr/bin"));
    assert_eq!(env.get("LC_ALL").map(String::as_str), Some("C"));
    assert_eq!(env.get("EXTRA_OK").map(String::as_str), Some("ok"));
    assert_eq!(
        env.get("BUZZ_RELAY_URL").map(String::as_str),
        Some("ws://relay")
    );
    assert_eq!(
        env.get("BUZZ_WORKSPACE").map(String::as_str),
        Some("/home/agent")
    );
    for (k, v) in &env {
        assert!(!v.contains(MARKER), "{k} carries a credential");
        assert!(!is_credential_name(k), "{k}");
    }
    for absent in [
        "RANDOM_SERVER_VAR",
        "ARBITRARY",
        "LD_PRELOAD",
        "EXTRA_TOKEN",
    ] {
        assert!(!env.contains_key(absent), "{absent}");
    }
}

#[test]
fn connector_never_sends_a_model_credential() {
    let local = map(&[
        ("BUZZ_RELAY_URL", "ws://relay"),
        ("BUZZ_PRIVATE_KEY", "nsec-synthetic"),
        ("CLAUDE_CODE_OAUTH_TOKEN", MARKER),
        ("CODEX_ACCESS_TOKEN", MARKER),
        // An operator who lists a credential name in the forward list still sends nothing.
        (
            "BUZZ_TOOLS_ENV_ALLOW",
            "CODEX_ACCESS_TOKEN,CLAUDE_CODE_OAUTH_TOKEN",
        ),
        ("BUZZ_ACP_MCP_FORWARD_ENV", "CODEX_ACCESS_TOKEN"),
        ("BUZZ_ACP_MCP_ENV_FILE", "/tmp/x"),
        ("PATH", "/usr/bin"),
    ]);
    let sent = client_env(&local);
    assert!(sent.values().all(|v| !v.contains(MARKER)));
    assert!(sent.contains_key("BUZZ_PRIVATE_KEY"));
    assert!(
        !sent.contains_key("BUZZ_ACP_MCP_ENV_FILE"),
        "env-file path stays in the provider"
    );
    assert!(
        !sent.contains_key("PATH"),
        "provider PATH is not a tools PATH"
    );
}

#[test]
fn cwd_cannot_leave_the_workspace() {
    let ws = tempfile::tempdir().unwrap();
    let ws_path = std::fs::canonicalize(ws.path()).unwrap();
    std::fs::create_dir(ws_path.join("sub")).unwrap();
    assert_eq!(
        resolve_cwd(&ws_path, Some(ws_path.join("sub").to_str().unwrap())),
        ws_path.join("sub")
    );
    assert_eq!(resolve_cwd(&ws_path, Some("/")), ws_path);
    assert_eq!(resolve_cwd(&ws_path, Some("/nonexistent")), ws_path);
    assert_eq!(resolve_cwd(&ws_path, None), ws_path);
}

async fn start(mut snapshot: BTreeMap<String, String>) -> (tempfile::TempDir, PathBuf) {
    // The bridge needs Bash and coreutils. Use only system directories, including NixOS.
    snapshot.insert(
        "PATH".into(),
        "/usr/bin:/bin:/run/current-system/sw/bin".into(),
    );
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("tools.sock");
    let (s, ws) = (sock.clone(), std::fs::canonicalize(dir.path()).unwrap());
    tokio::spawn(async move { serve_with(&s, &ws, snapshot).await });
    for _ in 0..100 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (dir, sock)
}

#[tokio::test]
async fn exec_runs_with_allow_listed_env_even_if_the_server_env_is_dirty() {
    let (_dir, sock) = start(map(&[
        ("CLAUDE_CODE_OAUTH_TOKEN", MARKER),
        ("CODEX_ACCESS_TOKEN", MARKER),
    ]))
    .await;
    let out = exec(
        &sock,
        vec!["-c".into(), "env; echo err >&2; exit 7".into()],
        BTreeMap::new(),
        None,
    )
    .await
    .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.code, 7);
    assert!(text.contains("BUZZ_WORKSPACE="), "{text}");
    assert!(
        !text.contains(MARKER) && !text.contains("CODEX_") && !text.contains("CLAUDE_"),
        "{text}"
    );
    assert_eq!(out.stderr, b"err\n");
}

#[tokio::test]
async fn bridge_rejects_a_request_without_a_valid_header() {
    use tokio::io::AsyncReadExt as _;
    let (_dir, sock) = start(BTreeMap::new()).await;
    for request in [
        &b"GET / HTTP/1.0\n"[..],
        b"{\"v\":2,\"mode\":\"exec\"}\n",
        b"{}\n",
        b"no newline",
    ] {
        let mut s = UnixStream::connect(&sock).await.unwrap();
        s.write_all(request).await.unwrap();
        s.shutdown().await.unwrap();
        let mut reply = String::new();
        s.read_to_string(&mut reply).await.unwrap();
        assert!(reply.contains("\"error\""), "{reply}");
        assert!(!reply.contains(MARKER));
    }
}

#[tokio::test]
async fn exec_cannot_choose_a_credential_through_the_client_env() {
    let (_dir, sock) = start(BTreeMap::new()).await;
    let extra = map(&[("CODEX_ACCESS_TOKEN", MARKER), ("BUZZ_RELAY_URL", "ws://r")]);
    // `exec` merges `extra` after the local filter; the server must still drop it.
    let out = exec(&sock, vec!["-c".into(), "env".into()], extra, None)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("BUZZ_RELAY_URL=ws://r") && !text.contains(MARKER),
        "{text}"
    );
}

#[tokio::test]
async fn output_frames_are_bounded_per_frame() {
    let (_dir, sock) = start(BTreeMap::new()).await;
    let out = exec(
        &sock,
        vec!["-c".into(), "head -c 300000 /dev/zero | tr '\\0' a".into()],
        BTreeMap::new(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(out.stdout.len(), 300_000);
}
