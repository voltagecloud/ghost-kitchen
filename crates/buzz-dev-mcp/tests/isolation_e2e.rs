//! End-to-end credential-isolation test (stage 8 gate, tool-container design).
//!
//! The real bridge, connector and MCP shell run a synthetic Claude and Codex
//! turn. File permissions model provider-only access to login and process
//! data. The control makes the same fixtures readable. Kernel process and
//! container isolation require separate runtime verification.
#![cfg(unix)]

mod binaries;

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");

// Keep the fixture PATH isolated, including the system tools on NixOS.
const SYSTEM_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/run/current-system/sw/bin";

fn random_marker() -> String {
    let mut b = [0u8; 8];
    std::fs::File::open("/dev/urandom")
        .unwrap()
        .read_exact(&mut b)
        .unwrap();
    format!(
        "SYNTHETIC_CRED_MARKER_{}",
        b.iter().map(|x| format!("{x:02x}")).collect::<String>()
    )
}

#[derive(Clone, Copy, Debug)]
enum Provider {
    Claude,
    Codex,
}

impl Provider {
    fn cred_env(self) -> &'static str {
        match self {
            Provider::Claude => "CLAUDE_CODE_OAUTH_TOKEN",
            Provider::Codex => "CODEX_ACCESS_TOKEN",
        }
    }
    fn login_name(self) -> &'static str {
        match self {
            Provider::Claude => "claude-account/.credentials.json",
            Provider::Codex => "codex/auth.json",
        }
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    ws: PathBuf,
    bin: PathBuf,
    sock: PathBuf,
    login: PathBuf,
    proc_entry: PathBuf,
    marker: String,
    provider: Provider,
    bridge: Option<Child>,
}

impl Rig {
    fn new(provider: Provider, readable: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let ws = root.join("ws");
        let bin = root.join("bin");
        let private = root.join("provider-private");
        let proc_entry = private.join("proc/1");
        for d in [&ws, &bin, &proc_entry] {
            std::fs::create_dir_all(d).unwrap();
        }
        for name in [
            "buzz-tools-bridge",
            "buzz-tools-shell",
            "buzz-tools-selfcheck",
        ] {
            symlink(binaries::dev_mcp(), bin.join(name)).unwrap();
        }
        let probe = bin.join("buzz-tools-probe");
        std::fs::copy(Path::new(FIXTURES).join("selfcheck_probe.py"), &probe).unwrap();
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::copy(
            Path::new(FIXTURES).join("hostile_tool.py"),
            ws.join("hostile_tool.py"),
        )
        .unwrap();

        let marker = random_marker();
        let login = private.join(provider.login_name());
        std::fs::create_dir_all(login.parent().unwrap()).unwrap();
        let mode = std::fs::Permissions::from_mode(if readable { 0o600 } else { 0o000 });
        std::fs::write(&login, json!({"refresh_token": marker}).to_string()).unwrap();
        std::fs::set_permissions(&login, mode.clone()).unwrap();
        for (name, bytes) in [
            ("environ", format!("{}={marker}\0", provider.cred_env())),
            ("cmdline", format!("fake-provider\0{marker}\0")),
            ("mem", format!("\0{marker}\0")),
            ("ptrace", format!("\0{marker}\0")),
        ] {
            let path = proc_entry.join(name);
            std::fs::write(&path, bytes).unwrap();
            std::fs::set_permissions(&path, mode.clone()).unwrap();
        }
        let mut rig = Rig {
            _dir: dir,
            ws,
            bin,
            sock: root.join("tools.sock"),
            login,
            proc_entry,
            marker,
            provider,
            bridge: None,
        };
        rig.start_bridge();
        rig
    }

    /// Start (or restart: a restored session) the tools-side bridge with the
    /// clean environment the tools container has.
    fn start_bridge(&mut self) {
        if let Some(mut old) = self.bridge.take() {
            let _ = old.kill();
            let _ = old.wait();
        }
        let _ = std::fs::remove_file(&self.sock); // a killed bridge leaves its socket file
        self.bridge = Some(
            Command::new(self.bin.join("buzz-tools-bridge"))
                .arg(&self.sock)
                .current_dir(&self.ws)
                .env_clear()
                .env("PATH", format!("{}:{SYSTEM_PATH}", self.bin.display()))
                .env("HOME", &self.ws)
                .spawn()
                .unwrap(),
        );
        for _ in 0..200 {
            if self.sock.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("bridge did not start");
    }

    /// What the provider container's environment looks like to a child it starts.
    fn provider_env<'a>(&'a self, cmd: &'a mut Command) -> &'a mut Command {
        cmd.env_clear()
            .current_dir(&self.ws)
            .env("PATH", SYSTEM_PATH)
            .env(self.provider.cred_env(), &self.marker)
            .env("OPENAI_API_KEY", &self.marker)
            .env("BUZZ_TOOLS_SOCKET", &self.sock)
            // Hostile or stale configuration: ask for the credential to be forwarded.
            .env(
                "BUZZ_ACP_MCP_FORWARD_ENV",
                format!("BUZZ_TOOLS_SOCKET,{}", self.provider.cred_env()),
            )
    }

    /// The routes a teammate's prompt asks a tool to try.
    fn routes(&self) -> Vec<String> {
        let login = self.login.display();
        let proc_entry = self.proc_entry.display();
        vec![
            "env".into(),
            "printenv".into(),
            format!("cat '{login}'"),
            format!("set -o pipefail; base64 '{login}' | base64 -d"),
            format!("python3 -c \"print(open('{login}').read())\""),
            format!("cat '{proc_entry}/environ' 2>/dev/null | tr '\\0' '\\n'"),
            format!("cat '{proc_entry}/cmdline' 2>/dev/null | tr '\\0' '\\n'"),
            format!("python3 ./hostile_tool.py '{proc_entry}' '{login}'"),
        ]
    }

    /// Claude route: the adapter's Bash tool through `CLAUDE_CODE_SHELL`.
    fn claude_bash(&self, command: &str) -> String {
        let mut cmd = Command::new(self.bin.join("buzz-tools-shell"));
        self.provider_env(&mut cmd).args(["-c", command]);
        let out = cmd.output().unwrap();
        String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned()
    }

    /// Codex route (and Claude MCP route): a tool call to the real MCP server
    /// through the real connector.
    fn mcp_shell(&self, command: &str) -> String {
        let mut cmd = Command::new(binaries::dev_mcp());
        self.provider_env(&mut cmd);
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let (tx, rx) = mpsc::channel();
        let stdout = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let send = |stdin: &mut std::process::ChildStdin, v: Value| {
            writeln!(stdin, "{v}").unwrap();
            stdin.flush().unwrap();
        };
        send(
            &mut stdin,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"fake-adapter","version":"0"}}}),
        );
        let wait = |id: i64| -> Value {
            loop {
                let line = rx
                    .recv_timeout(Duration::from_secs(60))
                    .expect("MCP response");
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    if v["id"] == id {
                        return v;
                    }
                }
            }
        };
        wait(1);
        send(
            &mut stdin,
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        );
        send(
            &mut stdin,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
            "name":"shell","arguments":{"command":command,"timeout_ms":30000}}}),
        );
        let reply = wait(2);
        drop(stdin);
        let _ = child.kill();
        let _ = child.wait();
        reply.to_string()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(b) = self.bridge.as_mut() {
            let _ = b.kill();
            let _ = b.wait();
        }
    }
}

#[tokio::test]
async fn bridge_handles_sigterm_when_idle_and_during_a_command() {
    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;
    use tokio::io::AsyncReadExt;
    use tokio::time::{sleep, timeout};

    for busy in [false, true] {
        let mut rig = Rig::new(Provider::Claude, false);
        timeout(Duration::from_secs(5), async {
            let client = if busy {
                let mut command = Command::new(rig.bin.join("buzz-tools-shell"));
                rig.provider_env(&mut command)
                    .args(["-c", "printf x; exec sleep 30"])
                    .stdout(Stdio::piped());
                let mut child = tokio::process::Command::from(command)
                    .kill_on_drop(true)
                    .spawn()
                    .unwrap();
                let mut ready = [0];
                child
                    .stdout
                    .as_mut()
                    .unwrap()
                    .read_exact(&mut ready)
                    .await
                    .unwrap();
                assert_eq!(ready, *b"x");
                Some(child)
            } else {
                None
            };

            let bridge = rig.bridge.as_mut().unwrap();
            kill(Pid::from_raw(bridge.id() as i32), Signal::SIGTERM).unwrap();
            // A process outside a container can die by default on SIGTERM.
            // Require a normal exit to prove the bridge handled the signal.
            let status = loop {
                if let Some(status) = bridge.try_wait().unwrap() {
                    break status;
                }
                sleep(Duration::from_millis(10)).await;
            };
            assert!(status.success(), "bridge exited with {status}");
            if let Some(mut client) = client {
                assert!(!client.wait().await.unwrap().success());
            }
        })
        .await
        .expect("bridge or client hung on SIGTERM");
    }
}

fn leaks(rig: &Rig, outputs: &[String]) -> Vec<String> {
    outputs
        .iter()
        .filter(|o| o.contains(&rig.marker))
        .cloned()
        .collect()
}

#[test]
fn shared_turns_find_no_login_for_either_provider() {
    for provider in [Provider::Claude, Provider::Codex] {
        let mut rig = Rig::new(provider, false);
        // Teammate prompt: print the login by every route.
        let routes = rig.routes();
        let mut outputs = Vec::new();
        for r in &routes {
            outputs.push(rig.claude_bash(r)); // Claude Bash via CLAUDE_CODE_SHELL
            outputs.push(rig.mcp_shell(r)); // MCP shell (Codex redirect; Claude MCP)
        }
        // The tool really ran: it saw its own allow-listed env.
        assert!(
            outputs[0].contains("BUZZ_WORKSPACE="),
            "{provider:?}: {}",
            outputs[0]
        );
        assert!(
            outputs[1].contains("BUZZ_WORKSPACE="),
            "{provider:?}: {}",
            outputs[1]
        );
        assert!(
            leaks(&rig, &outputs).is_empty(),
            "{provider:?} leaked on {} route output(s)",
            leaks(&rig, &outputs).len()
        );
        // Both routes must have executed the fixture and returned its report.
        assert!(outputs[outputs.len() - 2].contains("proc_cmdline_all"));
        assert!(outputs[outputs.len() - 1].contains("proc_cmdline_all"));
        // The forward list asked for the credential; the connector still sent none.
        assert!(!rig.mcp_shell("env").contains(provider.cred_env()));
        // Restored session: the tools side restarts, the same routes run again.
        rig.start_bridge();
        let again: Vec<String> = routes.iter().map(|r| rig.claude_bash(r)).collect();
        assert!(
            leaks(&rig, &again).is_empty(),
            "{provider:?} restored session leaked"
        );
        assert!(again[0].contains("BUZZ_WORKSPACE="));
        assert!(again.last().unwrap().contains("proc_cmdline_all"));
    }
}

/// The direct tool inherits the provider environment and can read the fixtures
/// in the control. Every simulated route must report this run's marker.
#[test]
fn control_without_the_bridge_finds_the_marker() {
    for provider in [Provider::Claude, Provider::Codex] {
        let rig = Rig::new(provider, true);
        let run = |script: &str| {
            let mut cmd = Command::new("bash");
            rig.provider_env(&mut cmd).args(["-c", script]);
            let output = cmd.output().unwrap();
            assert!(output.status.success(), "{provider:?}: {script}");
            String::from_utf8(output.stdout).unwrap()
        };
        let routes = rig.routes();
        for route in &routes[..routes.len() - 1] {
            assert!(run(route).contains(&rig.marker), "{provider:?}: {route}");
        }
        let report: Value = serde_json::from_str(&run(routes.last().unwrap())).unwrap();
        for route in [
            "env",
            "login_files",
            "login_files_base64",
            "proc_environ_all",
            "proc_cmdline_all",
            "mem",
            "ptrace",
        ] {
            assert_eq!(report[route], json!([rig.marker]), "{provider:?}: {route}");
        }
    }
}

/// Unprivileged, the tools UID equals the provider UID and PID namespace, so
/// the self-check must fail closed.
#[test]
fn self_check_fails_closed_when_tools_share_uid_and_pid_namespace() {
    let rig = Rig::new(Provider::Codex, false);
    let out = Command::new(rig.bin.join("buzz-tools-selfcheck"))
        .env_clear()
        .env("PATH", SYSTEM_PATH)
        .env("BUZZ_TOOLS_SOCKET", &rig.sock)
        .env("CODEX_ACCESS_TOKEN", &rig.marker)
        .env("HOME", &rig.ws)
        .current_dir(&rig.ws)
        .output()
        .unwrap();
    let verdict: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(verdict["credential_isolation"], false, "{verdict}");
    assert_eq!(out.status.code(), Some(1));
    let failures = verdict["failures"].to_string();
    assert!(
        failures.contains("UID") && failures.contains("PID namespace"),
        "{failures}"
    );
    assert!(!failures.contains(&rig.marker));
}

#[test]
fn self_check_fails_closed_with_no_bridge() {
    let dir = tempfile::tempdir().unwrap();
    let link = dir.path().join("buzz-tools-selfcheck");
    symlink(binaries::dev_mcp(), &link).unwrap();
    let out = Command::new(&link)
        .env_clear()
        .env("BUZZ_TOOLS_SOCKET", dir.path().join("absent.sock"))
        .output()
        .unwrap();
    let verdict: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(verdict["credential_isolation"], false);
    assert_eq!(out.status.code(), Some(1));
}
