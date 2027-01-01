//! Stop the real harness binary with `--checkpoint-on-stop` and a stub
//! `buzz-agent-checkpoint` on PATH, on shutdown and startup failure paths.
#![cfg(unix)]

mod binaries;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use nostr::EventBuilder;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;

const ADAPTER: &str = r#"#!/bin/sh
echo $$ > "$PROBE_DIR/adapter.pid"
# Never answer initialize, so SIGTERM arrives while startup is still running.
[ "$ADAPTER_MODE" = hang ] && exec sleep 60
[ "$ADAPTER_MODE" = fail ] && exit 17
read -r request
printf '%s\n' '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":2,"agentCapabilities":{},"authMethods":[]}}'
exec cat >/dev/null
"#;

// Records what had already happened when the harness started the checkpoint.
// A quarantine (after a failed save) records only that it ran.
const HELPER: &str = r#"#!/bin/sh
if [ "$1" = quarantine ]; then
  echo quarantine >> "$PROBE_DIR/checkpoint-runs"
  printf '{"version":1,"key":"developer/session/quarantine/id.tar.gz","sha256":"%064d","repositories":0,"bytes":0}' 0
  exit 0
fi
test "$1" = save || exit 64
echo save >> "$PROBE_DIR/checkpoint-runs"
{
  if kill -0 "$(cat "$PROBE_DIR/adapter.pid")" 2>/dev/null; then
    echo adapter=running
  else
    echo adapter=stopped
  fi
  if grep -q '"content":"offline"' "$PROBE_DIR/relay-events" 2>/dev/null; then
    echo presence=offline
  else
    echo presence=online
  fi
} > "$PROBE_DIR/checkpoint"
test "$CHECKPOINT_FAIL" = 1 && exit 3
printf '{"version":1,"key":"developer/session/id.tar.gz","sha256":"%064d","repositories":0,"bytes":0}' 0
"#;

#[derive(Clone, Copy, PartialEq)]
enum Stop {
    /// SIGTERM after startup: the main loop drains, then checkpoints.
    AfterReady,
    /// SIGTERM during adapter initialization: shutdown cancels startup.
    DuringStartup,
    /// Initialization fails before the harness can announce readiness.
    StartupFailure,
}

#[derive(Clone, Copy, PartialEq)]
enum Offline {
    Accept,
    Delayed,
    Reject,
    UnrelatedOnly,
    Disconnect,
}

struct Stopped {
    status: ExitStatus,
    /// Stub output, or `None` when the harness never ran the helper.
    checkpoint: Option<String>,
    logs: String,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn normal_stop_checkpoints_after_drain_and_offline_presence() {
    let stopped = stop(Stop::AfterReady, false).await;
    assert_eq!(stopped.status.code(), Some(0), "{}", stopped.logs);
    assert_eq!(
        stopped.checkpoint.as_deref(),
        Some("adapter=stopped\npresence=offline\n"),
        "{}",
        stopped.logs
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_waits_for_matching_offline_ok() {
    let stopped = stop_with_relay(Stop::AfterReady, false, Offline::Delayed).await;
    assert!(stopped.status.success(), "{}", stopped.logs);
    assert_eq!(
        stopped.checkpoint.as_deref(),
        Some("adapter=stopped\npresence=offline\n"),
        "{}",
        stopped.logs
    );
    assert!(
        stopped
            .logs
            .split_once("checkpoint_started")
            .is_some_and(|(before, _)| before.contains("presence set to offline")),
        "{}",
        stopped.logs
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_failure_still_checkpoints() {
    for (mode, warning) in [
        (Offline::Reject, "offline presence rejected"),
        (Offline::UnrelatedOnly, "offline presence timed out"),
        (Offline::Disconnect, "failed to set offline presence"),
    ] {
        let stopped = stop_with_relay(Stop::AfterReady, false, mode).await;
        assert!(stopped.status.success(), "{}", stopped.logs);
        assert!(stopped.logs.contains(warning), "{}", stopped.logs);
        assert!(!stopped.logs.contains("presence set to offline"));
        assert_eq!(
            stopped.checkpoint.as_deref(),
            Some("adapter=stopped\npresence=offline\n")
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_cancellation_still_checkpoints() {
    let stopped = stop(Stop::DuringStartup, false).await;
    assert_eq!(stopped.status.code(), Some(0), "{}", stopped.logs);
    assert!(stopped.checkpoint.is_some(), "{}", stopped.logs);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_checkpoint_fails_either_shutdown_path() {
    for path in [Stop::AfterReady, Stop::DuringStartup] {
        let stopped = stop(path, true).await;
        assert!(stopped.checkpoint.is_some(), "{}", stopped.logs);
        assert!(!stopped.status.success(), "{}", stopped.logs);
        assert!(stopped.logs.contains("exit_status"), "{}", stopped.logs);
        assert!(
            stopped.logs.contains("checkpoint_quarantined"),
            "{}",
            stopped.logs
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_failure_checkpoints_and_preserves_the_original_error() {
    for fail_checkpoint in [false, true] {
        let stopped = stop(Stop::StartupFailure, fail_checkpoint).await;
        assert!(!stopped.status.success(), "{}", stopped.logs);
        assert_eq!(
            stopped.checkpoint.as_deref(),
            Some("adapter=stopped\npresence=online\n")
        );
        assert!(
            stopped.logs.contains("all 1 agents failed to start"),
            "{}",
            stopped.logs
        );
        let records: Vec<serde_json::Value> = stopped
            .logs
            .lines()
            .filter_map(|line| {
                let envelope: serde_json::Value = serde_json::from_str(line).ok()?;
                serde_json::from_str(envelope["fields"]["record"].as_str()?).ok()
            })
            .collect();
        assert!(
            records
                .iter()
                .any(|record| record["event"] == "harness_stopped"
                    && record["details"]["reason"] == "startup_failed"),
            "{}",
            stopped.logs
        );
        let expected = if fail_checkpoint {
            "checkpoint_failed"
        } else {
            "checkpoint_saved"
        };
        assert!(
            records.iter().any(|record| record["event"] == expected),
            "{}",
            stopped.logs
        );
    }
}

async fn stop(path: Stop, fail: bool) -> Stopped {
    stop_with_relay(path, fail, Offline::Accept).await
}

async fn stop_with_relay(path: Stop, fail: bool, mode: Offline) -> Stopped {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let bin = dir.join("bin");
    std::fs::create_dir(&bin).unwrap();
    write_script(&dir.join("adapter"), ADAPTER);
    write_script(&bin.join("buzz-agent-checkpoint"), HELPER);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay_url = format!("ws://{}", listener.local_addr().unwrap());
    let relay = tokio::spawn(fake_relay(listener, dir.join("relay-events"), mode));

    let mut search_path = std::ffi::OsString::from(&bin);
    search_path.push(":");
    search_path.push(std::env::var_os("PATH").unwrap_or_default());
    let log = std::fs::File::create(dir.join("harness.log")).unwrap();
    let keys = nostr::Keys::generate();
    let mut child = tokio::process::Command::new(binaries::acp())
        .env_clear()
        .env("PATH", search_path)
        .env("PROBE_DIR", dir)
        .env(
            "ADAPTER_MODE",
            match path {
                Stop::DuringStartup => "hang",
                Stop::StartupFailure => "fail",
                Stop::AfterReady => "",
            },
        )
        .env("CHECKPOINT_FAIL", if fail { "1" } else { "0" })
        .args([
            "--private-key",
            &keys.secret_key().to_secret_hex(),
            "--relay-url",
            &relay_url,
            "--agent-command",
            dir.join("adapter").to_str().unwrap(),
            "--agent-args",
            "",
            "--checkpoint-on-stop",
            "--activity-log",
        ])
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    // "presence set to online" is logged in the same poll that signals
    // readiness (no await in between), so after it SIGTERM takes the
    // main-loop path rather than startup cancellation.
    let ready = || match path {
        Stop::AfterReady => std::fs::read_to_string(dir.join("harness.log"))
            .unwrap_or_default()
            .contains("presence set to online"),
        Stop::DuringStartup => dir.join("adapter.pid").exists(),
        Stop::StartupFailure => true,
    };
    tokio::time::timeout(Duration::from_secs(20), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("harness never reached the stop point: {}", logs(dir)));

    if path != Stop::StartupFailure {
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(child.id().unwrap() as i32),
            nix::sys::signal::Signal::SIGTERM,
        )
        .unwrap();
    }
    let status = tokio::time::timeout(Duration::from_secs(30), child.wait())
        .await
        .unwrap_or_else(|_| panic!("harness did not exit: {}", logs(dir)))
        .unwrap();
    relay.abort();
    let _ = relay.await;
    if mode == Offline::Delayed {
        assert!(dir.join("ack-ready").exists(), "{}", logs(dir));
        assert!(!dir.join("early-save").exists(), "{}", logs(dir));
    }
    // The stop hook runs exactly once; only a failed save is quarantined.
    assert_eq!(
        std::fs::read_to_string(dir.join("checkpoint-runs")).unwrap_or_default(),
        if fail { "save\nquarantine\n" } else { "save\n" },
        "{}",
        logs(dir)
    );
    Stopped {
        status,
        checkpoint: std::fs::read_to_string(dir.join("checkpoint")).ok(),
        logs: logs(dir),
    }
}

fn write_script(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn logs(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("harness.log")).unwrap_or_default()
}

/// Minimal relay: NIP-42 challenge, configurable offline reply, `EOSE` for every
/// subscription, and an empty result for every HTTP query. Published events
/// are appended to `events` before they are acknowledged.
async fn fake_relay(listener: TcpListener, events: PathBuf, mode: Offline) {
    let mut connections = tokio::task::JoinSet::new();
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        connections.spawn(serve(stream, events.clone(), mode));
    }
}

async fn serve(mut stream: TcpStream, events: PathBuf, mode: Offline) {
    let mut head = [0; 4096];
    let peeked = loop {
        let n = stream.peek(&mut head).await.unwrap_or(0);
        if n == 0 || n == head.len() || head[..n].windows(4).any(|w| w == b"\r\n\r\n") {
            break n;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    let head = String::from_utf8_lossy(&head[..peeked]).to_ascii_lowercase();
    if !head.contains("upgrade: websocket") {
        let length: usize = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(0);
        let mut request = Vec::new();
        let mut chunk = [0; 4096];
        while request
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .is_none_or(|end| request.len() < end + 4 + length)
        {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => request.extend_from_slice(&chunk[..n]),
            }
        }
        let response = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                        Content-Length: 2\r\nConnection: close\r\n\r\n[]";
        let _ = stream.write_all(response.as_bytes()).await;
        return;
    }
    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
        return;
    };
    let _ = ws
        .send(Message::Text(r#"["AUTH","challenge"]"#.into()))
        .await;
    while let Some(Ok(message)) = ws.next().await {
        let Ok(frame) = serde_json::from_str::<serde_json::Value>(message.to_text().unwrap_or(""))
        else {
            continue;
        };
        let reply = match frame[0].as_str() {
            Some("AUTH" | "EVENT") => {
                let offline = frame[1]["content"] == "offline";
                if offline && mode == Offline::Delayed {
                    hold_offline(&events).await;
                }
                let mut file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&events)
                    .unwrap();
                std::io::Write::write_all(&mut file, format!("{}\n", frame[1]).as_bytes()).unwrap();
                if offline {
                    match mode {
                        Offline::Delayed => {
                            hold_offline(&events).await;
                            std::fs::write(events.with_file_name("ack-ready"), "").unwrap();
                        }
                        Offline::UnrelatedOnly => {
                            // No matching OK will follow. Accepting any ID must fail the timeout assertion.
                            let unrelated = serde_json::json!(["OK", "0".repeat(64), true, ""]);
                            if ws
                                .send(Message::Text(unrelated.to_string().into()))
                                .await
                                .is_err()
                            {
                                return;
                            }
                            continue;
                        }
                        Offline::Disconnect => return,
                        Offline::Accept | Offline::Reject => {}
                    }
                }
                serde_json::json!([
                    "OK",
                    frame[1]["id"],
                    !offline || mode != Offline::Reject,
                    ""
                ])
            }
            Some("REQ") => serde_json::json!(["EOSE", frame[1]]),
            _ => continue,
        };
        if ws
            .send(Message::Text(reply.to_string().into()))
            .await
            .is_err()
        {
            return;
        }
    }
}

// Give a premature helper a chance to expose itself before each relay milestone.
async fn hold_offline(events: &Path) {
    let runs = events.with_file_name("checkpoint-runs");
    if tokio::time::timeout(Duration::from_millis(150), async {
        while !runs.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok()
    {
        std::fs::write(events.with_file_name("early-save"), "").unwrap();
    }
}

/// Exercise a long active first turn in the real `buzz-acp` binary: the
/// adapter edits a tracked file and adds a new file, writes build artifacts,
/// and stays busy (compiling). The harness triggers an intermediate save
/// before any idle point, skips the subsequent unchanged tick, and is then
/// killed abruptly with SIGKILL without a graceful stop. A fresh session
/// restores the verified intermediate archive and recovers both files.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_first_turn_sigkill_recovers_in_flight_edits_in_fresh_session() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let bin = dir.join("bin");
    let workspace = dir.join("workspace");
    let repo = workspace.join("order-up-repo");
    let s3_dir = dir.join("s3");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&s3_dir).unwrap();

    // Initialize a synthetic git repository with a tracked file and origin.
    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(["-c", "commit.gpgsign=false", "-C"])
            .arg(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {:?} failed", args);
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.name", "Order Up Fixture"]);
    run_git(&["config", "user.email", "fixture@example.invalid"]);
    run_git(&[
        "remote",
        "add",
        "origin",
        "ssh://git@ssh.github.com:443/example/order-up-repo.git",
    ]);
    std::fs::write(repo.join("tracked.rs"), "pub fn version() -> u32 { 1 }\n").unwrap();
    std::fs::write(repo.join(".gitignore"), "target/\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "feat: base commit"]);
    let head = run_git(&["rev-parse", "HEAD"]);
    run_git(&["update-ref", "refs/remotes/origin/main", &head]);

    // Local fake `aws` CLI storing S3 objects under `s3_dir`.
    write_script(
        &bin.join("aws"),
        r#"#!/usr/bin/env python3
import base64, hashlib, json, os, shutil, sys
from pathlib import Path
store = Path(os.environ['FAKE_S3_DIR'])
args = sys.argv[1:]
op = args[1]
def arg(flag):
    return args[args.index(flag) + 1]
bucket, key = arg('--bucket'), arg('--key')
target = store / bucket / key
meta = store / bucket / (key + '.meta.json')
if op == 'put-object':
    body = Path(arg('--body'))
    checksum = arg('--checksum-sha256')
    target.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(body, target)
    actual = base64.b64encode(hashlib.sha256(target.read_bytes()).digest()).decode()
    assert actual == checksum
    meta.write_text(json.dumps({'ChecksumSHA256': actual, 'ContentLength': target.stat().st_size}))
    print(json.dumps({'ETag': '"fake"'}))
elif op == 'head-object':
    print(meta.read_text())
elif op == 'get-object':
    shutil.copyfile(target, Path(args[-1]))
    print(meta.read_text())
"#,
    );

    // Local fake `gitleaks` CLI so unit tests stay hermetic on CI runners that
    // do not install the buzz-agent container image's `/usr/local/bin/gitleaks`
    // or `/opt/agent-tools/checkpoint-gitleaks.toml`. Real gitleaks scanning is
    // exercised in `voltage/images/buzz-agent/test-checkpoint-intermediate.py`.
    let gitleaks_log = dir.join("gitleaks-runs");
    write_script(
        &bin.join("gitleaks"),
        &format!(
            r#"#!/usr/bin/env python3
import sys
from pathlib import Path
args = sys.argv[1:]
assert args and args[0] in ('dir', 'git'), f'unexpected gitleaks mode: {{args}}'
assert '--config' in args and args[args.index('--config') + 1] == '/opt/agent-tools/checkpoint-gitleaks.toml', args
assert '--gitleaks-ignore-path' in args and args[args.index('--gitleaks-ignore-path') + 1] == '/dev/null', args
assert '--ignore-gitleaks-allow' in args, args
with Path('{}').open('a') as f:
    f.write(args[0] + '\n')
"#,
            gitleaks_log.display()
        ),
    );

    let checkpoint_py = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../voltage/images/buzz-agent/checkpoint.py")
        .canonicalize()
        .unwrap();
    write_script(
        &bin.join("buzz-agent-checkpoint"),
        &format!(
            "#!/bin/sh\nexec python3 '{}' \"$@\" --workspace '{}'\n",
            checkpoint_py.display(),
            workspace.display()
        ),
    );

    // Adapter that accepts initialize + session/new, then on session/prompt
    // edits tracked.rs, creates new_feature.rs, writes a build artifact, and
    // blocks on stdin EOF (simulating a long compilation in Turn 1 without
    // outliving a SIGKILLed harness).
    let adapter_pid_file = dir.join("adapter.pid");
    let long_adapter = format!(
        r#"#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
Path('{}').write_text(str(os.getpid()))
repo = Path('{}')
for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get('method')
    if method == 'initialize':
        res = {{'protocolVersion': 2, 'agentCapabilities': {{}}, 'authMethods': []}}
    elif method == 'session/new':
        res = {{'sessionId': 'long-turn-session'}}
    elif method == 'session/prompt':
        (repo / 'tracked.rs').write_text('pub fn version() -> u32 {{ 2 }}\n')
        (repo / 'new_feature.rs').write_text('pub const FEATURE: &str = "saved-mid-turn";\n')
        (repo / 'target' / 'debug').mkdir(parents=True, exist_ok=True)
        (repo / 'target' / 'debug' / 'build.o').write_bytes(b'build-artifact')
        (repo.parent / 'edits-written').write_text('done')
        sys.stdin.read()
        break
    else:
        res = {{}}
    if 'id' in msg:
        print(json.dumps({{'jsonrpc': '2.0', 'id': msg['id'], 'result': res}}), flush=True)
"#,
        adapter_pid_file.display(),
        repo.display()
    );
    write_script(&dir.join("long-adapter"), &long_adapter);

    let agent_keys = nostr::Keys::generate();
    let owner_keys = nostr::Keys::generate();
    let channel_id = uuid::Uuid::new_v4().to_string();
    let mention = EventBuilder::new(
        nostr::Kind::Custom(9),
        "Implement feature and run cargo build",
    )
    .tags([
        nostr::Tag::parse(["h", &channel_id]).unwrap(),
        nostr::Tag::parse(["p", &agent_keys.public_key().to_hex()]).unwrap(),
    ])
    .sign_with_keys(&owner_keys)
    .unwrap();
    let channel_meta = EventBuilder::new(nostr::Kind::Custom(39000), "")
        .tags([
            nostr::Tag::parse(["d", &channel_id]).unwrap(),
            nostr::Tag::parse(["name", "order-up-test"]).unwrap(),
        ])
        .sign_with_keys(&owner_keys)
        .unwrap();
    let membership = EventBuilder::new(nostr::Kind::Custom(39002), "")
        .tags([
            nostr::Tag::parse(["d", &channel_id]).unwrap(),
            nostr::Tag::parse(["p", &agent_keys.public_key().to_hex()]).unwrap(),
        ])
        .sign_with_keys(&owner_keys)
        .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay_url = format!("ws://{}", listener.local_addr().unwrap());
    let relay = tokio::spawn(serve_mention_relay(
        listener,
        mention,
        channel_meta,
        membership,
    ));

    let mut search_path = std::ffi::OsString::from(&bin);
    search_path.push(":");
    search_path.push(std::env::var_os("PATH").unwrap_or_default());
    let log = std::fs::File::create(dir.join("harness.log")).unwrap();
    let generation = "1".repeat(32);
    struct ProcessCleanupGuard {
        harness_pgid: Option<i32>,
        adapter_pid_file: Option<PathBuf>,
    }

    impl ProcessCleanupGuard {
        fn read_adapter_pid(&self) -> Option<i32> {
            self.adapter_pid_file
                .as_ref()
                .and_then(|path| std::fs::read_to_string(path).ok())
                .and_then(|s| s.trim().parse::<i32>().ok())
                .filter(|&pid| pid > 0)
        }

        fn kill_all(&mut self) {
            if let Some(pgid) = self.harness_pgid.take() {
                let _ = nix::sys::signal::killpg(
                    nix::unistd::Pid::from_raw(pgid),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
            if let Some(pid) = self.read_adapter_pid() {
                let _ = nix::sys::signal::killpg(
                    nix::unistd::Pid::from_raw(pid),
                    nix::sys::signal::Signal::SIGKILL,
                );
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(pid),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
            self.adapter_pid_file = None;
        }

        fn disarm(&mut self) {
            self.harness_pgid = None;
            self.adapter_pid_file = None;
        }
    }

    impl Drop for ProcessCleanupGuard {
        fn drop(&mut self) {
            self.kill_all();
        }
    }

    let mut child_cmd = tokio::process::Command::new(binaries::acp());
    child_cmd
        .env_clear()
        .env("PATH", &search_path)
        .env("HOME", dir)
        .env("FAKE_S3_DIR", &s3_dir)
        .env("BUZZ_CHECKPOINT_BUCKET", "agent-checkpoints-test")
        .env("BUZZ_CHECKPOINT_PREFIX", "dev01/")
        .env("BUZZ_MANAGED_AGENT_START_NONCE", &generation)
        .args([
            "--private-key",
            &agent_keys.secret_key().to_secret_hex(),
            "--agent-owner",
            &owner_keys.public_key().to_hex(),
            "--relay-url",
            &relay_url,
            "--agent-command",
            dir.join("long-adapter").to_str().unwrap(),
            "--agent-args",
            "",
            "--checkpoint-on-stop",
            "--checkpoint-in-turn-secs",
            "1",
            "--activity-log",
            "--no-memory",
        ])
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .process_group(0)
        .kill_on_drop(true);
    let mut child = child_cmd.spawn().unwrap();
    let harness_pgid = child.id().unwrap() as i32;
    let mut cleanup = ProcessCleanupGuard {
        harness_pgid: Some(harness_pgid),
        adapter_pid_file: Some(adapter_pid_file.clone()),
    };

    // Wait for Turn 1 edits to land, an intermediate checkpoint to save, AND a
    // subsequent unchanged tick to skip without uploading a second object.
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let content = logs(dir);
            if content
                .split_once("checkpoint_saved")
                .is_some_and(|(_, after)| after.contains("checkpoint_skipped"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "intermediate checkpoint did not save and skip unchanged: {}",
            logs(dir)
        )
    });

    // Abruptly kill the harness (SIGKILL) during Turn 1 without a graceful stop.
    let adapter_pid = cleanup
        .read_adapter_pid()
        .expect("long-adapter must record its PID before Turn 1 checkpoint");
    nix::sys::signal::killpg(
        nix::unistd::Pid::from_raw(harness_pgid),
        nix::sys::signal::Signal::SIGKILL,
    )
    .unwrap();
    let _ = child.wait().await;
    // Ensure the adapter child does not survive the SIGKILLed harness.
    let adapter_pid = nix::unistd::Pid::from_raw(adapter_pid);
    tokio::time::timeout(Duration::from_secs(5), async {
        while nix::sys::signal::kill(adapter_pid, None).is_ok() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        cleanup.kill_all();
        panic!("long-adapter subprocess survived harness SIGKILL");
    });
    cleanup.disarm();
    relay.abort();
    let _ = relay.await;

    // Secret scanning must have been invoked during the intermediate save.
    let scans = std::fs::read_to_string(&gitleaks_log).unwrap_or_default();
    assert!(
        !scans.trim().is_empty(),
        "expected gitleaks secret scan during intermediate save"
    );

    // Intermediate saves must never write the final receipt file.
    assert!(!workspace
        .join(".config/buzz-agent/checkpoint.json")
        .exists());

    // Exactly one verified archive exists under the session prefix (unchanged tick did not re-upload).
    let session_dir = s3_dir
        .join("agent-checkpoints-test")
        .join("dev01")
        .join(&generation);
    let archives: Vec<_> = std::fs::read_dir(&session_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().to_string_lossy().ends_with(".tar.gz"))
        .collect();
    assert_eq!(archives.len(), 1, "expected exactly 1 intermediate archive");
    let key = format!(
        "dev01/{generation}/{}",
        archives[0].file_name().to_string_lossy()
    );

    // Recover into a fresh session workspace and verify tracked + new files survived.
    let fresh_ws = dir.join("fresh-session");
    std::fs::create_dir_all(&fresh_ws).unwrap();
    let restore = std::process::Command::new("python3")
        .arg(&checkpoint_py)
        .args([
            "restore-once",
            "--key",
            &key,
            "--workspace",
            fresh_ws.to_str().unwrap(),
        ])
        .env("PATH", &search_path)
        .env("FAKE_S3_DIR", &s3_dir)
        .env("BUZZ_CHECKPOINT_BUCKET", "agent-checkpoints-test")
        .env("BUZZ_CHECKPOINT_PREFIX", "dev01/")
        .env("BUZZ_MANAGED_AGENT_START_NONCE", "2".repeat(32))
        .output()
        .unwrap();
    assert!(
        restore.status.success(),
        "restore-once failed: {}",
        String::from_utf8_lossy(&restore.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(fresh_ws.join("order-up-repo/tracked.rs")).unwrap(),
        "pub fn version() -> u32 { 2 }\n"
    );
    assert_eq!(
        std::fs::read_to_string(fresh_ws.join("order-up-repo/new_feature.rs")).unwrap(),
        "pub const FEATURE: &str = \"saved-mid-turn\";\n"
    );
    assert!(!fresh_ws.join("order-up-repo/target").exists());
}

async fn serve_mention_relay(
    listener: TcpListener,
    mention: nostr::Event,
    channel_meta: nostr::Event,
    membership: nostr::Event,
) {
    let mut connections = tokio::task::JoinSet::new();
    let mention_json = serde_json::to_value(&mention).unwrap();
    let meta_json = serde_json::to_value(&channel_meta).unwrap();
    let member_json = serde_json::to_value(&membership).unwrap();
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let mention_json = mention_json.clone();
        let meta_json = meta_json.clone();
        let member_json = member_json.clone();
        connections.spawn(async move {
            let mut head = [0; 4096];
            let peeked = loop {
                let n = stream.peek(&mut head).await.unwrap_or(0);
                if n == 0 || n == head.len() || head[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                    break n;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            };
            let head_str = String::from_utf8_lossy(&head[..peeked]).to_ascii_lowercase();
            if !head_str.contains("upgrade: websocket") {
                let mut stream = stream;
                let length: usize = head_str
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|value| value.trim().parse().ok())
                    .unwrap_or(0);
                let mut request = Vec::new();
                let mut chunk = [0; 4096];
                while request
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                    .is_none_or(|end| request.len() < end + 4 + length)
                {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => request.extend_from_slice(&chunk[..n]),
                    }
                }
                let body_str = String::from_utf8_lossy(&request);
                let payload = if body_str.contains("39002") {
                    serde_json::to_string(&vec![&member_json]).unwrap()
                } else if body_str.contains("39000") {
                    serde_json::to_string(&vec![&meta_json]).unwrap()
                } else {
                    "[]".to_string()
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                let _ = stream.write_all(response.as_bytes()).await;
                return;
            }
            let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            let _ = ws
                .send(Message::Text(r#"["AUTH","challenge"]"#.into()))
                .await;
            let mut delivered = false;
            while let Some(Ok(message)) = ws.next().await {
                let Ok(frame) =
                    serde_json::from_str::<serde_json::Value>(message.to_text().unwrap_or(""))
                else {
                    continue;
                };
                match frame[0].as_str() {
                    Some("AUTH" | "EVENT") => {
                        let reply = serde_json::json!(["OK", frame[1]["id"], true, ""]);
                        if ws.send(Message::Text(reply.to_string().into())).await.is_err() {
                            return;
                        }
                    }
                    Some("REQ") => {
                        let sub_id = frame[1].as_str().unwrap_or("");
                        let wants_kind_9 = frame[2]["kinds"]
                            .as_array()
                            .is_some_and(|ks| ks.iter().any(|k| k.as_u64() == Some(9)));
                        if wants_kind_9 && !delivered {
                            delivered = true;
                            let ev = serde_json::json!(["EVENT", sub_id, &mention_json]);
                            if ws.send(Message::Text(ev.to_string().into())).await.is_err() {
                                return;
                            }
                        }
                        let eose = serde_json::json!(["EOSE", sub_id]);
                        if ws.send(Message::Text(eose.to_string().into())).await.is_err() {
                            return;
                        }
                    }
                    _ => {}
                }
            }
        });
    }
}
