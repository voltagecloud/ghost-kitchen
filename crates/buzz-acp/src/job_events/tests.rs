use super::*;
use buzz_sdk::job_events::{build_ack, build_message, open_message, RunnerOutcome};
use futures_util::{SinkExt, StreamExt};
use nostr::Event;
use serde_json::Value;
use std::{collections::HashMap, os::unix::ffi::OsStringExt};
use tempfile::TempDir;
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{accept_async, tungstenite::Message, WebSocketStream};

#[path = "usage_tests.rs"]
mod usage_tests;

struct Fixture {
    _dir: TempDir,
    socket: PathBuf,
    keys: Keys,
    owner: Keys,
    grant: ScopeGrant,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let socket = dir.path().canonicalize().unwrap().join("events.sock");
        let keys = Keys::generate();
        let owner = Keys::generate();
        let grant = grant(&owner, &keys, "run", Timestamp::now().as_secs() + 600);
        Self {
            _dir: dir,
            socket,
            keys,
            owner,
            grant,
        }
    }

    fn open(&self, signed: &ScopeGrant) -> Result<(Arc<Producer>, UnixListener)> {
        Producer::open(
            &self.socket,
            &self.keys,
            self.owner.public_key(),
            self.grant.ids_for("project").unwrap(),
            &signed.to_tag()?.to_vec(),
        )
    }

    fn launch(&self) -> (Config, HashMap<&'static str, OsString>) {
        let mut config = shell_config();
        config.keys = self.keys.clone();
        let scope = self.grant.ids_for("project").unwrap();
        let tag = self.grant.to_tag().unwrap().to_vec();
        let env = HashMap::from([
            (
                "BUZZ_JOB_EVENT_SOCKET",
                self.socket.clone().into_os_string(),
            ),
            ("BUZZ_JOB_EVENT_SCOPE", json!(scope).to_string().into()),
            ("BUZZ_JOB_EVENT_GRANT", json!(tag).to_string().into()),
        ]);
        (config, env)
    }
}

fn grant(owner: &Keys, keys: &Keys, run: &str, expires: u64) -> ScopeGrant {
    ScopeGrant::sign(
        owner,
        &keys.public_key(),
        ("kitchen", run, "session", "attempt"),
        &["project"],
        expires,
    )
    .unwrap()
}

#[tokio::test]
async fn controller_pin_is_optional_but_never_inferred_or_ignored() {
    let f = Fixture::new();
    let (config, mut env) = f.launch();
    let owner = f.owner.public_key().to_hex();
    let stranger = Keys::generate().public_key().to_hex();
    let open = |chat_owner: Option<&str>, env: &HashMap<&str, OsString>| {
        Producer::from_launch(&config, chat_owner, |key| env.get(key).cloned())
    };
    // Without a pin the resolved chat owner must still have signed the grant.
    assert!(open(Some(&stranger), &env).is_err());
    assert!(open(Some(&owner), &env).unwrap().is_some());
    // Even a valid chat-owner grant cannot override a configured pin.
    for pin in [
        OsString::from(&stranger),
        OsString::new(),
        "invalid".into(),
        OsString::from_vec(vec![0xff]),
    ] {
        env.insert("BUZZ_JOB_EVENT_OWNER", pin);
        assert!(open(Some(&owner), &env).is_err());
        assert!(!f.socket.exists());
    }
    env.remove("BUZZ_JOB_EVENT_SOCKET");
    env.insert("BUZZ_JOB_EVENT_OWNER", owner.into());
    assert!(open(Some(&stranger), &env).unwrap().is_none());
}

#[tokio::test]
async fn controller_cannot_replace_a_bound_developer_and_chat_owner() {
    let f = Fixture::new();
    let (mut config, mut env) = f.launch();
    env.insert("BUZZ_JOB_EVENT_OWNER", f.owner.public_key().to_hex().into());
    let lookup = |key: &str| env.get(key).cloned();
    let invalid_point = "ff".repeat(32);
    for missing_or_invalid in [None, Some("bad"), Some(invalid_point.as_str())] {
        assert!(Producer::from_launch(&config, missing_or_invalid, lookup).is_err());
    }
    let chat_owner = Keys::generate().public_key().to_hex();
    config.deny_only = true;
    assert!(Producer::from_launch(&config, Some(&chat_owner), lookup).is_err());
    config.deny_only = false;
    config.bound_session = None;
    assert!(Producer::from_launch(&config, Some(&chat_owner), lookup).is_err());
    assert!(!f.socket.exists());
}

#[tokio::test]
async fn only_the_launch_owner_and_scope_can_enable_one_writer() {
    let f = Fixture::new();
    let expires = f.grant.expires_at;
    for bad in [
        grant(&Keys::generate(), &f.keys, "run", expires),
        grant(&f.owner, &Keys::generate(), "run", expires),
        grant(&f.owner, &f.keys, "other", expires),
        grant(&f.owner, &f.keys, "run", Timestamp::now().as_secs()),
        grant(&f.owner, &f.keys, "run", expires + MAX_GRANT_LIFETIME_SECS),
    ] {
        assert!(f.open(&bad).is_err());
        assert!(!f.socket.exists());
    }
    let (_producer, _listener) = f.open(&f.grant).unwrap();
    assert!(f.open(&f.grant).is_err());
    assert_eq!(f.socket.metadata().unwrap().mode() & 0o777, 0o600);
}

async fn submit(socket: &Path, bytes: &[u8]) -> Vec<u8> {
    let mut stream = UnixStream::connect(socket).await.unwrap();
    stream.write_all(bytes).await.unwrap();
    stream.shutdown().await.unwrap();
    let mut reply = Vec::new();
    let result = timeout(Duration::from_secs(3), stream.read_to_end(&mut reply))
        .await
        .unwrap();
    // The receiver deliberately stops at byte 513. Closing with unread
    // input can reset the stream on Linux. Never accept a partial reply.
    if let Err(error) = result {
        assert!(bytes.len() > FRAME_LIMIT as usize + 1 && reply.is_empty());
        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset);
    }
    reply
}

const RESULT: &str = "{\"kind\":\"runner_result\",\"runner\":\"worker\",\"outcome\":\"passed\",\"duration_ms\":43}\n";

#[tokio::test]
async fn socket_rejects_argv_scope_injection_and_extra_frames() {
    let f = Fixture::new();
    let (producer, listener) = f.open(&f.grant).unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn(producer.clone().listen(listener));
    for bad in [
        format!("{}\n", usage_tests::fixture()),
        RESULT.replace("worker", "secret"),
        RESULT.replace("43", "43,\"project\":\"other\""),
        RESULT.repeat(2),
        format!("{}{RESULT}", " ".repeat(513 - RESULT.len())),
        format!("{}{RESULT}", " ".repeat(512)),
        RESULT.trim_end().to_owned(),
    ] {
        assert!(submit(&f.socket, bad.as_bytes()).await.is_empty());
    }
    assert_eq!(producer.outbox.lock().unwrap().pending(), 0);
    let at_limit = format!("{}{RESULT}", " ".repeat(512 - RESULT.len()));
    assert_eq!(submit(&f.socket, at_limit.as_bytes()).await, b"OK\n");
    assert_eq!(producer.outbox.lock().unwrap().pending(), 1);
}

type Peer = WebSocketStream<TcpStream>;

async fn read(peer: &mut Peer) -> Value {
    let msg = peer.next().await.unwrap().unwrap();
    serde_json::from_slice(&msg.into_data()).unwrap()
}

async fn send(peer: &mut Peer, value: Value) {
    peer.send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
}

async fn receive(listener: &TcpListener, producer: PublicKey) -> (Peer, Event) {
    let mut peer = accept_async(listener.accept().await.unwrap().0)
        .await
        .unwrap();
    send(&mut peer, json!(["AUTH", "job-test"])).await;
    let frame = read(&mut peer).await;
    assert_eq!(frame[0], "AUTH");
    let auth: Event = serde_json::from_value(frame[1].clone()).unwrap();
    auth.verify().unwrap();
    assert_eq!(auth.pubkey, producer);
    send(&mut peer, json!(["OK", auth.id, true, ""])).await;
    assert_eq!(
        read(&mut peer).await,
        json!(["REQ","jobs",{"kinds":[24211],"#p":[producer.to_hex()]}])
    );
    send(&mut peer, json!(["EOSE", "jobs"])).await;
    let frame = read(&mut peer).await;
    assert_eq!(frame[0], "EVENT");
    let event: Event = serde_json::from_value(frame[1].clone()).unwrap();
    send(&mut peer, json!(["OK", event.id, true, ""])).await;
    (peer, event)
}

#[tokio::test]
async fn publish_keeps_private_frame_contents_out_of_debug_logs() {
    use tracing::instrument::WithSubscriber;

    let mut f = Fixture::new();
    f.grant = grant(&f.owner, &f.keys, "private-run-marker", f.grant.expires_at);
    let (producer, _listener) = f.open(&f.grant).unwrap();
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", server.local_addr().unwrap());
    let body = serde_json::from_str(RESULT).unwrap();
    let event = build_message(&f.keys, &f.grant, "project", 1, body, Timestamp::now()).unwrap();
    let expected = json!(["EVENT", event]);
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_env_filter("buzz_ws_client=debug")
        .with_writer(Mutex::new(log.reopen().unwrap()))
        .finish();
    let publish = producer
        .publish(&url, None, vec![(1, event)])
        .with_subscriber(subscriber);
    let peer = async {
        let (mut peer, received) = receive(&server, f.keys.public_key()).await;
        assert_eq!(json!(["EVENT", received]), expected);
        let (_, message) = open_message(&f.owner, &received, Timestamp::now().as_secs()).unwrap();
        let ack = build_ack(&f.owner, &f.grant, &received, &message, Timestamp::now()).unwrap();
        send(&mut peer, json!(["EVENT", "jobs", ack])).await;
    };
    let (result, ()) = timeout(ACK_WINDOW, async { tokio::join!(publish, peer) })
        .await
        .unwrap();
    result.unwrap();

    let captured = fs::read_to_string(log.path()).unwrap();
    let frame = expected.to_string();
    assert!(captured.contains(&format!("\"frame_bytes\":{}", frame.len())));
    let tag = f.grant.to_tag().unwrap().to_vec();
    let ciphertext = expected[1]["content"].as_str().unwrap();
    for marker in [f.grant.run.as_str(), tag[3].as_str(), ciphertext] {
        assert!(frame.contains(marker));
        assert!(!captured.contains(marker));
    }
}

#[tokio::test]
async fn disconnect_restart_and_renewal_replay_until_owner_ack() {
    let f = Fixture::new();
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", server.local_addr().unwrap());
    let chat_owner = Keys::generate();
    let (config, mut env) = f.launch();
    env.insert("BUZZ_JOB_EVENT_OWNER", f.owner.public_key().to_hex().into());
    let (producer, listener) =
        Producer::from_launch(&config, Some(&chat_owner.public_key().to_hex()), |key| {
            env.get(key).cloned()
        })
        .unwrap()
        .unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn(producer.clone().listen(listener));
    assert_eq!(submit(&f.socket, RESULT.as_bytes()).await, b"OK\n");
    tasks.shutdown().await;
    // Model a disconnect one retry interval ago so the real delivery loop
    // starts at the retry boundary. Its ACK window is for the exchange,
    // not for sleeping through both the journal and delivery-loop backoffs.
    let now = Timestamp::now().as_secs();
    let first_at = now - 2 * buzz_sdk::job_events::outbox::BACKOFF_BASE_SECS;
    let due = producer
        .outbox
        .lock()
        .unwrap()
        .due_events(&f.keys, &f.grant, first_at)
        .unwrap();
    let first = async {
        let (mut peer, event) = receive(&server, f.keys.public_key()).await;
        assert!(open_message(&chat_owner, &event, now).is_err());
        let (_, message) = open_message(&f.owner, &event, now).unwrap();
        assert!(
            matches!(&message.body, Body::RunnerResult(r) if r.runner == "worker" && r.outcome == RunnerOutcome::Passed)
        );
        // A perfectly valid receipt for the same sequence in another run.
        let other = grant(&f.owner, &f.keys, "other", now + 600);
        // Also reject a receipt with the correct scope and sequence but
        // naming another encrypted transmission of the same observation.
        for scope in [&other, &f.grant] {
            let wrong = build_message(
                &f.keys,
                scope,
                "project",
                message.seq,
                message.body.clone(),
                Timestamp::now(),
            )
            .unwrap();
            assert_ne!(wrong.id, event.id);
            let (_, opened) = open_message(&f.owner, &wrong, now).unwrap();
            let ack = build_ack(&f.owner, scope, &wrong, &opened, Timestamp::now()).unwrap();
            send(&mut peer, json!(["EVENT", "jobs", ack])).await;
        }
        peer.close(None).await.unwrap();
        (event.id, message)
    };
    let (result, (id, original)) = timeout(ACK_WINDOW, async {
        tokio::join!(producer.publish(&url, None, due.events), first)
    })
    .await
    .unwrap();
    assert!(result.is_err());
    assert_eq!(producer.outbox.lock().unwrap().pending(), 1);
    drop(producer);

    let renewed = grant(&f.owner, &f.keys, "run", now + 900);
    let (producer, _listener) = f.open(&renewed).unwrap();
    {
        let mut journal = producer.outbox.lock().unwrap();
        assert_eq!(journal.pending(), 1);
        assert!(journal
            .due_events(&f.keys, &renewed, now - 1)
            .unwrap()
            .events
            .is_empty());
    }
    tasks.spawn(producer.clone().deliver(url, None));
    let second = async {
        let (mut peer, event) = receive(&server, f.keys.public_key()).await;
        let (_, opened) = open_message(&f.owner, &event, Timestamp::now().as_secs()).unwrap();
        assert_ne!(id, event.id);
        assert_eq!(original, opened);
        let ack = build_ack(&f.owner, &renewed, &event, &opened, Timestamp::now()).unwrap();
        send(&mut peer, json!(["EVENT", "jobs", ack])).await;
        // The producer drops this connection only after committing the receipt.
        let _ = peer.next().await;
    };
    timeout(ACK_WINDOW, second).await.unwrap();
    tasks.shutdown().await;
    assert_eq!(producer.outbox.lock().unwrap().pending(), 0);
}

fn shell_config() -> crate::config::Config {
    let mut config = crate::build_mcp_servers_tests::test_config();
    config.mcp_command = "/usr/local/bin/buzz-dev-mcp".into();
    config.bound_session = Some(crate::config::BoundSession::Thread {
        channel_id: uuid::Uuid::new_v4(),
        thread_root: "a".repeat(64),
    });
    config
}

fn shell_env(config: &crate::config::Config, path: &Path) -> crate::mcp_env::McpEnvironment {
    let servers = crate::mcp_servers_with_env(config, |name| {
        match name {
        "BUZZ_ACP_MCP_FORWARD_ENV" => Some(
            "BUZZ_JOB_EVENT_GRANT,BUZZ_JOB_EVENT_SCOPE,BUZZ_JOB_EVENT_OWNER,BUZZ_JOB_EVENT_SOCKET,BUZZ_JOB_EVENT_INGEST_URL,BUZZ_JOB_EVENT_INGEST_TOKEN_FILE,BUZZ_JOB_EVENT_INGEST_TOKEN,BUZZ_JOB_EVENT_REPOSITORY,BUZZ_JOB_EVENT_PARENT_PR,BUZZ_JOB_EVENT_READ_ONLY,BUZZ_JOB_EVENT_REVIEW_PR,BUZZ_JOB_EVENT_WORKFLOW_DRAFT"
                .into(),
        ),
        "BUZZ_JOB_EVENT_GRANT"
        | "BUZZ_JOB_EVENT_SCOPE"
        | "BUZZ_JOB_EVENT_OWNER"
        | "BUZZ_JOB_EVENT_INGEST_URL"
        | "BUZZ_JOB_EVENT_INGEST_TOKEN_FILE"
        | "BUZZ_JOB_EVENT_INGEST_TOKEN"
        | "BUZZ_JOB_EVENT_REPOSITORY"
        | "BUZZ_JOB_EVENT_PARENT_PR"
        | "BUZZ_JOB_EVENT_READ_ONLY"
        | "BUZZ_JOB_EVENT_REVIEW_PR"
        | "BUZZ_JOB_EVENT_WORKFLOW_DRAFT" => Some("harness-only".into()),
        "BUZZ_JOB_EVENT_SOCKET" => Some(path.to_str().unwrap().into()),
        _ => None,
    }
    });
    crate::mcp_env::McpEnvironment::seal(servers).unwrap()
}

fn private_env(sealed: &crate::mcp_env::McpEnvironment) -> Vec<Value> {
    let vars = &sealed.servers[0].env;
    assert!(!vars.iter().any(|v| v.name.starts_with("BUZZ_JOB_EVENT_")));
    let file = vars
        .iter()
        .find(|v| v.name == crate::mcp_env::ENV_FILE_VAR)
        .unwrap();
    serde_json::from_slice(&fs::read(&file.value).unwrap()).unwrap()
}

#[test]
fn job_environment_is_reserved_even_when_operator_lists_it() {
    let mut denied = shell_config();
    denied.deny_only = true;
    let mut unbound = shell_config();
    unbound.bound_session = None;
    let mut external = shell_config();
    external.mcp_command = "another-server".into();
    for config in [denied, unbound, external] {
        let entries = private_env(&shell_env(&config, Path::new("/tmp/example.sock")));
        assert!(!entries
            .iter()
            .any(|v| v["name"].as_str().unwrap().starts_with("BUZZ_JOB_EVENT_")));
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn real_heavy_wrapper_reports_only_outer_bypass_through_socket() {
    let f = Fixture::new();
    let (producer, listener) = f.open(&f.grant).unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn(producer.clone().listen(listener));
    let wrapper = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../voltage/images/buzz-agent/heavy.py"
    );
    // Model the MCP server loading only the sealed file after env_clear.
    let sealed = shell_env(&shell_config(), &f.socket);
    let vars = private_env(&sealed);
    let job_vars: Vec<_> = vars
        .iter()
        .filter(|v| v["name"].as_str().unwrap().starts_with("BUZZ_JOB_EVENT_"))
        .collect();
    assert_eq!(job_vars.len(), 1);
    assert_eq!(job_vars[0]["name"], "BUZZ_JOB_EVENT_SOCKET");
    let output = tokio::process::Command::new("python3")
        .args([
            wrapper, "--", "python3", wrapper, "--", "sh", "-c", "exit 7",
        ])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .envs(
            job_vars
                .iter()
                .map(|v| (v["name"].as_str().unwrap(), v["value"].as_str().unwrap())),
        )
        .env("BUZZ_HEAVY_GATE", "off")
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "buzz-heavy: gate off\n"
    );
    tasks.shutdown().await;
    let now = Timestamp::now().as_secs();
    let due = producer
        .outbox
        .lock()
        .unwrap()
        .due_events(&f.keys, &f.grant, now)
        .unwrap();
    let bodies: Vec<_> = due
        .events
        .iter()
        .map(|(_, event)| open_message(&f.owner, event, now).unwrap().1.body)
        .collect();
    assert!(
        matches!(&bodies[..], [Body::RunnerResult(r), Body::WorkSplit(s)]
        if r.runner == "heavy" && r.outcome == RunnerOutcome::Failed && s.observed_ms == r.duration_ms && s.managed_ms == 0 && s.idle_ms == 0)
    );
}

#[cfg(target_os = "linux")]
mod isolated_reports {
    use super::*;
    use buzz_sdk::job_events::AdmissionOutcome;

    const REPORT: &str = "{\"admission\":{\"wait_ms\":5,\"outcome\":\"admitted\"},\"runner\":\"go\",\"outcome\":\"failed\",\"duration_ms\":43}\n";

    async fn request(
        producer: &Arc<Producer>,
        old: Option<&[u8]>,
        body: &str,
    ) -> (Vec<u8>, Vec<u8>) {
        let (mut peer, server) = UnixStream::pair().unwrap();
        let sender = async {
            let mut challenge = vec![0; 32];
            peer.read_exact(&mut challenge).await.unwrap();
            peer.write_all(old.unwrap_or(&challenge)).await.unwrap();
            peer.write_all(body.as_bytes()).await.unwrap();
            peer.shutdown().await.unwrap();
            let mut reply = Vec::new();
            peer.read_to_end(&mut reply).await.unwrap();
            (challenge, reply)
        };
        let uid = nix::unistd::Uid::effective().as_raw();
        let (result, response) = tokio::join!(producer.accept(server, Some(uid)), sender);
        assert_eq!(result.is_ok(), response.1 == b"OK\n");
        response
    }

    #[tokio::test]
    async fn rejects_wrong_peer_stale_replayed_and_malformed_submissions() {
        let fixture = Fixture::new();
        let (producer, listener) = fixture.open(&fixture.grant).unwrap();
        let (mut peer, server) = UnixStream::pair().unwrap();
        let wrong_uid = nix::unistd::Uid::effective().as_raw() ^ 1;
        assert!(producer.accept(server, Some(wrong_uid)).await.is_err());
        assert_eq!(peer.read(&mut [0; 32]).await.unwrap(), 0);
        for bad in [
            REPORT.replace("go", "other"),
            REPORT.replace("43", "43,\"scope\":{}"),
            REPORT.replace("43", "43,\"argv\":[]"),
            REPORT.replace("43", "43,\"duration_ms\":43"),
            REPORT.replace("43", "999999999"),
            REPORT.replace("admitted", "timed_out"),
            REPORT.replace("43", "null"),
            REPORT.repeat(2),
            format!("{}{}", " ".repeat(481 - REPORT.len()), REPORT),
            RESULT.to_string(),
        ] {
            assert!(request(&producer, None, &bad).await.1.is_empty());
        }
        assert_eq!(producer.outbox.lock().unwrap().pending(), 0);
        let (old, reply) = request(&producer, None, REPORT).await;
        assert_eq!(reply, b"OK\n");
        assert!(request(&producer, Some(&old), REPORT).await.1.is_empty());
        assert_eq!(producer.outbox.lock().unwrap().pending(), 3);
        drop((producer, listener));
        let (replacement, _listener) = fixture.open(&fixture.grant).unwrap();
        assert!(request(&replacement, Some(&old), REPORT).await.1.is_empty());
        assert_eq!(replacement.outbox.lock().unwrap().pending(), 3);
        assert_eq!(request(&replacement, None, REPORT).await.1, b"OK\n");
        assert_eq!(replacement.outbox.lock().unwrap().pending(), 6);
    }

    #[tokio::test]
    async fn isolated_real_wrapper_reports_one_failed_nested_command_without_job_env() {
        let f = Fixture::new();
        let (producer, _private) = f.open(&f.grant).unwrap();
        let mount = tempfile::tempdir().unwrap();
        let socket = mount.path().join("submit.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let uid = nix::unistd::Uid::effective().as_raw();
        let mut tasks = JoinSet::new();
        tasks.spawn(producer.clone().listen_from(listener, Some(uid)));
        let gate = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = gate.local_addr().unwrap();
        tasks.spawn(async move {
            let (mut stream, _) = gate.accept().await.unwrap();
            let mut request = [0u8; 8];
            stream.read_exact(&mut request).await.unwrap();
            assert_eq!(&request, b"ACQUIRE\n");
            stream.write_all(b"GRANTED\n").await.unwrap();
            assert_eq!(stream.read(&mut [0; 1]).await.unwrap(), 0);
        });
        // Substitute only the fixture's mount and UID. The nested process
        // runs the same wrapper source with the same substitutions.
        let wrapper = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../voltage/images/buzz-agent"
        );
        let script = r#"
import heavy, os, sys
heavy.REPORT_DIRECTORY = sys.argv[1]
heavy.AGENT_UID = os.getuid()
assert not any(k.startswith("BUZZ_JOB_EVENT_") for k in os.environ)
if len(sys.argv) == 2:
    sys.exit(heavy.run(["sh", "-c", "sleep 0.02; exit 9"]))
sys.exit(heavy.run([sys.executable, "-c", sys.argv[2], sys.argv[1]]))
"#;
        let mut command = tokio::process::Command::new("python3");
        command
            .env_clear()
            .env("PATH", env::var_os("PATH").unwrap())
            .env("BUZZ_HEAVY_GATE", address.to_string())
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .current_dir(wrapper)
            .kill_on_drop(true)
            .args(["-c", script])
            .arg(mount.path())
            .arg(script);
        let output = timeout(Duration::from_secs(5), command.output())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(output.status.code(), Some(9), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        tasks.shutdown().await;
        let now = Timestamp::now().as_secs();
        let due = producer
            .outbox
            .lock()
            .unwrap()
            .due_events(&f.keys, &f.grant, now)
            .unwrap();
        let bodies: Vec<_> = due
            .events
            .iter()
            .map(|(seq, event)| {
                let (_, message) = open_message(&f.owner, event, now).unwrap();
                assert_eq!(message.scope, producer.scope);
                assert_eq!(message.seq, *seq);
                message.body
            })
            .collect();
        assert!(matches!(&bodies[..],
            [Body::HeavyGateAdmission(a), Body::RunnerResult(r), Body::WorkSplit(s)]
                if a.outcome == AdmissionOutcome::Admitted && r.runner == "heavy"
                && r.outcome == RunnerOutcome::Failed && r.duration_ms > 0
                && s.managed_ms == r.duration_ms && s.observed_ms == 0 && s.idle_ms == 0));
    }
}

#[test]
fn isolated_shell_keeps_the_public_route_without_a_job_journal() {
    const BRIDGE: &str = "/run/buzz-tools/tools.sock";
    for command in ["buzz-dev-mcp", "/usr/local/bin/buzz-mcp"] {
        for (bound, denied) in [(true, false), (true, true), (false, false), (false, true)] {
            let mut config = shell_config();
            if !bound {
                config.bound_session = None;
            }
            config.mcp_command = command.into();
            config.deny_only = denied;
            // Include the old profile output and the original Pod list.
            for list in ["ANTHROPIC_API_KEY", "BUZZ_TOOLS_SOCKET"] {
                let servers = crate::mcp_servers_with_env(&config, |name| match name {
                    "BUZZ_ACP_MCP_FORWARD_ENV" => Some(list.into()),
                    "BUZZ_TOOLS_SOCKET" => Some(BRIDGE.into()),
                    "ANTHROPIC_API_KEY" => Some("synthetic-provider-value".into()),
                    _ => None,
                });
                let sealed = crate::mcp_env::McpEnvironment::seal(servers).unwrap();
                let wire = serde_json::to_string(&sealed.servers).unwrap();
                assert!(!wire.contains("synthetic-provider-value"));
                let routes: Vec<_> = sealed.servers[0]
                    .env
                    .iter()
                    .filter(|item| item.name == "BUZZ_TOOLS_SOCKET")
                    .map(|item| item.value.as_str())
                    .collect();
                assert_eq!(
                    routes,
                    [BRIDGE],
                    "{command}, bound={bound}, denied={denied}, list={list}"
                );
                assert!(private_env(&sealed).iter().all(|item| {
                    let name = item["name"].as_str().unwrap();
                    name != "BUZZ_TOOLS_SOCKET" && !name.starts_with("BUZZ_JOB_EVENT_")
                }));
            }
        }
    }
}

#[test]
fn only_the_builtin_server_gets_the_fixed_bridge_automatically() {
    for (command, socket) in [
        ("another-server", "/run/buzz-tools/tools.sock"),
        ("buzz-dev-mcp", "/private/custom.sock"),
        ("buzz-dev-mcp", ""),
    ] {
        let mut config = shell_config();
        config.mcp_command = command.into();
        let servers = crate::mcp_servers_with_env(&config, |name| {
            (name == "BUZZ_TOOLS_SOCKET").then(|| socket.into())
        });
        assert!(servers[0]
            .env
            .iter()
            .all(|item| item.name != "BUZZ_TOOLS_SOCKET"));
    }
}

#[test]
fn managed_shell_receives_the_bridge_route_even_if_profile_replaced_the_forward_list() {
    let servers = crate::mcp_servers_with_env(&shell_config(), |name| match name {
        "BUZZ_ACP_MCP_FORWARD_ENV" => Some("KUBERNETES_SERVICE_HOST".into()),
        "BUZZ_JOB_EVENT_SOCKET" => Some("/run/buzz-job/private/events.sock".into()),
        "BUZZ_TOOLS_SOCKET" => Some("/run/buzz-tools/tools.sock".into()),
        _ => None,
    });
    let sealed = crate::mcp_env::McpEnvironment::seal(servers).unwrap();
    assert!(
        sealed.servers[0]
            .env
            .iter()
            .any(|item| item.name == "BUZZ_TOOLS_SOCKET"
                && item.value == "/run/buzz-tools/tools.sock")
    );
    assert!(private_env(&sealed)
        .iter()
        .all(|item| item["name"] != "BUZZ_JOB_EVENT_SOCKET"));
}

#[tokio::test]
async fn fresh_emptydir_creates_private_dir_and_outbox_without_preseeding() {
    let mount_root = tempfile::tempdir().unwrap();
    // Simulate kubelet fsGroup setgid mount root (02770) with no pre-seeded files.
    fs::set_permissions(mount_root.path(), fs::Permissions::from_mode(0o2770)).unwrap();
    let root = mount_root.path().canonicalize().unwrap();
    let private_dir = root.join("private");
    let socket = private_dir.join("events.sock");
    assert!(!private_dir.exists());

    let keys = Keys::generate();
    let owner = Keys::generate();
    let g = grant(
        &owner,
        &keys,
        "emptydir-run",
        Timestamp::now().as_secs() + 600,
    );
    let (producer, listener) = Producer::open(
        &socket,
        &keys,
        owner.public_key(),
        g.ids_for("project").unwrap(),
        &g.to_tag().unwrap().to_vec(),
    )
    .unwrap();

    let dir_mode = fs::symlink_metadata(&private_dir).unwrap().mode() & 0o7777;
    assert_eq!(dir_mode, 0o700, "private dir must be 0700 without setgid");
    let sock_mode = fs::symlink_metadata(&socket).unwrap().mode() & 0o777;
    assert_eq!(sock_mode, 0o600);

    let mut tasks = JoinSet::new();
    tasks.spawn(producer.clone().listen(listener));
    assert_eq!(submit(&socket, RESULT.as_bytes()).await, b"OK\n");
    tasks.shutdown().await;
    assert_eq!(producer.outbox.lock().unwrap().pending(), 1);
}

#[tokio::test]
async fn direct_http_ingest_posts_batched_observations_retries_and_drains() {
    use axum::{
        extract::State,
        http::{HeaderMap, StatusCode},
        routing::post,
        Json, Router,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone)]
    struct MockIngest {
        expected_token: String,
        attempts: Arc<AtomicUsize>,
        received: Arc<Mutex<Vec<Value>>>,
    }

    let expected_token = "scoped-gate-token-abc123".to_owned();
    let received: Arc<Mutex<Vec<Value>>> = Arc::default();
    let attempts = Arc::new(AtomicUsize::new(0));
    let state = MockIngest {
        expected_token: expected_token.clone(),
        attempts: Arc::clone(&attempts),
        received: Arc::clone(&received),
    };

    let app = Router::new()
        .route(
            "/api/v1/job-events",
            post(
                |State(st): State<MockIngest>, headers: HeaderMap, Json(body): Json<Value>| async move {
                    let auth = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default();
                    if auth != format!("Bearer {}", st.expected_token) {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({"ok": false, "error": "unauthorized"})),
                        );
                    }
                    let attempt = st.attempts.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        // First request fails with 500; producer must retain all pending entries.
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({"ok": false, "error": "transient"})),
                        );
                    }
                    let events = body["events"].as_array().cloned().unwrap_or_default();
                    st.received.lock().unwrap().push(body);
                    if attempt == 1 {
                        // A legacy success without a storage acknowledgement cannot
                        // retire a batch containing usage.
                        return (StatusCode::OK, Json(json!({"ok": true})));
                    }
                    if attempt == 2 && events.len() >= 2 {
                        // Partial acknowledgement: only ack first seq so second retries.
                        let first = events[0]["seq"].as_u64().unwrap();
                        return (
                            StatusCode::OK,
                            Json(json!({
                                "ok": true,
                                "accepted": 1,
                                "deduplicated": 0,
                                "acked_seqs": [first]
                            })),
                        );
                    }
                    let acked: Vec<u64> = events
                        .iter()
                        .filter_map(|e| e["seq"].as_u64())
                        .collect();
                    (
                        StatusCode::OK,
                        Json(json!({
                            "ok": true,
                            "accepted": acked.len(),
                            "deduplicated": 0,
                            "acked_seqs": acked
                        })),
                    )
                },
            ),
        )
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // Write mode-0400 token file (simulating kubelet Secret mount).
    let token_dir = tempfile::tempdir().unwrap();
    let token_file = token_dir.path().join("token");
    fs::write(&token_file, format!("{expected_token}\n")).unwrap();
    fs::set_permissions(&token_file, fs::Permissions::from_mode(0o400)).unwrap();

    // Test direct HTTP mode WITHOUT Nostr grant/owner!
    let f = Fixture::new();
    let mut config = shell_config();
    config.keys = f.keys.clone();
    let scope = f.grant.ids_for("project").unwrap();
    let ingest_url = format!("http://{addr}/api/v1/job-events");
    let env: HashMap<&str, OsString> = HashMap::from([
        ("BUZZ_JOB_EVENT_SOCKET", f.socket.clone().into_os_string()),
        ("BUZZ_JOB_EVENT_SCOPE", json!(scope).to_string().into()),
        ("BUZZ_JOB_EVENT_INGEST_URL", ingest_url.into()),
        (
            "BUZZ_JOB_EVENT_INGEST_TOKEN_FILE",
            token_file.clone().into_os_string(),
        ),
        ("BUZZ_JOB_EVENT_REPOSITORY", "tee8z/order-up".into()),
    ]);
    let chat_owner = Keys::generate().public_key().to_hex();
    let (producer, unix_listener) =
        Producer::from_launch(&config, Some(&chat_owner), |key| env.get(key).cloned())
            .unwrap()
            .unwrap();
    assert!(producer.grant.is_none());
    assert!(producer.http_ingest.is_some());

    let mut tasks = JoinSet::new();
    tasks.spawn(producer.clone().listen(unix_listener));
    // Queue a backlog larger than one request before starting delivery.
    assert_eq!(submit(&f.socket, RESULT.as_bytes()).await, b"OK\n");
    let work_split =
        "{\"kind\":\"work_split\",\"observed_ms\":10,\"managed_ms\":33,\"idle_ms\":0}\n";
    assert_eq!(submit(&f.socket, work_split.as_bytes()).await, b"OK\n");
    let mut handle = JobEventsHandle {
        producer: producer.clone(),
        tasks,
    };
    usage_tests::record_oversized_turns(&handle).await;
    assert_eq!(producer.outbox.lock().unwrap().pending(), 2);
    usage_tests::publish(&handle).await;
    let filler: Body = serde_json::from_str(work_split).unwrap();
    producer.enqueue(vec![filler; 255]).await.unwrap();
    assert_eq!(producer.outbox.lock().unwrap().pending(), 258);
    handle.tasks.spawn(
        producer
            .clone()
            .deliver_http(Duration::from_millis(20), Duration::from_millis(100)),
    );
    handle.drain(Duration::from_secs(5)).await.unwrap();
    server_task.abort();

    assert_eq!(producer.outbox.lock().unwrap().pending(), 0);
    assert!(
        attempts.load(Ordering::SeqCst) >= 5,
        "expected 500, legacy reply, partial ack and two remaining batches"
    );
    let batches = received.lock().unwrap();
    assert_eq!(batches.len(), 4);
    assert_eq!(batches[0]["events"][0]["seq"], 0);
    // The legacy response did not retire any observations.
    let first_events = batches[1]["events"].as_array().unwrap();
    assert_eq!(first_events.len(), 256);
    assert_eq!(first_events[2]["kind"], "turn_usage");
    assert_eq!(first_events[2]["payload"], usage_tests::fixture());
    assert_eq!(first_events[2]["scope"], first_events[0]["scope"]);
    assert_eq!(first_events[0]["seq"], 0);
    assert_eq!(first_events[0]["kind"], "runner_result");
    assert_eq!(first_events[0]["payload"]["kind"], "runner_result");
    assert_eq!(first_events[0]["payload"]["runner"], "worker");
    assert_eq!(first_events[0]["scope"]["kitchen"], "kitchen");
    assert_eq!(first_events[0]["scope"]["run"], "run");
    assert_eq!(first_events[0]["scope"]["session"], "session");
    assert_eq!(first_events[0]["scope"]["attempt"], "attempt");
    assert_eq!(first_events[0]["scope"]["project"], "project");
    assert_eq!(first_events[0]["scope"]["repository"], "tee8z/order-up");
    assert!(
        chrono::DateTime::parse_from_rfc3339(first_events[0]["observed_at"].as_str().unwrap())
            .is_ok()
    );

    // Only seq=0 was acknowledged. The next batch fills the free slot.
    let second_events = batches[2]["events"].as_array().unwrap();
    assert_eq!(second_events.len(), 256);
    assert_eq!(second_events[255]["seq"], 256);
    assert_eq!(batches[3]["events"].as_array().unwrap().len(), 1);
    assert_eq!(batches[3]["events"][0]["seq"], 257);
    assert_eq!(second_events[1]["seq"], 2);
    assert_eq!(second_events[1]["payload"], usage_tests::fixture());
    assert_eq!(second_events[0]["seq"], 1);
    assert_eq!(second_events[0]["kind"], "work_split");
    assert_eq!(second_events[0]["payload"]["managed_ms"], 33);
}

#[tokio::test]
async fn direct_http_ingest_fails_closed_on_invalid_config_or_unsafe_token_file() {
    let f = Fixture::new();
    let (config, mut base_env) = f.launch();
    let owner = f.owner.public_key().to_hex();
    let token_dir = tempfile::tempdir().unwrap();
    let world_readable = token_dir.path().join("loose-token");
    fs::write(&world_readable, "secret-token").unwrap();
    fs::set_permissions(&world_readable, fs::Permissions::from_mode(0o644)).unwrap();

    // Missing token while ingest URL is set -> refused.
    let mut no_tok = base_env.clone();
    no_tok.insert(
        "BUZZ_JOB_EVENT_INGEST_URL",
        "http://127.0.0.1:8741/api/v1/job-events".into(),
    );
    assert!(Producer::from_launch(&config, Some(&owner), |k| no_tok.get(k).cloned()).is_err());

    // World-readable token file -> refused.
    let mut loose = no_tok.clone();
    loose.insert(
        "BUZZ_JOB_EVENT_INGEST_TOKEN_FILE",
        world_readable.into_os_string(),
    );
    assert!(Producer::from_launch(&config, Some(&owner), |k| loose.get(k).cloned()).is_err());

    // Invalid scheme -> refused.
    let mut bad_url = base_env.clone();
    bad_url.insert("BUZZ_JOB_EVENT_INGEST_URL", "ftp://example.invalid".into());
    bad_url.insert("BUZZ_JOB_EVENT_INGEST_TOKEN", "tok".into());
    assert!(Producer::from_launch(&config, Some(&owner), |k| bad_url.get(k).cloned()).is_err());

    // Token set without ingest URL -> refused.
    base_env.insert("BUZZ_JOB_EVENT_INGEST_TOKEN", "tok".into());
    assert!(Producer::from_launch(&config, Some(&owner), |k| base_env.get(k).cloned()).is_err());

    // Inline token works when ingest URL is valid.
    let mut inline = f.launch().1;
    inline.insert(
        "BUZZ_JOB_EVENT_INGEST_URL",
        "https://order-up.example.invalid/api/v1/job-events".into(),
    );
    inline.insert("BUZZ_JOB_EVENT_INGEST_TOKEN", "inline-bearer".into());
    let (prod, _l) = Producer::from_launch(&config, Some(&owner), |k| inline.get(k).cloned())
        .unwrap()
        .unwrap();
    assert!(prod.http_ingest.is_some());
    assert!(prod.grant.is_some());
}
