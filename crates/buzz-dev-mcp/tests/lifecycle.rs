//! Exercise both MCP lifecycles against the shipped stdio server, without an LLM.
use serde_json::{json, Value};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

struct Server {
    child: Child,
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
    work: tempfile::TempDir,
    meta: Option<Value>,
}

impl Server {
    fn start(meta: Option<Value>) -> Self {
        Self::start_with(meta, |_| {})
    }

    fn start_with(meta: Option<Value>, configure: impl FnOnce(&mut Command)) -> Self {
        let work = tempfile::tempdir().unwrap();
        std::fs::write(work.path().join("fixture.txt"), "sunflower\n").unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_buzz-dev-mcp"));
        configure(&mut command);
        let mut child = command
            .current_dir(work.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        Self {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()).lines(),
            child,
            work,
            meta,
        }
    }

    async fn request(&mut self, id: u32, method: &str, mut params: Value) -> Value {
        if let Some(meta) = &self.meta {
            params["_meta"] = meta.clone();
        }
        let frame = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params});
        self.input
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
        let line = timeout(Duration::from_secs(10), self.output.next_line())
            .await
            .expect("server response deadline")
            .unwrap()
            .expect("server closed stdout");
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["id"], id);
        response
    }

    async fn check_tools_and_shutdown(mut self) {
        let listed = self.request(2, "tools/list", json!({})).await;
        let tools = listed["result"]["tools"].as_array().unwrap();
        for name in ["shell", "read_file", "str_replace"] {
            assert!(tools.iter().any(|tool| tool["name"] == name), "{listed}");
        }
        let read = self
            .request(
                3,
                "tools/call",
                json!({
                    "name":"read_file", "arguments":{"path":"fixture.txt"}
                }),
            )
            .await;
        assert!(read["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("sunflower"));
        let edit = self.request(4, "tools/call", json!({
            "name":"str_replace", "arguments":{"path":"fixture.txt", "old_str":"sunflower", "new_str":"orchid"}
        })).await;
        assert!(edit.get("error").is_none(), "{edit}");
        assert_eq!(
            std::fs::read_to_string(self.work.path().join("fixture.txt")).unwrap(),
            "orchid\n"
        );
        let bad = self
            .request(
                5,
                "tools/call",
                json!({
                    "name":"read_file", "arguments":{}
                }),
            )
            .await;
        assert_eq!(bad["result"]["isError"], true, "{bad}");
        // A rejected tool call must leave the connection usable.
        let listed = self.request(6, "tools/list", json!({})).await;
        assert!(listed["result"]["tools"].is_array(), "{listed}");
        drop(self.input);
        let status = timeout(Duration::from_secs(10), self.child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(status.success(), "{status}");
    }
}

#[tokio::test]
async fn legacy_initialize_preserves_tools() {
    for version in ["2024-11-05", "2025-11-25"] {
        let mut server = Server::start(None);
        let reply = server
            .request(
                1,
                "initialize",
                json!({
                    "protocolVersion":version, "capabilities":{},
                    "clientInfo":{"name":"legacy-client", "version":"1"}
                }),
            )
            .await;
        assert_eq!(reply["result"]["protocolVersion"], version, "{reply}");
        server
            .input
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
            .await
            .unwrap();
        server.check_tools_and_shutdown().await;
    }
}

#[tokio::test]
async fn discover_preserves_tools() {
    let mut server = Server::start(Some(json!({
        "io.modelcontextprotocol/protocolVersion":"2026-07-28",
        "io.modelcontextprotocol/clientInfo":{"name":"discovery-client", "version":"1"},
        "io.modelcontextprotocol/clientCapabilities":{}
    })));
    let reply = server.request(1, "server/discover", json!({})).await;
    assert!(
        reply["result"]["supportedVersions"]
            .as_array()
            .unwrap()
            .contains(&json!("2026-07-28")),
        "{reply}"
    );
    assert_eq!(
        reply["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "buzz-dev-mcp"
    );
    server.check_tools_and_shutdown().await;
}

async fn cleared_server(env_json: &str) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let env_file = dir.path().join("env.json");
    std::fs::write(&env_file, env_json).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let mut server = Server::start_with(None, |command| {
        command
            .env_clear()
            .env("PATH", &path)
            .env("BUZZ_ACP_MCP_ENV_FILE", &env_file);
    });
    server
        .request(
            1,
            "initialize",
            json!({
                "protocolVersion":"2025-11-25", "capabilities":{},
                "clientInfo":{"name":"cleared-client", "version":"1"}
            }),
        )
        .await;
    server
        .input
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();
    server
}

#[cfg(unix)]
#[tokio::test]
async fn isolated_mcp_names_refuse_local_startup_when_the_bridge_is_absent() {
    let dir = tempfile::tempdir().unwrap();
    let env_file = dir.path().join("env.json");
    std::fs::write(
        &env_file,
        r#"[{"name":"ANTHROPIC_API_KEY","value":"synthetic-provider-value"}]"#,
    )
    .unwrap();
    let request = dir.path().join("initialize.jsonl");
    let initialize = json!({
        "jsonrpc":"2.0", "id":1, "method":"initialize",
        "params":{"protocolVersion":"2025-11-25", "capabilities":{},
                  "clientInfo":{"name":"synthetic", "version":"1"}}
    });
    std::fs::write(&request, format!("{initialize}\n")).unwrap();
    for name in ["buzz-dev-mcp", "buzz-mcp"] {
        let link = dir.path().join(name);
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_buzz-dev-mcp"), &link).unwrap();
        let mut command = Command::new(link);
        command
            .current_dir(dir.path())
            .env_clear()
            .env("BUZZ_TOOLS_SOCKET", "absent.sock")
            .env("BUZZ_ACP_MCP_ENV_FILE", &env_file)
            .stdin(std::fs::File::open(&request).unwrap())
            .kill_on_drop(true);
        let output = timeout(Duration::from_secs(5), command.output())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{name}");
        assert!(output.stdout.is_empty(), "{name} answered MCP locally");
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("tools bridge unavailable"), "{name}");
        assert!(!error.contains("synthetic-provider-value"));
    }
}

/// Adapters such as Codex and buzz-agent start the server from a cleared
/// environment. buzz-acp's credentials then reach the shell only through the
/// file named by `BUZZ_ACP_MCP_ENV_FILE`.
#[tokio::test]
async fn env_file_reaches_the_shell_of_a_cleared_server() {
    let mut server =
        cleared_server(r#"[{"name":"BUZZ_TEST_SEALED","value":"synthetic-sealed-value"}]"#).await;
    let shell = server
        .request(
            2,
            "tools/call",
            json!({
                "name":"shell",
                "arguments":{"command":"printf '%s|%s' \"$BUZZ_TEST_SEALED\" \"${BUZZ_ACP_MCP_ENV_FILE:-unset}\""}
            }),
        )
        .await;
    assert!(
        shell.to_string().contains("synthetic-sealed-value|unset"),
        "{shell}"
    );
    server.check_tools_and_shutdown().await;
}

#[tokio::test]
async fn both_cli_shims_skip_the_private_env_and_mcp_startup() {
    let mut server = cleared_server("[]").await;

    for name in ["ghost-kitchen", "buzz"] {
        let usage = format!("Usage: {name} messages send");
        for (args, code, expected) in [
            ("messages send --help", 0, usage.as_str()),
            (
                "--version",
                0,
                concat!("ghost-kitchen ", env!("CARGO_PKG_VERSION")),
            ),
            ("--invalid-option", 1, "user_error"),
        ] {
            // Restrict PATH to the session's shim directory. The fixture is
            // invalid as a harness env file and the bridge socket is absent.
            let command = format!(
                "PATH=${{PATH%%:*}} BUZZ_ACP_MCP_ENV_FILE=fixture.txt BUZZ_TOOLS_SOCKET=missing.sock {name} {args}"
            );
            let reply = server
                .request(
                    2,
                    "tools/call",
                    json!({
                        "name":"shell", "arguments":{"command":command, "timeout_ms":5000}
                    }),
                )
                .await;
            let result: Value =
                serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(result["exit_code"], code, "{command}: {result}");
            let stream = if code == 0 { "stdout" } else { "stderr" };
            assert!(
                result[stream].as_str().unwrap().contains(expected),
                "{command}: {result}"
            );
        }
    }
    server.check_tools_and_shutdown().await;
}

#[tokio::test]
async fn malformed_env_file_stops_startup_without_quoting_it() {
    let dir = tempfile::tempdir().unwrap();
    let env_file = dir.path().join("env.json");
    std::fs::write(&env_file, "synthetic-secret-content").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_buzz-dev-mcp"))
        .env("BUZZ_ACP_MCP_ENV_FILE", &env_file)
        .stdin(Stdio::null())
        .output();
    let output = timeout(Duration::from_secs(10), output)
        .await
        .unwrap()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("BUZZ_ACP_MCP_ENV_FILE"), "{stderr}");
    assert!(!stderr.contains("synthetic-secret-content"), "{stderr}");
}

#[tokio::test]
async fn swarm_provider_uses_sealed_credentials_and_has_no_generic_tools() {
    for discovery in [false, true] {
        assert_parent_tools(discovery).await;
    }
}

async fn assert_parent_tools(discovery: bool) {
    use nostr::Keys;
    let agent = Keys::generate();
    let owner = Keys::generate();
    let auth = buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("sealed.json");
    let input = json!([
        {"name":"BUZZ_CODER_CHANNEL","value":"11111111-2222-4333-8444-555555555555"},
        {"name":"BUZZ_CODER_THREAD","value":"a".repeat(64)},
        {"name":"BUZZ_CODER_SECRET","value":Keys::generate().secret_key().to_secret_hex()},
        {"name":"BUZZ_CODER_MANAGER","value":Keys::generate().public_key().to_hex()},
        {"name":"BUZZ_PRIVATE_KEY","value":agent.secret_key().to_secret_hex()},
        {"name":"BUZZ_AUTH_TAG","value":auth}
    ]);
    std::fs::write(&file, input.to_string()).unwrap();
    let mut server = Server::start_with(None, |cmd| {
        cmd.arg("--swarm")
            .env_clear()
            .env("BUZZ_ACP_MCP_ENV_FILE", &file)
            .env("BUZZ_RELAY_URL", "ws://127.0.0.1:1")
            .env("BUZZ_TOOLS_SOCKET", "/absent");
        if discovery {
            cmd.env("BUZZ_CODER_CONNECTOR_ACCESS", "1");
        }
    });
    let reply = server
        .request(
            1,
            "initialize",
            json!({"protocolVersion":"2025-11-25","capabilities":{},
        "clientInfo":{"name":"coder","version":"1"}}),
        )
        .await;
    assert_eq!(reply["result"]["serverInfo"]["name"], "buzz-swarm");
    server
        .input
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();
    let reply = server.request(2, "tools/list", json!({})).await;
    let mut names: Vec<_> = reply["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    names.sort();
    let mut expected = vec![
        "add", "cancel", "handoff", "message", "personas", "spawn", "status",
    ];
    if discovery {
        expected.insert(2, "connector_access");
    }
    assert_eq!(names, expected);
    let rejected = server
        .request(
            3,
            "tools/call",
            json!({"name":"spawn","arguments":{"channel_id":"override","tasks":[],"title":"test"}}),
        )
        .await;
    assert!(rejected.get("error").is_some() || rejected["result"]["isError"] == true);
    let overlapping = server
        .request(
            4,
            "tools/call",
            json!({
                "name":"spawn",
                "arguments":{
                    "title":"overlap",
                    "tasks":[
                        {"persona":agent.public_key().to_hex(),"brief":"a","role":"builder","owned_paths":["crates/a"]},
                        {"persona":agent.public_key().to_hex(),"brief":"b","role":"builder","owned_paths":["crates/a/src/lib.rs"]}
                    ]
                }
            }),
        )
        .await;
    assert!(overlapping.get("error").is_some() || overlapping["result"]["isError"] == true);
    let bad_add = server
        .request(
            5,
            "tools/call",
            json!({
                "name":"add",
                "arguments":{
                    "swarm_id":"not-a-uuid",
                    "tasks":[{"persona":agent.public_key().to_hex(),"brief":"a"}]
                }
            }),
        )
        .await;
    assert!(bad_add.get("error").is_some() || bad_add["result"]["isError"] == true);
    server.child.kill().await.unwrap();
}

#[tokio::test]
async fn swarm_worker_can_only_reply_in_its_assigned_thread() {
    use axum::{routing::post, Json, Router};
    use nostr::{Event, Keys};
    let agent = Keys::generate();
    let owner = Keys::generate();
    let auth = buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap();
    let channel = "11111111-2222-4333-8444-555555555555";
    let root = "b".repeat(64);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("worker.json");
    let input = json!([
        {"name":"BUZZ_CODER_CHANNEL","value":channel},
        {"name":"BUZZ_CODER_THREAD","value":root},
        {"name":"BUZZ_CODER_VERIFY","value":Keys::generate().public_key().to_hex()},
        {"name":"BUZZ_PRIVATE_KEY","value":agent.secret_key().to_secret_hex()},
        {"name":"BUZZ_AUTH_TAG","value":auth}
    ]);
    std::fs::write(&file, input.to_string()).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = format!("ws://{}", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/events",
        post(move |Json(event): Json<Event>| {
            let tx = tx.clone();
            async move {
                tx.send(event).await.unwrap();
                Json(json!({"accepted":true}))
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut server = Server::start_with(None, |cmd| {
        cmd.arg("--swarm-reply")
            .env_clear()
            .env("BUZZ_ACP_MCP_ENV_FILE", &file)
            .env("BUZZ_RELAY_URL", relay)
            .env("BUZZ_TOOLS_SOCKET", "/absent");
    });
    let initialized = server.request(1, "initialize",json!({
        "protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"worker","version":"1"}
    })).await;
    assert_eq!(
        initialized["result"]["serverInfo"]["name"],
        "buzz-swarm-reply"
    );
    server
        .input
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();
    let tools = server.request(2, "tools/list", json!({})).await;
    assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 1);
    assert_eq!(tools["result"]["tools"][0]["name"], "reply");
    let rejected = server.request(3, "tools/call",json!({"name":"reply","arguments":{"thread_root":"a".repeat(64),"message":"elsewhere"}})).await;
    assert!(rejected.get("error").is_some() || rejected["result"]["isError"] == true);
    let sent = server
        .request(
            4,
            "tools/call",
            json!({"name":"reply","arguments":{"message":"tests passed"}}),
        )
        .await;
    let event = rx.try_recv().expect("signed result posted before receipt");
    event.verify().unwrap();
    assert_eq!(event.pubkey, agent.public_key());
    assert_eq!(event.content, "tests passed");
    assert!(event.tags.iter().any(|t| t.as_slice() == ["h", channel]));
    assert_eq!(
        buzz_core::nip10::parse_thread_markers(&event.tags).resolve(),
        Some((root.clone(), root))
    );
    assert!(sent["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains(&event.id.to_hex()));
    server.child.kill().await.unwrap();
    task.abort();
}
