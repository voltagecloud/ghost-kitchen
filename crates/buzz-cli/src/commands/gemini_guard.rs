//! Loopback HTTPS `modelVersion` guard proxy for Antigravity / Gemini CLI (`agy`).
//!
//! Runs an ephemeral per-process loopback `HTTPS_PROXY` scoped solely to the
//! wrapped `agy` child process:
//! - Independent, concurrent handlers with bounded setup and verification.
//! - Placeholder requests cannot identify a concrete tier. They only enforce
//!   Gemini-family membership and exclusion of Flash Lite.
//! - A process-local issuer renews the 24-hour leaf for new handshakes.
//!   Existing connections and the wrapped ACP process continue uninterrupted.
//! - Strictly allowlists TLS inspection to Google Gemini inference hosts; all
//!   other `CONNECT` targets (OAuth, GitHub, tool traffic) are blindly TCP-tunneled.
//! - On `:streamGenerateContent` / `:generateContent`, buffers only until the
//!   first SSE `data:` frame (or JSON body) exposes `modelVersion`. Matching
//!   responses flush immediately; mismatches abort upstream before `200 OK` and
//!   return `503 UNAVAILABLE` for transient burst retries (up to `retry_budget`)
//!   then `400 FAILED_PRECONDITION` (`Silent model downgrade rejected: ...`) on
//!   persistent downgrades so `agy` and `buzz-acp` fail closed immediately.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{Datelike, Timelike};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::error::CliError;

/// Google Gemini / Cloud Code Assist inference hosts subject to `modelVersion`
/// inspection. All other `CONNECT` targets are blindly TCP-tunneled.
pub const INSPECTED_GEMINI_HOSTS: &[&str] = &[
    "daily-cloudcode-pa.googleapis.com",
    "cloudcode-pa.googleapis.com",
    "aicode.googleapis.com",
    "businessaicode.googleapis.com",
    "generativelanguage.googleapis.com",
];

/// Default transient `503 UNAVAILABLE` retries before failing closed with `400`.
pub const DEFAULT_RETRY_BUDGET: u32 = 2;

/// Default sliding window for counting consecutive silent downgrades per model.
pub const DEFAULT_WINDOW_SECS: u64 = 60;

const CERT_HOURS: i64 = 24;
const RENEW_AFTER: Duration = Duration::from_secs((CERT_HOURS as u64 * 60 - 5) * 60);
const SETUP_TIMEOUT: Duration = Duration::from_secs(30);
const VERDICT_TIMEOUT: Duration = Duration::from_secs(120);

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_REQUEST_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_SNIFF_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone)]
pub struct GuardConfig {
    pub retry_budget: u32,
    pub window: Duration,
    pub inspected_hosts: Vec<String>,
    pub upstream_override: Option<SocketAddr>,
    pub upstream_roots: Option<Arc<RootCertStore>>,
}

impl Default for GuardConfig {
    fn default() -> Self {
        Self {
            retry_budget: DEFAULT_RETRY_BUDGET,
            window: Duration::from_secs(DEFAULT_WINDOW_SECS),
            inspected_hosts: INSPECTED_GEMINI_HOSTS
                .iter()
                .map(|h| (*h).to_owned())
                .collect(),
            upstream_override: None,
            upstream_roots: None,
        }
    }
}

#[derive(Debug)]
struct DowngradeEntry {
    consecutive_mismatches: u32,
    last_mismatch_at: Instant,
    last_mismatch_seq: u64,
}

#[derive(Debug, Default)]
struct DowngradeTracker {
    next_seq: AtomicU64,
    entries: Mutex<HashMap<String, DowngradeEntry>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DowngradeAction {
    Retry503 { attempt: u32 },
    FailClosed400 { attempt: u32 },
}

impl DowngradeTracker {
    fn begin_request(&self) -> u64 {
        self.next_seq.fetch_add(1, Ordering::AcqRel)
    }

    fn record_mismatch(
        &self,
        requested_model: &str,
        retry_budget: u32,
        window: Duration,
    ) -> DowngradeAction {
        let key = canonical_model_base(requested_model);
        let now = Instant::now();
        let watermark = self.next_seq.load(Ordering::Acquire);
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(key).or_insert(DowngradeEntry {
            consecutive_mismatches: 0,
            last_mismatch_at: now,
            last_mismatch_seq: watermark,
        });
        if now.duration_since(entry.last_mismatch_at) > window {
            entry.consecutive_mismatches = 0;
        }
        entry.consecutive_mismatches = entry.consecutive_mismatches.saturating_add(1);
        entry.last_mismatch_at = now;
        entry.last_mismatch_seq = watermark;
        if entry.consecutive_mismatches <= retry_budget {
            DowngradeAction::Retry503 {
                attempt: entry.consecutive_mismatches,
            }
        } else {
            DowngradeAction::FailClosed400 {
                attempt: entry.consecutive_mismatches,
            }
        }
    }

    /// Reset the downgrade streak only when a matching response came from a
    /// request started strictly at or after the last mismatch watermark, so
    /// overlapping in-flight requests or unrelated models cannot reset a
    /// bounded retry sequence.
    fn record_match(&self, requested_model: &str, req_seq: u64) {
        let key = canonical_model_base(requested_model);
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get(&key) {
            if req_seq >= entry.last_mismatch_seq {
                map.remove(&key);
            }
        }
    }
}

struct GuardState {
    config: GuardConfig,
    issuer: GuardIssuer,
    leaf: Mutex<GuardLeaf>,
    connector: TlsConnector,
    tracker: DowngradeTracker,
}

pub struct RunningGuard {
    pub addr: SocketAddr,
    pub ca_bundle_path: PathBuf,
    #[allow(dead_code)]
    pub cert_pem: String,
    _tempdir: tempfile::TempDir,
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl RunningGuard {
    pub fn proxy_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = self.task.await;
    }
}

/// Canonical model base identity for comparing a requested model against an
/// upstream-served `modelVersion`.
pub fn canonical_model_base(raw: &str) -> String {
    let tail = raw.trim().rsplit('/').next().unwrap_or("").trim();
    let lower = tail.to_ascii_lowercase();
    let without_ctx = match lower.rfind('[') {
        Some(idx) if lower.ends_with(']') => &lower[..idx],
        _ => lower.as_str(),
    };
    let without_route = match without_ctx.rsplit_once(':') {
        Some((
            prefix,
            "nitro" | "free" | "floor" | "online" | "extended" | "thinking" | "beta",
        )) => prefix,
        _ => without_ctx,
    };
    let mut base = without_route
        .strip_prefix("gemini-")
        .unwrap_or(without_route);

    loop {
        let before = base;
        for suffix in [
            "-minimal",
            "-low",
            "-medium",
            "-high",
            "-xhigh",
            "-max",
            "-thinking",
            "-tiered",
            "-preview",
            "-exp",
            "-latest",
            "-stable",
            "-beta",
            "-alpha",
        ] {
            if let Some(stripped) = base.strip_suffix(suffix) {
                if !stripped.is_empty() {
                    base = stripped;
                }
            }
        }
        if let Some(stripped) = strip_trailing_date_or_revision(base) {
            base = stripped;
        }
        if base == before {
            break;
        }
    }
    base.to_owned()
}

fn is_ascii_digits(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_digit())
}

fn strip_trailing_date_or_revision(s: &str) -> Option<&str> {
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() >= 4
        && is_ascii_digits(parts[parts.len() - 3], 4)
        && is_ascii_digits(parts[parts.len() - 2], 2)
        && is_ascii_digits(parts[parts.len() - 1], 2)
    {
        let cut = parts[parts.len() - 3].len()
            + parts[parts.len() - 2].len()
            + parts[parts.len() - 1].len()
            + 3;
        return (s.len() > cut).then(|| &s[..s.len() - cut]);
    }
    if parts.len() >= 3 {
        let a = parts[parts.len() - 2];
        let b = parts[parts.len() - 1];
        let two_part_date = (is_ascii_digits(a, 2) && is_ascii_digits(b, 4))
            || (is_ascii_digits(a, 4) && is_ascii_digits(b, 2))
            || (is_ascii_digits(a, 2) && is_ascii_digits(b, 2));
        if two_part_date {
            let cut = a.len() + b.len() + 2;
            return (s.len() > cut).then(|| &s[..s.len() - cut]);
        }
    }
    if parts.len() >= 2 {
        let last = parts[parts.len() - 1];
        if is_ascii_digits(last, 8) || is_ascii_digits(last, 3) {
            let cut = last.len() + 1;
            return (s.len() > cut).then(|| &s[..s.len() - cut]);
        }
    }
    None
}

pub fn model_version_matches(requested: &str, served: &str) -> bool {
    let req = canonical_model_base(requested);
    if req.is_empty() {
        return false;
    }
    let got = canonical_model_base(served);
    if got.is_empty() {
        return false;
    }
    if req == got {
        return true;
    }
    if let Some(placeholder_id) = req.strip_prefix("model_placeholder_") {
        if placeholder_id.is_empty() {
            return false;
        }
        let served_tail = served.trim().rsplit('/').next().unwrap_or("").trim();
        let is_gemini_family = served_tail.to_ascii_lowercase().starts_with("gemini-")
            || got.as_bytes().first().is_some_and(u8::is_ascii_digit);
        return is_gemini_family && !got.contains("flash-lite");
    }
    false
}

pub async fn run_cli(args: &[String]) -> Result<(), CliError> {
    let mut retry_budget = DEFAULT_RETRY_BUDGET;
    let mut window_secs = DEFAULT_WINDOW_SECS;
    let mut iter = args.iter();
    let mut command: Vec<&str> = Vec::new();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!(
                    "Usage: ghost-kitchen gemini-guard [--retry-budget N] [--window-secs N] -- <command> [args...]"
                );
                return Ok(());
            }
            "--retry-budget" => {
                let val = iter
                    .next()
                    .ok_or_else(|| CliError::Other("--retry-budget requires a number".into()))?;
                retry_budget = val
                    .parse::<u32>()
                    .map_err(|e| CliError::Other(format!("invalid --retry-budget: {e}")))?;
            }
            "--window-secs" => {
                let val = iter
                    .next()
                    .ok_or_else(|| CliError::Other("--window-secs requires a number".into()))?;
                window_secs = val
                    .parse::<u64>()
                    .map_err(|e| CliError::Other(format!("invalid --window-secs: {e}")))?;
            }
            "--" => {
                command.extend(iter.map(String::as_str));
                break;
            }
            other if other.starts_with('-') => {
                return Err(CliError::Other(format!(
                    "unknown gemini-guard flag `{other}` (pass `--` before the wrapped command)"
                )));
            }
            other => {
                command.push(other);
                command.extend(iter.map(String::as_str));
                break;
            }
        }
    }

    let Some((program, child_args)) = command.split_first() else {
        return Err(CliError::Other(
            "missing wrapped command (usage: ghost-kitchen gemini-guard -- <cmd> [args...])".into(),
        ));
    };

    let guard = start_guard(GuardConfig {
        retry_budget,
        window: Duration::from_secs(window_secs),
        ..GuardConfig::default()
    })
    .await
    .map_err(CliError::Other)?;

    let proxy_url = guard.proxy_url();
    let mut child = tokio::process::Command::new(program)
        .args(child_args)
        .env("HTTPS_PROXY", &proxy_url)
        .env("https_proxy", &proxy_url)
        .env("SSL_CERT_FILE", &guard.ca_bundle_path)
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| CliError::Other(format!("failed to spawn `{program}`: {e}")))?;

    // An EOF can requeue a turn after tool effects. Certificate maintenance
    // must never end the child or reset its per-model downgrade history.
    let status = wait_with_signal_forwarding(&mut child).await;
    guard.shutdown().await;
    let status = status.map_err(CliError::Other)?;

    if status.success() {
        return Ok(());
    }
    let code = status.code().unwrap_or(1);
    std::process::exit(code);
}

#[cfg(unix)]
async fn wait_with_signal_forwarding(
    child: &mut tokio::process::Child,
) -> Result<std::process::ExitStatus, String> {
    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;
    use tokio::signal::unix::{signal, SignalKind};
    let mut sigterm = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
    let mut sigint = signal(SignalKind::interrupt()).map_err(|e| e.to_string())?;
    loop {
        tokio::select! {
            res = child.wait() => return res.map_err(|e| format!("failed waiting for wrapped child: {e}")),
            _ = sigterm.recv() => {
                if let Some(pid) = child.id() {
                    let _ = kill(Pid::from_raw(pid as i32), Signal::SIGTERM);
                }
            }
            _ = sigint.recv() => {
                if let Some(pid) = child.id() {
                    let _ = kill(Pid::from_raw(pid as i32), Signal::SIGINT);
                }
            }
        }
    }
}

#[cfg(not(unix))]
async fn wait_with_signal_forwarding(
    child: &mut tokio::process::Child,
) -> Result<std::process::ExitStatus, String> {
    child
        .wait()
        .await
        .map_err(|e| format!("failed waiting for wrapped child: {e}"))
}

pub async fn start_guard(config: GuardConfig) -> Result<RunningGuard, String> {
    let _ = rustls::crypto::ring::default_provider().install_default();

    let issuer = GuardIssuer::new()?;
    let leaf = issuer.issue(&config.inspected_hosts)?;
    let ca_pem = encode_pem("CERTIFICATE", issuer.cert.as_ref());

    let roots = match &config.upstream_roots {
        Some(custom) => Arc::clone(custom),
        None => Arc::new(load_system_root_store()?),
    };
    let client_cfg = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();

    let tempdir = tempfile::Builder::new()
        .prefix("ghost-kitchen-gemini-guard-")
        .tempdir()
        .map_err(|e| format!("failed to create guard tempdir: {e}"))?;
    std::fs::set_permissions(tempdir.path(), std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("failed to chmod guard tempdir: {e}"))?;
    let ca_bundle_path = tempdir.path().join("ca-bundle.pem");
    write_combined_ca_bundle(&ca_bundle_path, &ca_pem)?;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("failed to bind loopback guard listener: {e}"))?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;

    let state = Arc::new(GuardState {
        config,
        issuer,
        leaf: Mutex::new(leaf),
        connector: TlsConnector::from(Arc::new(client_cfg)),
        tracker: DowngradeTracker::default(),
    });

    let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let mut clients = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                biased;
                _ = &mut shutdown_rx => break,
                _ = clients.join_next(), if !clients.is_empty() => {},

                accepted = listener.accept() => {
                    let Ok((stream, _peer)) = accepted else {
                        // A transient accept error must not retire the wrapper.
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    };
                    let st = Arc::clone(&state);
                    clients.spawn(async move {
                        if handle_client(stream, st).await.is_err() {
                            // Avoid logging arbitrary request data.
                            eprintln!("ghost-kitchen gemini-guard: connection closed before completion");
                        }
                    });
                }
            }
        }
        clients.shutdown().await;
    });

    Ok(RunningGuard {
        addr,
        ca_bundle_path,
        cert_pem: ca_pem,
        _tempdir: tempdir,
        shutdown_tx: Some(shutdown_tx),
        task,
    })
}

fn load_system_root_store() -> Result<RootCertStore, String> {
    let mut store = RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    let mut added = 0usize;
    for cert in native.certs {
        if store.add(cert).is_ok() {
            added += 1;
        }
    }
    if added == 0 {
        return Err("no system root certificates loaded for gemini-guard upstream TLS".into());
    }
    Ok(store)
}

fn write_combined_ca_bundle(dest: &Path, ephemeral_pem: &str) -> Result<(), String> {
    let mut combined = Vec::new();
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(existing) = std::env::var_os("SSL_CERT_FILE") {
        if !existing.is_empty() {
            candidates.push(PathBuf::from(existing));
        }
    }
    for path in [
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/ssl/certs/ca-bundle.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/etc/ssl/ca-bundle.pem",
    ] {
        candidates.push(PathBuf::from(path));
    }
    for path in candidates {
        if let Ok(bytes) = std::fs::read(&path) {
            if !bytes.is_empty() {
                combined.extend_from_slice(&bytes);
                if !combined.ends_with(b"\n") {
                    combined.push(b'\n');
                }
                break;
            }
        }
    }
    combined.extend_from_slice(ephemeral_pem.as_bytes());
    std::fs::write(dest, &combined).map_err(|e| format!("failed to write CA bundle: {e}"))?;
    std::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("failed to chmod CA bundle: {e}"))?;
    Ok(())
}

async fn setup<T, E: std::fmt::Display>(
    operation: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, String> {
    tokio::time::timeout(SETUP_TIMEOUT, operation)
        .await
        .map_err(|_| "guard connection setup timed out".to_owned())?
        .map_err(|e| e.to_string())
}

async fn handle_client(mut stream: TcpStream, state: Arc<GuardState>) -> Result<(), String> {
    let header_bytes = setup(read_until_double_crlf(&mut stream, MAX_HEADER_BYTES)).await?;
    let header_str =
        std::str::from_utf8(&header_bytes).map_err(|_| "non-UTF8 proxy request header")?;
    let first_line = header_str.lines().next().unwrap_or_default();
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    if method != "CONNECT" || target.is_empty() {
        setup(stream.write_all(
            b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ))
        .await?;
        return Ok(());
    }

    let (host, port) = parse_host_port(target)?;
    let should_inspect = state
        .config
        .inspected_hosts
        .iter()
        .any(|h| h.eq_ignore_ascii_case(&host));

    if !should_inspect {
        let mut upstream = setup(TcpStream::connect((host.as_str(), port))).await?;
        setup(stream.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")).await?;
        tokio::io::copy_bidirectional(&mut stream, &mut upstream)
            .await
            .map_err(|e| e.to_string())?;
        return Ok(());
    }

    setup(stream.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")).await?;
    let acceptor = {
        let mut leaf = state.leaf.lock().unwrap_or_else(|e| e.into_inner());
        if leaf.issued.elapsed() >= RENEW_AFTER || chrono::Utc::now() >= leaf.renew_at {
            *leaf = state.issuer.issue(&state.config.inspected_hosts)?;
        }
        leaf.acceptor.clone()
    };
    let mut client_tls = setup(acceptor.accept(stream)).await?;

    handle_inspected_http(&mut client_tls, &host, port, &state).await
}

fn parse_host_port(target: &str) -> Result<(String, u16), String> {
    let (host, port_str) = target
        .rsplit_once(':')
        .ok_or_else(|| format!("invalid CONNECT target `{target}`"))?;
    let host = host.trim_matches(|c| c == '[' || c == ']');
    let port: u16 = port_str
        .parse()
        .map_err(|e| format!("invalid CONNECT port in `{target}`: {e}"))?;
    if host.is_empty() {
        return Err("empty CONNECT host".into());
    }
    Ok((host.to_owned(), port))
}

async fn write_guard_error_response<S>(
    client: &mut S,
    http_status: u16,
    reason_phrase: &str,
    rpc_status: &str,
    msg: &str,
) -> Result<(), String>
where
    S: AsyncWrite + Unpin,
{
    let body = json!({
        "error": {
            "code": http_status,
            "message": msg,
            "status": rpc_status,
        }
    })
    .to_string();
    let resp = format!(
        "HTTP/1.1 {http_status} {reason_phrase}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    setup(client.write_all(resp.as_bytes())).await?;
    setup(client.shutdown()).await?;
    Ok(())
}

async fn handle_inspected_http<S>(
    client: &mut S,
    host: &str,
    port: u16,
    state: &GuardState,
) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let Some(req) = setup(read_http_request(client)).await? else {
        return Ok(());
    };
    let is_generation = req.method.eq_ignore_ascii_case("POST")
        && (req.path.contains(":streamGenerateContent") || req.path.contains(":generateContent"));
    let req_seq = state.tracker.begin_request();
    let requested_model = if is_generation {
        match extract_requested_model_checked(&req.path, &req.body) {
            RequestedModel::Valid(model) => Some(model),
            RequestedModel::Contradictory { path, body } => {
                let msg = format!(
                    "Model request unverified: unverified(contradictory_request_model:path={path},body={body})"
                );
                eprintln!("ghost-kitchen gemini-guard: {msg}");
                return write_guard_error_response(
                    client,
                    400,
                    "Bad Request",
                    "FAILED_PRECONDITION",
                    &msg,
                )
                .await;
            }
            RequestedModel::MissingOrMalformed => {
                let msg = "Model request unverified: unverified(missing_request_model)";
                eprintln!("ghost-kitchen gemini-guard: {msg}");
                return write_guard_error_response(
                    client,
                    400,
                    "Bad Request",
                    "FAILED_PRECONDITION",
                    msg,
                )
                .await;
            }
        }
    } else {
        None
    };

    // One request per connection (Connection: close). Once the full request
    // is consumed, EOF/error means abandonment and extra bytes are pipelining.
    // Dropping the losing future closes the upstream even during a TLS read.
    let mut extra = [0_u8; 1];
    // Establish TLS separately from the first HTTP write.
    // No HTTP request could have reached the provider on setup failure. Let
    // the caller see the transport error, without a model verdict or notice.
    let deadline = tokio::time::Instant::now() + VERDICT_TIMEOUT;
    let upstream = tokio::select! {
        biased;
        _ = client.read(&mut extra) => return Err("guard client disconnected or pipelined".into()),
        result = tokio::time::timeout_at(deadline, connect_upstream(state, host, port)) =>
            result.map_err(|_| "upstream setup timed out")??,
    };
    // The first write can fail after a partial send. From here on, even a
    // timeout must fail closed. Setup consumed part of this same deadline.
    if tokio::time::Instant::now() >= deadline {
        return Err("upstream setup timed out".into());
    }
    let pending = prepare_response(upstream, &req, requested_model.as_deref());
    let response = tokio::select! {
        biased;
        _ = client.read(&mut extra) => return Err("guard client disconnected or pipelined".into()),
        result = tokio::time::timeout_at(deadline, pending) => result,
    };
    let mut response = match response {
        Ok(Ok(response)) => response,
        error => {
            if !is_generation {
                return Err("upstream connection failed".into());
            }
            let message = if error.is_err() {
                "Model response unverified: unverified(verification_timeout)"
            } else {
                "Model response unverified: unverified(upstream_error)"
            };
            return write_guard_error_response(
                client,
                400,
                "Bad Request",
                "FAILED_PRECONDITION",
                message,
            )
            .await;
        }
    };
    let Some((requested_model, verdict)) = requested_model.zip(response.verdict.take()) else {
        return response.forward(client).await;
    };
    let is_chunked = response.is_chunked;
    let body_buf = &response.body;
    match verdict {
        ServedModelCheck::None => {
            let reason = if body_buf.len() >= MAX_SNIFF_BYTES {
                "unverified(sniff_limit_exceeded)"
            } else if response_prefix_is_malformed(body_buf, is_chunked) {
                "unverified(malformed_response)"
            } else {
                "unverified(missing_model_version)"
            };
            drop(response);
            let msg = format!("Model response unverified: {reason}");
            eprintln!(
                "ghost-kitchen gemini-guard: unverified generation rejected: requested={requested_model} reason={reason} status=400"
            );
            return write_guard_error_response(
                client,
                400,
                "Bad Request",
                "FAILED_PRECONDITION",
                &msg,
            )
            .await;
        }
        ServedModelCheck::Conflicting { first, second } => {
            drop(response);
            let msg = format!(
                "Model response unverified: unverified(conflicting_served_models:{first}_vs_{second})"
            );
            eprintln!(
                "ghost-kitchen gemini-guard: conflicting served models rejected: requested={requested_model} first={first} second={second} status=400"
            );
            return write_guard_error_response(
                client,
                400,
                "Bad Request",
                "FAILED_PRECONDITION",
                &msg,
            )
            .await;
        }
        ServedModelCheck::Mismatch(served) => {
            drop(response);
            let action = state.tracker.record_mismatch(
                &requested_model,
                state.config.retry_budget,
                state.config.window,
            );
            let (http_status, reason_phrase, rpc_status, msg) = match action {
                DowngradeAction::Retry503 { attempt } => (
                    503u16,
                    "Service Unavailable",
                    "UNAVAILABLE",
                    format!(
                        "Transient silent model downgrade rejected (attempt {attempt}): requested {requested_model}, upstream served {served}"
                    ),
                ),
                DowngradeAction::FailClosed400 { .. } => (
                    400u16,
                    "Bad Request",
                    "FAILED_PRECONDITION",
                    format!(
                        "Silent model downgrade rejected: requested {requested_model}, upstream served {served}"
                    ),
                ),
            };
            eprintln!(
                "ghost-kitchen gemini-guard: silent model downgrade rejected: requested={requested_model} served={served} status={http_status}"
            );
            return write_guard_error_response(
                client,
                http_status,
                reason_phrase,
                rpc_status,
                &msg,
            )
            .await;
        }
        ServedModelCheck::Matched => {
            state.tracker.record_match(&requested_model, req_seq);
        }
    }

    response.forward(client).await
}

struct PendingResponse {
    upstream: tokio_rustls::client::TlsStream<TcpStream>,
    headers: Vec<u8>,
    body: Vec<u8>,
    is_chunked: bool,
    verdict: Option<ServedModelCheck>,
}

impl PendingResponse {
    // A verified stream may legitimately run longer than the verdict deadline.
    async fn forward<S: AsyncWrite + Unpin>(mut self, client: &mut S) -> Result<(), String> {
        client
            .write_all(&self.headers)
            .await
            .map_err(|e| e.to_string())?;
        client
            .write_all(&self.body)
            .await
            .map_err(|e| e.to_string())?;
        let copied = tokio::io::copy(&mut self.upstream, client).await;
        client.shutdown().await.map_err(|e| e.to_string())?;
        copied.map(|_| ()).map_err(|e| e.to_string())
    }
}

async fn connect_upstream(
    state: &GuardState,
    host: &str,
    port: u16,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, String> {
    let stream = match state.config.upstream_override {
        Some(addr) => setup(TcpStream::connect(addr)).await?,
        None => setup(TcpStream::connect((host, port))).await?,
    };
    let name = ServerName::try_from(host.to_owned()).map_err(|_| "invalid upstream host")?;
    setup(state.connector.connect(name, stream)).await
}

async fn prepare_response(
    mut upstream: tokio_rustls::client::TlsStream<TcpStream>,
    req: &ParsedHttpRequest,
    requested_model: Option<&str>,
) -> Result<PendingResponse, String> {
    setup(upstream.write_all(&build_forward_request(req, requested_model.is_some()))).await?;
    let Some(requested_model) = requested_model else {
        // Preserve byte-for-byte forwarding for non-generation traffic.
        return Ok(PendingResponse {
            upstream,
            headers: Vec::new(),
            body: Vec::new(),
            is_chunked: false,
            verdict: None,
        });
    };
    let (headers, initial_body, status_code, is_chunked) =
        read_response_headers(&mut upstream).await?;
    if !(200..300).contains(&status_code) {
        return Ok(PendingResponse {
            upstream,
            headers,
            body: initial_body,
            is_chunked,
            verdict: None,
        });
    }
    let mut body_buf = initial_body;
    let mut verdict = inspect_served_models(&body_buf, is_chunked, requested_model);
    let mut chunk_buf = [0u8; 8192];

    while matches!(verdict, ServedModelCheck::None) && body_buf.len() < MAX_SNIFF_BYTES {
        let to_read = (MAX_SNIFF_BYTES - body_buf.len()).min(chunk_buf.len());
        let n = upstream
            .read(&mut chunk_buf[..to_read])
            .await
            .map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        body_buf.extend_from_slice(&chunk_buf[..n]);
        verdict = inspect_served_models(&body_buf, is_chunked, requested_model);
    }

    Ok(PendingResponse {
        upstream,
        headers,
        body: body_buf,
        is_chunked,
        verdict: Some(verdict),
    })
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    version: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

async fn read_until_double_crlf<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut buf = Vec::with_capacity(1024);
    let mut byte = [0u8; 1];
    while buf.len() < max_bytes {
        let n = reader.read(&mut byte).await.map_err(|e| e.to_string())?;
        if n == 0 {
            if buf.is_empty() {
                return Err("unexpected EOF reading HTTP headers".into());
            }
            break;
        }
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") {
            return Ok(buf);
        }
    }
    Err(format!("HTTP headers exceeded {max_bytes} bytes"))
}

async fn read_http_request<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<ParsedHttpRequest>, String> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_double_crlf(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err("HTTP request headers exceeded limit".into());
        }
        let n = reader.read(&mut tmp).await.map_err(|e| e.to_string())?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err("unexpected EOF while reading HTTP request headers".into());
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let head =
        std::str::from_utf8(&buf[..header_end]).map_err(|_| "non-UTF8 HTTP request headers")?;
    let mut lines = head.split("\r\n");
    let req_line = lines.next().unwrap_or_default();
    let mut req_parts = req_line.split_whitespace();
    let method = req_parts
        .next()
        .ok_or_else(|| "missing HTTP method".to_owned())?
        .to_owned();
    let path = req_parts
        .next()
        .ok_or_else(|| "missing HTTP path".to_owned())?
        .to_owned();
    let version = req_parts.next().unwrap_or("HTTP/1.1").to_owned();

    let mut headers = Vec::new();
    let mut content_length: usize = 0;
    let mut is_chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let k_trim = k.trim();
            let v_trim = v.trim();
            if k_trim.eq_ignore_ascii_case("content-length") {
                content_length = v_trim.parse::<usize>().unwrap_or(0);
            } else if k_trim.eq_ignore_ascii_case("transfer-encoding")
                && v_trim.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
            headers.push((k_trim.to_owned(), v_trim.to_owned()));
        }
    }

    let mut rest = buf.split_off(header_end + 4);
    let body = if is_chunked {
        read_chunked_body(reader, rest, MAX_REQUEST_BODY_BYTES).await?
    } else {
        if content_length > MAX_REQUEST_BODY_BYTES {
            return Err("HTTP request body exceeds limit".into());
        }
        while rest.len() < content_length {
            let need = (content_length - rest.len()).min(tmp.len());
            let n = reader
                .read(&mut tmp[..need])
                .await
                .map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            rest.extend_from_slice(&tmp[..n]);
        }
        rest.truncate(content_length);
        rest
    };

    Ok(Some(ParsedHttpRequest {
        method,
        path,
        version,
        headers,
        body,
    }))
}

async fn read_chunked_body<R: AsyncRead + Unpin>(
    reader: &mut R,
    mut buf: Vec<u8>,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let crlf = loop {
            if let Some(pos) = find_crlf(&buf) {
                break pos;
            }
            let n = reader.read(&mut tmp).await.map_err(|e| e.to_string())?;
            if n == 0 {
                return Ok(out);
            }
            buf.extend_from_slice(&tmp[..n]);
        };
        let size_line =
            std::str::from_utf8(&buf[..crlf]).map_err(|_| "invalid chunked size line")?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| format!("invalid chunk hex size `{size_hex}`"))?;
        buf.drain(..crlf + 2);
        if size == 0 {
            return Ok(out);
        }
        if out.len().saturating_add(size) > max_bytes {
            return Err("chunked request body exceeds limit".into());
        }
        while buf.len() < size + 2 {
            let n = reader.read(&mut tmp).await.map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let take = size.min(buf.len());
        out.extend_from_slice(&buf[..take]);
        let drain = (size + 2).min(buf.len());
        buf.drain(..drain);
    }
}

fn build_forward_request(req: &ParsedHttpRequest, strip_compression: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(512 + req.body.len());
    out.extend_from_slice(format!("{} {} {}\r\n", req.method, req.path, req.version).as_bytes());
    for (k, v) in &req.headers {
        if k.eq_ignore_ascii_case("connection")
            || k.eq_ignore_ascii_case("proxy-connection")
            || k.eq_ignore_ascii_case("transfer-encoding")
            || k.eq_ignore_ascii_case("content-length")
            || (strip_compression && k.eq_ignore_ascii_case("accept-encoding"))
        {
            continue;
        }
        out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
    }
    if strip_compression {
        out.extend_from_slice(b"Accept-Encoding: identity\r\n");
    }
    out.extend_from_slice(format!("Content-Length: {}\r\n", req.body.len()).as_bytes());
    out.extend_from_slice(b"Connection: close\r\n\r\n");
    out.extend_from_slice(&req.body);
    out
}

async fn read_response_headers<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<(Vec<u8>, Vec<u8>, u16, bool), String> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_double_crlf(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err("upstream HTTP response headers exceeded limit".into());
        }
        let n = reader.read(&mut tmp).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("unexpected EOF reading upstream HTTP response headers".into());
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let rest = buf.split_off(header_end + 4);
    let head = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| "non-UTF8 upstream HTTP response headers")?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(502);
    let is_chunked = lines.any(|line| {
        line.split_once(':').is_some_and(|(k, v)| {
            k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
        })
    });
    Ok((buf, rest, status_code, is_chunked))
}

fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn find_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(2).position(|w| w == b"\r\n")
}

enum RequestedModel {
    Valid(String),
    Contradictory { path: String, body: String },
    MissingOrMalformed,
}

fn extract_requested_model_checked(path: &str, body: &[u8]) -> RequestedModel {
    let body_model = if !body.is_empty() {
        let Ok(parsed) = serde_json::from_slice::<Value>(body) else {
            return RequestedModel::MissingOrMalformed;
        };
        let Some(map) = parsed.as_object() else {
            return RequestedModel::MissingOrMalformed;
        };
        if let Some(model_val) = map.get("model") {
            let Some(model) = model_val
                .as_str()
                .map(str::trim)
                .filter(|s| !canonical_model_base(s).is_empty())
            else {
                return RequestedModel::MissingOrMalformed;
            };
            Some(model.to_owned())
        } else {
            None
        }
    } else {
        None
    };

    let path_only = path.split('?').next().unwrap_or(path);
    let path_model = if let Some((_, tail)) = path_only.rsplit_once("/models/") {
        if let Some((model, _action)) = tail.split_once(':') {
            let trimmed = model.trim();
            if canonical_model_base(trimmed).is_empty() {
                return RequestedModel::MissingOrMalformed;
            }
            Some(trimmed.to_owned())
        } else {
            None
        }
    } else {
        None
    };

    match (path_model, body_model) {
        (Some(p), Some(b)) => {
            if model_version_matches(&p, &b) && model_version_matches(&b, &p) {
                RequestedModel::Valid(b)
            } else {
                RequestedModel::Contradictory { path: p, body: b }
            }
        }
        (None, Some(b)) => RequestedModel::Valid(b),
        (Some(p), None) => RequestedModel::Valid(p),
        (None, None) => RequestedModel::MissingOrMalformed,
    }
}

fn response_prefix_is_malformed(raw_body: &[u8], is_chunked: bool) -> bool {
    let decoded_storage;
    let payload: &[u8] = if is_chunked {
        decoded_storage = decode_chunked_prefix(raw_body);
        if !raw_body.is_empty() && decoded_storage.is_empty() && !raw_body.starts_with(b"0\r\n") {
            return true;
        }
        &decoded_storage
    } else {
        raw_body
    };
    let Ok(text) = std::str::from_utf8(payload) else {
        return true;
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let mut saw_sse = false;
    for line in trimmed.lines() {
        let line = line.trim();
        if let Some(json_part) = line.strip_prefix("data:") {
            saw_sse = true;
            let json_part = json_part.trim();
            if !json_part.is_empty()
                && json_part != "[DONE]"
                && serde_json::from_str::<Value>(json_part).is_err()
            {
                return true;
            }
        }
    }
    if !saw_sse && serde_json::from_str::<Value>(trimmed).is_err() {
        return true;
    }
    false
}

fn decode_chunked_prefix(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut pos = 0usize;
    while pos < raw.len() {
        let Some(rel_crlf) = find_crlf(&raw[pos..]) else {
            break;
        };
        let Ok(size_line) = std::str::from_utf8(&raw[pos..pos + rel_crlf]) else {
            break;
        };
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_hex, 16) else {
            break;
        };
        pos += rel_crlf + 2;
        if size == 0 {
            break;
        }
        let avail = (raw.len() - pos).min(size);
        out.extend_from_slice(&raw[pos..pos + avail]);
        if avail < size {
            break;
        }
        pos += size;
        if raw[pos..].starts_with(b"\r\n") {
            pos += 2;
        } else {
            break;
        }
    }
    out
}

enum ServedModelCheck {
    None,
    Matched,
    Mismatch(String),
    Conflicting { first: String, second: String },
}

fn collect_served_models(raw_body: &[u8], is_chunked: bool) -> Vec<String> {
    let decoded_storage;
    let payload: &[u8] = if is_chunked {
        decoded_storage = decode_chunked_prefix(raw_body);
        &decoded_storage
    } else {
        raw_body
    };
    let Ok(text) = std::str::from_utf8(payload) else {
        return Vec::new();
    };

    let mut found = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(json_part) = trimmed.strip_prefix("data:") {
            let json_part = json_part.trim();
            if json_part.is_empty() || json_part == "[DONE]" {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<Value>(json_part) {
                collect_model_versions_from_json(&val, &mut found);
            }
        }
    }

    if let Ok(val) = serde_json::from_str::<Value>(text.trim()) {
        collect_model_versions_from_json(&val, &mut found);
    }
    found
}

fn inspect_served_models(
    raw_body: &[u8],
    is_chunked: bool,
    requested_model: &str,
) -> ServedModelCheck {
    let found = collect_served_models(raw_body, is_chunked);
    let Some(first) = found.first() else {
        return ServedModelCheck::None;
    };
    for served in &found {
        if !model_version_matches(requested_model, served) {
            return ServedModelCheck::Mismatch(served.clone());
        }
    }
    let first_base = canonical_model_base(first);
    for other in found.iter().skip(1) {
        if canonical_model_base(other) != first_base {
            return ServedModelCheck::Conflicting {
                first: first.clone(),
                second: other.clone(),
            };
        }
    }
    ServedModelCheck::Matched
}

fn collect_model_versions_from_json(val: &Value, out: &mut Vec<String>) {
    if let Some(arr) = val.as_array() {
        for item in arr {
            collect_model_versions_from_json(item, out);
        }
        return;
    }
    for candidate in [
        val.pointer("/response/modelVersion"),
        val.get("modelVersion"),
        val.pointer("/response/model_version"),
        val.get("model_version"),
    ] {
        if let Some(s) = candidate
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.push(s.to_owned());
        }
    }
}

// The wrapped client may load SSL_CERT_FILE just once. Keep its trust
// anchor stable for this process. Only the public certificate goes to disk.
struct GuardIssuer {
    key: EcdsaKeyPair,
    cert: CertificateDer<'static>,
}

struct GuardLeaf {
    acceptor: TlsAcceptor,
    issued: tokio::time::Instant,
    renew_at: chrono::DateTime<chrono::Utc>,
}

fn signature_algorithm() -> Vec<u8> {
    der_sequence(&[der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02])])
}

fn cn_name(cn: &str) -> Vec<u8> {
    let cn_oid = der_oid(&[0x55, 0x04, 0x03]);
    let cn_val = der_utf8_string(cn);
    der_sequence(&[der_set(&[der_sequence(&[cn_oid, cn_val])])])
}

fn ec_pub_alg() -> Vec<u8> {
    der_sequence(&[
        der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01]),
        der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]),
    ])
}

impl GuardIssuer {
    fn new() -> Result<Self, String> {
        let rng = SystemRandom::new();
        let ca_pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
            .map_err(|_| "failed to generate ephemeral CA ECDSA P-256 key")?;
        let ca_key =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, ca_pkcs8.as_ref(), &rng)
                .map_err(|_| "failed to parse generated CA ECDSA key")?;

        let mut ca_serial = [0u8; 8];
        rng.fill(&mut ca_serial)
            .map_err(|_| "failed to generate CA cert serial")?;
        ca_serial[0] = (ca_serial[0] & 0x7f) | 0x01;
        let now = chrono::Utc::now();
        let not_before = format_utc_time(now - chrono::Duration::hours(1));
        let not_after = format_utc_time(now + chrono::Duration::days(3650));
        let sig_alg = signature_algorithm();
        let ca_name = cn_name("ghost-kitchen-gemini-guard-ca");
        let ca_spki = der_sequence(&[ec_pub_alg(), der_bit_string(ca_key.public_key().as_ref())]);

        let ca_basic_constraints = der_sequence(&[
            der_oid(&[0x55, 0x1d, 0x13]),
            der_bool(true),
            der_octet_string(&der_sequence(&[der_bool(true)])),
        ]);
        let ca_key_usage = der_sequence(&[
            der_oid(&[0x55, 0x1d, 0x0f]),
            der_bool(true),
            der_octet_string(&[0x03, 0x02, 0x01, 0x06]),
        ]);
        let ca_extensions = der_explicit(3, &der_sequence(&[ca_basic_constraints, ca_key_usage]));

        let ca_tbs = der_sequence(&[
            der_explicit(0, &der_integer(&[0x02])),
            der_integer(&ca_serial),
            sig_alg.clone(),
            ca_name.clone(),
            der_sequence(&[not_before, not_after]),
            ca_name,
            ca_spki,
            ca_extensions,
        ]);
        let ca_sig = ca_key
            .sign(&rng, &ca_tbs)
            .map_err(|_| "failed to sign ephemeral CA certificate")?;
        let ca_cert_bytes = der_sequence(&[ca_tbs, sig_alg, der_bit_string(ca_sig.as_ref())]);
        Ok(Self {
            key: ca_key,
            cert: CertificateDer::from(ca_cert_bytes),
        })
    }

    fn issue(&self, dns_names: &[String]) -> Result<GuardLeaf, String> {
        let rng = SystemRandom::new();
        let leaf_pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
            .map_err(|_| "failed to generate ephemeral leaf ECDSA P-256 key")?;
        let leaf_key =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, leaf_pkcs8.as_ref(), &rng)
                .map_err(|_| "failed to parse generated leaf ECDSA key")?;

        let mut leaf_serial = [0u8; 8];
        rng.fill(&mut leaf_serial)
            .map_err(|_| "failed to generate leaf cert serial")?;
        leaf_serial[0] = (leaf_serial[0] & 0x7f) | 0x02;
        let issued = tokio::time::Instant::now();
        let now = chrono::Utc::now();
        let not_before = format_utc_time(now - chrono::Duration::hours(1));
        let expires = now + chrono::Duration::hours(CERT_HOURS);
        let not_after = format_utc_time(expires);
        let sig_alg = signature_algorithm();
        let ca_name = cn_name("ghost-kitchen-gemini-guard-ca");
        let leaf_name = cn_name("ghost-kitchen-gemini-guard");
        let leaf_spki =
            der_sequence(&[ec_pub_alg(), der_bit_string(leaf_key.public_key().as_ref())]);

        let leaf_basic_constraints = der_sequence(&[
            der_oid(&[0x55, 0x1d, 0x13]),
            der_bool(true),
            der_octet_string(&der_sequence(&[])),
        ]);
        let leaf_key_usage = der_sequence(&[
            der_oid(&[0x55, 0x1d, 0x0f]),
            der_bool(true),
            der_octet_string(&[0x03, 0x02, 0x07, 0x80]),
        ]);
        let eku = der_sequence(&[
            der_oid(&[0x55, 0x1d, 0x25]),
            der_octet_string(&der_sequence(&[der_oid(&[
                0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01,
            ])])),
        ]);
        let san_entries: Vec<Vec<u8>> = dns_names
            .iter()
            .map(|dns| der_tag(0x82, dns.as_bytes()))
            .collect();
        let san = der_sequence(&[
            der_oid(&[0x55, 0x1d, 0x11]),
            der_octet_string(&der_sequence(&san_entries)),
        ]);
        let leaf_extensions = der_explicit(
            3,
            &der_sequence(&[leaf_basic_constraints, leaf_key_usage, eku, san]),
        );

        let leaf_tbs = der_sequence(&[
            der_explicit(0, &der_integer(&[0x02])),
            der_integer(&leaf_serial),
            sig_alg.clone(),
            ca_name,
            der_sequence(&[not_before, not_after]),
            leaf_name,
            leaf_spki,
            leaf_extensions,
        ]);
        let leaf_sig = self
            .key
            .sign(&rng, &leaf_tbs)
            .map_err(|_| "failed to sign ephemeral leaf certificate")?;
        let leaf_cert_bytes = der_sequence(&[leaf_tbs, sig_alg, der_bit_string(leaf_sig.as_ref())]);

        let server_cfg = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(leaf_cert_bytes), self.cert.clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_pkcs8.as_ref().to_vec())),
            )
            .map_err(|e| format!("failed to build guard TLS ServerConfig: {e}"))?;
        Ok(GuardLeaf {
            acceptor: TlsAcceptor::from(Arc::new(server_cfg)),
            issued,
            renew_at: expires - chrono::Duration::minutes(5),
        })
    }
}

fn format_utc_time(dt: chrono::DateTime<chrono::Utc>) -> Vec<u8> {
    if dt.year() >= 2050 {
        return der_tag(0x18, dt.format("%Y%m%d%H%M%SZ").to_string().as_bytes());
    }
    let s = format!(
        "{:02}{:02}{:02}{:02}{:02}{:02}Z",
        dt.year() % 100,
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    );
    der_tag(0x17, s.as_bytes())
}

fn der_tag(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 5 + content.len());
    out.push(tag);
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else {
        let mut len_bytes = Vec::new();
        let mut rem = len;
        while rem > 0 {
            len_bytes.push((rem & 0xff) as u8);
            rem >>= 8;
        }
        len_bytes.reverse();
        out.push(0x80 | (len_bytes.len() as u8));
        out.extend_from_slice(&len_bytes);
    }
    out.extend_from_slice(content);
    out
}

fn der_sequence(items: &[Vec<u8>]) -> Vec<u8> {
    let body: Vec<u8> = items.iter().flat_map(|v| v.iter().copied()).collect();
    der_tag(0x30, &body)
}

fn der_set(items: &[Vec<u8>]) -> Vec<u8> {
    let body: Vec<u8> = items.iter().flat_map(|v| v.iter().copied()).collect();
    der_tag(0x31, &body)
}

fn der_explicit(tag_num: u8, inner: &[u8]) -> Vec<u8> {
    der_tag(0xa0 | tag_num, inner)
}

fn der_integer(bytes: &[u8]) -> Vec<u8> {
    let mut trimmed = bytes;
    while trimmed.len() > 1 && trimmed[0] == 0 && (trimmed[1] & 0x80) == 0 {
        trimmed = &trimmed[1..];
    }
    if trimmed.first().is_some_and(|b| (b & 0x80) != 0) {
        let mut prefixed = Vec::with_capacity(trimmed.len() + 1);
        prefixed.push(0x00);
        prefixed.extend_from_slice(trimmed);
        der_tag(0x02, &prefixed)
    } else {
        der_tag(0x02, trimmed)
    }
}

fn der_oid(encoded: &[u8]) -> Vec<u8> {
    der_tag(0x06, encoded)
}

fn der_bool(val: bool) -> Vec<u8> {
    der_tag(0x01, &[if val { 0xff } else { 0x00 }])
}

fn der_octet_string(bytes: &[u8]) -> Vec<u8> {
    der_tag(0x04, bytes)
}

fn der_utf8_string(s: &str) -> Vec<u8> {
    der_tag(0x0c, s.as_bytes())
}

fn der_bit_string(bytes: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(bytes.len() + 1);
    body.push(0x00);
    body.extend_from_slice(bytes);
    der_tag(0x03, &body)
}

fn encode_pem(label: &str, der: &[u8]) -> String {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(der);
    let mut pem = format!("-----BEGIN {label}-----\n");
    for line in b64.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(line).unwrap_or_default());
        pem.push('\n');
    }
    pem.push_str(&format!("-----END {label}-----\n"));
    pem
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    enum MockReply {
        Model(&'static str),
        Burst(Arc<tokio::sync::Barrier>),
        Stall {
            headers: tokio::sync::oneshot::Sender<()>,
            closed: tokio::sync::oneshot::Sender<()>,
        },
    }

    async fn spawn_mock_upstream(
        host: &str,
        replies: Vec<MockReply>,
    ) -> (
        SocketAddr,
        CertificateDer<'static>,
        tokio::task::JoinHandle<()>,
    ) {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let issuer = GuardIssuer::new().unwrap();
        let acceptor = issuer.issue(&[host.to_owned()]).unwrap().acceptor;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let served_models = Arc::new(Mutex::new(std::collections::VecDeque::from(replies)));
        let task = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acc = acceptor.clone();
                let queue = Arc::clone(&served_models);
                tokio::spawn(async move {
                    let Ok(mut tls) = acc.accept(tcp).await else {
                        return;
                    };
                    let Ok(Some(_req)) = read_http_request(&mut tls).await else {
                        return;
                    };
                    let reply = queue
                        .lock()
                        .unwrap()
                        .pop_front()
                        .expect("unexpected request");
                    let model = match reply {
                        MockReply::Model(model) => model,
                        MockReply::Burst(barrier) => {
                            tokio::time::timeout(Duration::from_secs(10), barrier.wait())
                                .await
                                .unwrap();
                            "gemini-4-neon"
                        }
                        MockReply::Stall { headers, closed } => {
                            tls.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: ",
                            )
                            .await
                            .unwrap();
                            tls.flush().await.unwrap();
                            headers.send(()).unwrap();
                            assert!(!matches!(tls.read(&mut [0; 1]).await, Ok(1..)));
                            closed.send(()).unwrap();
                            return;
                        }
                    };
                    let frame = format!(
                        "data: {{\"response\":{{\"modelVersion\":\"{model}\",\"candidates\":[{{\"content\":{{\"parts\":[{{\"text\":\"OK\"}}]}}}}]}}}}\r\n\r\n"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{frame}\r\n0\r\n\r\n",
                        frame.len()
                    );
                    let _ = tls.write_all(resp.as_bytes()).await;
                    let _ = tls.shutdown().await;
                });
            }
        });
        (addr, issuer.cert, task)
    }

    async fn open_proxy_tls(
        proxy_addr: SocketAddr,
        guard_cert: CertificateDer<'static>,
        host: &str,
    ) -> tokio_rustls::client::TlsStream<TcpStream> {
        let mut roots = RootCertStore::empty();
        roots.add(guard_cert).unwrap();
        let client_cfg = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(client_cfg));

        let mut tcp = TcpStream::connect(proxy_addr).await.unwrap();
        tcp.write_all(
            format!("CONNECT {host}:443 HTTP/1.1\r\nHost: {host}:443\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();
        let connect_resp = read_until_double_crlf(&mut tcp, 4096).await.unwrap();
        assert!(String::from_utf8_lossy(&connect_resp).starts_with("HTTP/1.1 200"));

        connector
            .connect(ServerName::try_from(host.to_owned()).unwrap(), tcp)
            .await
            .unwrap()
    }

    async fn send_via_proxy(
        proxy_addr: SocketAddr,
        guard_cert: CertificateDer<'static>,
        host: &str,
        requested_model: &str,
    ) -> (u16, String) {
        let mut tls = open_proxy_tls(proxy_addr, guard_cert, host).await;
        let body = json!({"model": requested_model, "request": {"contents": []}}).to_string();
        let req = format!(
            "POST /v1internal:streamGenerateContent?alt=sse HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        tls.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        tls.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let status = text
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        (status, text)
    }

    fn decode_pem_cert(pem: &str) -> CertificateDer<'static> {
        use base64::Engine;
        let b64: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
        CertificateDer::from(
            base64::engine::general_purpose::STANDARD
                .decode(b64)
                .unwrap(),
        )
    }

    #[tokio::test]
    async fn guard_renews_leaf_without_interrupting_an_established_connection() {
        let host = INSPECTED_GEMINI_HOSTS[0];
        let (addr, cert, server) = spawn_mock_upstream(
            host,
            vec![
                MockReply::Model("gemini-4-neon"),
                MockReply::Model("gemini-4-neon"),
            ],
        )
        .await;
        let mut roots = RootCertStore::empty();
        roots.add(cert).unwrap();
        let guard = start_guard(GuardConfig {
            upstream_override: Some(addr),
            upstream_roots: Some(Arc::new(roots)),
            ..GuardConfig::default()
        })
        .await
        .unwrap();
        let ca = decode_pem_cert(&guard.cert_pem);
        // Cross the refresh point during an established connection, without
        // advancing that connection past its own 30 second setup timeout.
        tokio::time::pause();
        tokio::time::advance(RENEW_AFTER - Duration::from_secs(15)).await;
        tokio::time::resume();
        let old = open_proxy_tls(guard.addr, ca.clone(), host).await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(16)).await;
        tokio::time::resume();
        let new = open_proxy_tls(guard.addr, ca, host).await;
        let old_chain = old.get_ref().1.peer_certificates().unwrap();
        let new_chain = new.get_ref().1.peer_certificates().unwrap();
        assert_ne!(old_chain[0], new_chain[0]);
        assert_eq!(old_chain[1], new_chain[1]);
        for mut connection in [old, new] {
            connection
                .write_all(&generation_request(host, 0))
                .await
                .unwrap();
            let mut raw = Vec::new();
            connection.read_to_end(&mut raw).await.unwrap();
            assert!(raw.starts_with(b"HTTP/1.1 200 OK"));
        }
        let path = guard.ca_bundle_path.clone();
        guard.shutdown().await;
        assert!(!path.exists());
        server.abort();
    }

    fn generation_request(host: &str, padding: usize) -> Vec<u8> {
        let body =
            json!({"model":"gemini-4-neon-high", "request":{"contents": ["x".repeat(padding)]}})
                .to_string();
        format!("POST /v1internal:generateContent HTTP/1.1\r\nHost: {host}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).into_bytes()
    }

    #[tokio::test]
    async fn guard_pre_forward_failures_have_no_http_or_model_verdict() {
        let host = INSPECTED_GEMINI_HOSTS[0];
        // Reserve a port without listening. Then use that same endpoint to
        // reject a ClientHello and to time out a TLS handshake.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let guard = start_guard(GuardConfig {
            upstream_override: Some(socket.local_addr().unwrap()),
            ..GuardConfig::default()
        })
        .await
        .unwrap();
        let request = || {
            let ca = decode_pem_cert(&guard.cert_pem);
            let addr = guard.addr;
            tokio::spawn(async move {
                let mut tls = open_proxy_tls(addr, ca, host).await;
                tls.write_all(&generation_request(host, 0)).await.unwrap();
                let mut raw = Vec::new();
                if let Err(err) = tls.read_to_end(&mut raw).await {
                    assert!(matches!(
                        err.kind(),
                        std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
                    ));
                }
                assert!(
                    raw.is_empty(),
                    "pre-forward failure emitted an HTTP verdict: {raw:?}"
                );
            })
        };
        let limit = Duration::from_secs(10);
        tokio::time::timeout(limit, request())
            .await
            .unwrap()
            .unwrap();
        let listener = socket.listen(2).unwrap();
        for stall in [false, true] {
            let pending = request();
            let (mut tcp, _) = tokio::time::timeout(limit, listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut hello = [0; 1];
            tokio::time::timeout(limit, tcp.read_exact(&mut hello))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(hello, [22]);
            if stall {
                tokio::time::pause();
                tokio::time::advance(SETUP_TIMEOUT + Duration::from_secs(1)).await;
                tokio::time::resume();
            } else {
                tcp.write_all(b"not TLS").await.unwrap();
            }
            tokio::time::timeout(limit, pending).await.unwrap().unwrap();
        }
        guard.shutdown().await;
    }

    #[tokio::test]
    async fn guard_upstream_lost_after_request_prefix_is_terminal() {
        let host = INSPECTED_GEMINI_HOSTS[0];
        let _ = rustls::crypto::ring::default_provider().install_default();
        let issuer = GuardIssuer::new().unwrap();
        let acceptor = issuer.issue(&[host.to_owned()]).unwrap().acceptor;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(issuer.cert).unwrap();
        let guard = start_guard(GuardConfig {
            upstream_override: Some(listener.local_addr().unwrap()),
            upstream_roots: Some(Arc::new(roots)),
            ..GuardConfig::default()
        })
        .await
        .unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut upstream = acceptor.accept(tcp).await.unwrap();
            let mut prefix = [0; 5];
            upstream.read_exact(&mut prefix).await.unwrap();
            assert_eq!(&prefix, b"POST ");
            // Drop the connection without consuming the rest of the body.
        });
        let mut tls = open_proxy_tls(guard.addr, decode_pem_cert(&guard.cert_pem), host).await;
        tls.write_all(&generation_request(host, 1024 * 1024))
            .await
            .unwrap();
        let mut raw = String::new();
        tokio::time::timeout(Duration::from_secs(10), tls.read_to_string(&mut raw))
            .await
            .unwrap()
            .unwrap();
        server.await.unwrap();
        assert!(raw.starts_with("HTTP/1.1 400"));
        assert!(raw.contains("Model response unverified: unverified(upstream_error)"));
        guard.shutdown().await;
    }

    #[tokio::test]
    async fn guard_bounds_stalled_verification_and_cancels_abandoned_upstream() {
        let host = "daily-cloudcode-pa.googleapis.com";
        let (sent, headers) = tokio::sync::oneshot::channel();
        let (closed, disconnected) = tokio::sync::oneshot::channel();
        let (sent_again, headers_again) = tokio::sync::oneshot::channel();
        let (closed_again, disconnected_again) = tokio::sync::oneshot::channel();
        let replies = vec![
            MockReply::Stall {
                headers: sent,
                closed,
            },
            MockReply::Model("gemini-4-neon"),
            MockReply::Stall {
                headers: sent_again,
                closed: closed_again,
            },
        ];
        let (addr, cert, server) = spawn_mock_upstream(host, replies).await;
        let mut roots = RootCertStore::empty();
        roots.add(cert).unwrap();
        let guard = start_guard(GuardConfig {
            upstream_override: Some(addr),
            upstream_roots: Some(Arc::new(roots)),
            ..GuardConfig::default()
        })
        .await
        .unwrap();
        let request = || {
            send_via_proxy(
                guard.addr,
                decode_pem_cert(&guard.cert_pem),
                host,
                "gemini-4-neon-high",
            )
        };
        let limit = Duration::from_secs(10);
        let pending = tokio::spawn(request());
        tokio::time::timeout(limit, headers).await.unwrap().unwrap();
        let (status, _) = tokio::time::timeout(limit, request()).await.unwrap();
        assert_eq!(status, 200);
        assert!(!pending.is_finished());
        tokio::time::pause();
        tokio::time::advance(VERDICT_TIMEOUT).await;
        tokio::time::resume();
        let (status, body) = tokio::time::timeout(limit, pending).await.unwrap().unwrap();
        assert_eq!(status, 400);
        assert!(body.contains("Model response unverified: unverified(verification_timeout)"));
        assert!(!body.contains("data: "));
        tokio::time::timeout(limit, disconnected)
            .await
            .unwrap()
            .unwrap();

        let abandoned = tokio::spawn(request());
        tokio::time::timeout(limit, headers_again)
            .await
            .unwrap()
            .unwrap();
        abandoned.abort();
        assert!(abandoned.await.unwrap_err().is_cancelled());
        tokio::time::timeout(limit, disconnected_again)
            .await
            .unwrap()
            .unwrap();
        guard.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn guard_rejects_silent_flash_lite_downgrade_and_preserves_parallel_swarm() {
        let host = "daily-cloudcode-pa.googleapis.com";
        let barrier = Arc::new(tokio::sync::Barrier::new(8));
        let mut replies = vec![
            MockReply::Model("gemini-4-neon"),
            MockReply::Model("3.1-flash-lite-05-2026"),
            MockReply::Model("3.1-flash-lite-05-2026"),
            MockReply::Model("3.1-flash-lite-05-2026"),
        ];
        replies.extend((0..8).map(|_| MockReply::Burst(Arc::clone(&barrier))));
        let (upstream_addr, upstream_cert, upstream_task) =
            spawn_mock_upstream(host, replies).await;
        let mut upstream_roots = RootCertStore::empty();
        upstream_roots.add(upstream_cert).unwrap();

        let guard = start_guard(GuardConfig {
            retry_budget: 2,
            window: Duration::from_secs(60),
            inspected_hosts: vec![host.to_owned()],
            upstream_override: Some(upstream_addr),
            upstream_roots: Some(Arc::new(upstream_roots)),
        })
        .await
        .unwrap();
        let guard_cert = decode_pem_cert(&guard.cert_pem);

        let (s1, b1) =
            send_via_proxy(guard.addr, guard_cert.clone(), host, "gemini-4-neon-high").await;
        assert_eq!(s1, 200);
        assert!(b1.contains("gemini-4-neon"));

        for attempt in 1..=2 {
            let (s, b) =
                send_via_proxy(guard.addr, guard_cert.clone(), host, "gemini-4-neon-high").await;
            assert_eq!(s, 503);
            assert!(
                b.contains(&format!(
                    "Transient silent model downgrade rejected (attempt {attempt}): requested gemini-4-neon-high, upstream served 3.1-flash-lite-05-2026"
                )),
                "unexpected 503 body: {b}"
            );
            assert!(!b.contains("\"text\":\"OK\""));
        }

        let (s4, b4) =
            send_via_proxy(guard.addr, guard_cert.clone(), host, "gemini-4-neon-high").await;
        assert_eq!(s4, 400);
        assert!(b4.contains("Silent model downgrade rejected: requested gemini-4-neon-high, upstream served 3.1-flash-lite-05-2026"));

        // Parallel burst of 8 matching requests runs unthrottled.
        let done = Arc::new(AtomicUsize::new(0));
        let mut joins = Vec::new();
        for _ in 0..8 {
            let addr = guard.addr;
            let cert = guard_cert.clone();
            let done_c = Arc::clone(&done);
            joins.push(tokio::spawn(async move {
                let (s, _) = send_via_proxy(addr, cert, host, "gemini-4-neon-high").await;
                assert_eq!(s, 200);
                done_c.fetch_add(1, Ordering::SeqCst);
            }));
        }
        for j in joins {
            j.await.unwrap();
        }
        assert_eq!(done.load(Ordering::SeqCst), 8);

        guard.shutdown().await;
        upstream_task.abort();
    }

    #[test]
    fn model_version_matching_alias_placeholder_and_unrelated_family_controls() {
        // Matching aliases / suffixes / dates.
        assert!(model_version_matches(
            "models/gemini-4-neon-high:nitro[1m]",
            "gemini-4-neon-2026-05-01"
        ));
        assert!(model_version_matches("gemini-4-neon-high", "gemini-4-neon"));
        // Empty or malformed requested/served must fail closed.
        assert!(!model_version_matches("", "gemini-4-neon"));
        assert!(!model_version_matches("gemini-", "gemini-4-neon"));
        assert!(!model_version_matches("models/gemini-", "gemini-4-neon"));
        assert!(!model_version_matches("gemini-4-neon", ""));
        assert!(!model_version_matches(
            "MODEL_PLACEHOLDER_",
            "gemini-4-neon"
        ));
        // Placeholder controls: accept Gemini non-flash-lite, reject flash-lite and unrelated families.
        assert!(model_version_matches(
            "MODEL_PLACEHOLDER_M37",
            "gemini-4-neon"
        ));
        assert!(model_version_matches(
            "MODEL_PLACEHOLDER_M37",
            "4-neon-05-2026"
        ));
        assert!(!model_version_matches(
            "MODEL_PLACEHOLDER_M37",
            "3.1-flash-lite-05-2026"
        ));
        assert!(!model_version_matches(
            "MODEL_PLACEHOLDER_M37",
            "gemini-3.1-flash-lite"
        ));
        assert!(!model_version_matches(
            "MODEL_PLACEHOLDER_M37",
            "claude-opus-4-6"
        ));
        assert!(!model_version_matches("MODEL_PLACEHOLDER_M37", "gpt-5"));
        // Unrelated family and tier downgrades must never match.
        assert!(!model_version_matches(
            "gemini-4-neon-high",
            "gemini-3.1-pro"
        ));
        assert!(!model_version_matches(
            "gemini-4-neon-high",
            "claude-opus-4-6"
        ));
        assert!(!model_version_matches(
            "gemini-4-neon",
            "gemini-4-neon-lite"
        ));
        assert!(!model_version_matches(
            "gemini-2.5-flash",
            "gemini-2.5-flash-lite"
        ));
    }

    async fn send_raw_via_proxy(
        proxy_addr: SocketAddr,
        guard_cert: CertificateDer<'static>,
        host: &str,
        path: &str,
        body: &[u8],
    ) -> (u16, String) {
        let mut roots = RootCertStore::empty();
        roots.add(guard_cert).unwrap();
        let client_cfg = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(client_cfg));

        let mut tcp = TcpStream::connect(proxy_addr).await.unwrap();
        tcp.write_all(
            format!("CONNECT {host}:443 HTTP/1.1\r\nHost: {host}:443\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();
        let connect_resp = read_until_double_crlf(&mut tcp, 4096).await.unwrap();
        assert!(String::from_utf8_lossy(&connect_resp).starts_with("HTTP/1.1 200"));

        let mut tls = connector
            .connect(ServerName::try_from(host.to_owned()).unwrap(), tcp)
            .await
            .unwrap();
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        tls.write_all(head.as_bytes()).await.unwrap();
        tls.write_all(body).await.unwrap();
        let mut raw = Vec::new();
        tls.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let status = text
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        (status, text)
    }

    #[tokio::test]
    async fn guard_rejects_unverified_generations_absent_malformed_and_sniff_limit_with_trailing_mismatch(
    ) {
        let host = "daily-cloudcode-pa.googleapis.com";
        let _ = rustls::crypto::ring::default_provider().install_default();
        let issuer = GuardIssuer::new().unwrap();
        let acceptor = issuer.issue(&[host.to_owned()]).unwrap().acceptor;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = listener.local_addr().unwrap();

        let padded_trailing_mismatch = {
            let mut body = Vec::with_capacity(MAX_SNIFF_BYTES + 16 * 1024);
            let pad_line =
                b": keepalive-padding-0123456789abcdef0123456789abcdef0123456789abcdef\r\n";
            while body.len() <= MAX_SNIFF_BYTES + 8 * 1024 {
                body.extend_from_slice(pad_line);
            }
            body.extend_from_slice(
                b"data: {\"response\":{\"modelVersion\":\"3.1-flash-lite-05-2026\",\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"TRAILING_DOWNGRADED_TEXT\"}]}}]}}\r\n\r\n",
            );
            let mut resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            resp.extend_from_slice(&body);
            resp
        };

        let missing_mv_body = b"data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"SECRET_UNVERIFIED_OUTPUT\"}]}}]}}\r\n\r\n";
        let missing_mv_resp = [
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                missing_mv_body.len()
            )
            .into_bytes(),
            missing_mv_body.to_vec(),
        ]
        .concat();

        let malformed_body = b"data: {not-valid-json SECRET_MALFORMED_OUTPUT\r\n\r\n";
        let malformed_resp = [
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                malformed_body.len()
            )
            .into_bytes(),
            malformed_body.to_vec(),
        ]
        .concat();

        let matching_json_body = br#"{"modelVersion":"gemini-4-neon","candidates":[{"content":{"parts":[{"text":"VERIFIED_JSON_OK"}]}}]}"#;
        let matching_json_resp = [
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                matching_json_body.len()
            )
            .into_bytes(),
            matching_json_body.to_vec(),
        ]
        .concat();

        let non_gen_body = br#"{"cloudaicompanionProject":"ok"}"#;
        let non_gen_resp = [
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                non_gen_body.len()
            )
            .into_bytes(),
            non_gen_body.to_vec(),
        ]
        .concat();

        let upstream_hits = Arc::new(AtomicUsize::new(0));
        let upstream_hits_c = Arc::clone(&upstream_hits);
        let responses = Arc::new(Mutex::new(vec![
            missing_mv_resp,
            malformed_resp,
            padded_trailing_mismatch,
            matching_json_resp,
            non_gen_resp,
        ]));
        let upstream_task = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acc = acceptor.clone();
                let queue = Arc::clone(&responses);
                let hits = Arc::clone(&upstream_hits_c);
                tokio::spawn(async move {
                    let Ok(mut tls) = acc.accept(tcp).await else {
                        return;
                    };
                    let Ok(Some(_req)) = read_http_request(&mut tls).await else {
                        return;
                    };
                    hits.fetch_add(1, Ordering::SeqCst);
                    let raw = queue.lock().unwrap().remove(0);
                    let _ = tls.write_all(&raw).await;
                    let _ = tls.shutdown().await;
                });
            }
        });

        let mut upstream_roots = RootCertStore::empty();
        upstream_roots.add(issuer.cert).unwrap();
        let guard = start_guard(GuardConfig {
            retry_budget: 2,
            window: Duration::from_secs(60),
            inspected_hosts: vec![host.to_owned()],
            upstream_override: Some(upstream_addr),
            upstream_roots: Some(Arc::new(upstream_roots)),
        })
        .await
        .unwrap();
        let guard_cert = decode_pem_cert(&guard.cert_pem);

        // 1. Absent requested model -> blocked before upstream (0 upstream hits).
        let (s, b) = send_raw_via_proxy(
            guard.addr,
            guard_cert.clone(),
            host,
            "/v1internal:streamGenerateContent?alt=sse",
            br#"{"request":{"contents":[]}}"#,
        )
        .await;
        assert_eq!(s, 400, "absent request model must fail closed: {b}");
        assert!(
            b.contains("Model request unverified: unverified(missing_request_model)"),
            "{b}"
        );
        assert!(!b.contains("downgrade rejected"));
        assert_eq!(upstream_hits.load(Ordering::SeqCst), 0);

        // 2. Malformed generation request body -> blocked before upstream (0 upstream hits).
        let (s, b) = send_raw_via_proxy(
            guard.addr,
            guard_cert.clone(),
            host,
            "/v1internal:streamGenerateContent?alt=sse",
            b"{not-json",
        )
        .await;
        assert_eq!(s, 400, "malformed request must fail closed: {b}");
        assert_eq!(upstream_hits.load(Ordering::SeqCst), 0);

        // 3. 200 OK response missing modelVersion -> fail closed, zero unverified body released.
        let (s, b) =
            send_via_proxy(guard.addr, guard_cert.clone(), host, "gemini-4-neon-high").await;
        assert_eq!(s, 400, "absent modelVersion must fail closed: {b}");
        assert!(
            b.contains("Model response unverified: unverified(missing_model_version)"),
            "{b}"
        );
        assert!(!b.contains("downgrade rejected"));
        assert!(!b.contains("SECRET_UNVERIFIED_OUTPUT"), "{b}");

        // 4. 200 OK response with malformed SSE JSON -> fail closed, zero unverified body released.
        let (s, b) =
            send_via_proxy(guard.addr, guard_cert.clone(), host, "gemini-4-neon-high").await;
        assert_eq!(s, 400, "malformed response must fail closed: {b}");
        assert!(b.contains("unverified(malformed_response)"), "{b}");
        assert!(!b.contains("SECRET_MALFORMED_OUTPUT"), "{b}");

        // 5. >MAX_SNIFF_BYTES padding followed by trailing flash-lite mismatch -> fail closed, zero bytes released.
        let (s, b) =
            send_via_proxy(guard.addr, guard_cert.clone(), host, "gemini-4-neon-high").await;
        assert_eq!(s, 400, "sniff limit exceeded must fail closed: {b}");
        assert!(b.contains("unverified(sniff_limit_exceeded)"), "{b}");
        assert!(!b.contains("keepalive-padding"), "{b}");
        assert!(!b.contains("TRAILING_DOWNGRADED_TEXT"), "{b}");

        // 6. Matching control: non-streaming :generateContent with path model -> 200 OK verified body.
        let (s, b) = send_raw_via_proxy(
            guard.addr,
            guard_cert.clone(),
            host,
            "/v1beta/models/gemini-4-neon-high:generateContent",
            br#"{"contents":[]}"#,
        )
        .await;
        assert_eq!(s, 200, "matching generateContent control must pass: {b}");
        assert!(b.contains("VERIFIED_JSON_OK"), "{b}");

        // 7. Non-generation endpoint passes through cleanly.
        let (s, b) = send_raw_via_proxy(
            guard.addr,
            guard_cert.clone(),
            host,
            "/v1internal:loadCodeAssist",
            br#"{}"#,
        )
        .await;
        assert_eq!(s, 200, "non-generation endpoint must pass through: {b}");
        assert!(b.contains("cloudaicompanionProject"), "{b}");

        guard.shutdown().await;
        upstream_task.abort();
    }

    #[tokio::test]
    async fn guard_rejects_contradictory_path_body_and_conflicting_buffered_models() {
        let host = "daily-cloudcode-pa.googleapis.com";
        let _ = rustls::crypto::ring::default_provider().install_default();
        let issuer = GuardIssuer::new().unwrap();
        let acceptor = issuer.issue(&[host.to_owned()]).unwrap().acceptor;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = listener.local_addr().unwrap();

        let make_resp = |content_type: &str, body: &[u8]| -> Vec<u8> {
            [
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .into_bytes(),
                body.to_vec(),
            ]
            .concat()
        };

        let matching_alias_resp = make_resp(
            "application/json",
            br#"{"modelVersion":"gemini-4-neon","candidates":[{"content":{"parts":[{"text":"ALIAS_OK"}]}}]}"#,
        );
        let conflicting_sse_resp = make_resp(
            "text/event-stream",
            b"data: {\"response\":{\"modelVersion\":\"gemini-4-neon\",\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"FRAME1_SECRET\"}]}}]}}\r\n\r\ndata: {\"response\":{\"modelVersion\":\"3.1-flash-lite-05-2026\",\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"FRAME2_DOWNGRADED\"}]}}]}}\r\n\r\n",
        );
        let conflicting_array_resp = make_resp(
            "application/json",
            br#"[{"modelVersion":"gemini-4-neon","candidates":[{"content":{"parts":[{"text":"ARR_SECRET"}]}}]},{"modelVersion":"gemini-3.1-pro"}]"#,
        );
        let conflicting_fields_resp = make_resp(
            "application/json",
            br#"{"modelVersion":"gemini-4-neon","response":{"modelVersion":"3.1-flash-lite-05-2026","candidates":[{"content":{"parts":[{"text":"FIELD_SECRET"}]}}]}}"#,
        );

        let upstream_hits = Arc::new(AtomicUsize::new(0));
        let upstream_hits_c = Arc::clone(&upstream_hits);
        let responses = Arc::new(Mutex::new(vec![
            matching_alias_resp,
            conflicting_sse_resp,
            conflicting_array_resp,
            conflicting_fields_resp,
        ]));
        let upstream_task = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acc = acceptor.clone();
                let queue = Arc::clone(&responses);
                let hits = Arc::clone(&upstream_hits_c);
                tokio::spawn(async move {
                    let Ok(mut tls) = acc.accept(tcp).await else {
                        return;
                    };
                    let Ok(Some(_req)) = read_http_request(&mut tls).await else {
                        return;
                    };
                    hits.fetch_add(1, Ordering::SeqCst);
                    let raw = queue.lock().unwrap().remove(0);
                    let _ = tls.write_all(&raw).await;
                    let _ = tls.shutdown().await;
                });
            }
        });

        let mut upstream_roots = RootCertStore::empty();
        upstream_roots.add(issuer.cert).unwrap();
        let guard = start_guard(GuardConfig {
            retry_budget: 2,
            window: Duration::from_secs(60),
            inspected_hosts: vec![host.to_owned()],
            upstream_override: Some(upstream_addr),
            upstream_roots: Some(Arc::new(upstream_roots)),
        })
        .await
        .unwrap();
        let guard_cert = decode_pem_cert(&guard.cert_pem);

        // 1. Contradictory path vs body model -> blocked before upstream (0 hits).
        let (s, b) = send_raw_via_proxy(
            guard.addr,
            guard_cert.clone(),
            host,
            "/v1beta/models/gemini-4-neon-high:generateContent",
            br#"{"model":"3.1-flash-lite-05-2026","contents":[]}"#,
        )
        .await;
        assert_eq!(s, 400, "contradictory path/body must fail closed: {b}");
        assert!(b.contains("contradictory_request_model"), "{b}");
        assert_eq!(upstream_hits.load(Ordering::SeqCst), 0);

        // 2. Agreeing path + body aliases pass cleanly.
        let (s, b) = send_raw_via_proxy(
            guard.addr,
            guard_cert.clone(),
            host,
            "/v1beta/models/gemini-4-neon-high:generateContent",
            br#"{"model":"gemini-4-neon","contents":[]}"#,
        )
        .await;
        assert_eq!(s, 200, "agreeing path/body aliases must pass: {b}");
        assert!(b.contains("ALIAS_OK"), "{b}");

        // 3. Conflicting SSE frames in one buffered response -> rejected, zero bytes released.
        let (s, b) =
            send_via_proxy(guard.addr, guard_cert.clone(), host, "gemini-4-neon-high").await;
        assert_eq!(s, 503, "conflicting buffered SSE must reject: {b}");
        assert!(!b.contains("FRAME1_SECRET"), "{b}");
        assert!(!b.contains("FRAME2_DOWNGRADED"), "{b}");

        // 4. Conflicting JSON array models (even for placeholder where both are Gemini) -> 400 fail closed.
        let (s, b) = send_via_proxy(
            guard.addr,
            guard_cert.clone(),
            host,
            "MODEL_PLACEHOLDER_M37",
        )
        .await;
        assert_eq!(s, 400, "conflicting buffered array must fail closed: {b}");
        assert!(b.contains("conflicting_served_models"), "{b}");
        assert!(!b.contains("ARR_SECRET"), "{b}");

        // 5. Conflicting top-level vs nested modelVersion in one JSON object -> rejected, zero bytes released.
        let (s, b) =
            send_via_proxy(guard.addr, guard_cert.clone(), host, "gemini-4-neon-high").await;
        assert_eq!(s, 503, "conflicting JSON fields must reject: {b}");
        assert!(!b.contains("FIELD_SECRET"), "{b}");

        guard.shutdown().await;
        upstream_task.abort();
    }

    #[tokio::test]
    async fn guard_interleaved_overlapping_and_unrelated_successes_do_not_reset_bounded_retry() {
        let host = "daily-cloudcode-pa.googleapis.com";
        let _ = rustls::crypto::ring::default_provider().install_default();
        let issuer = GuardIssuer::new().unwrap();
        let acceptor = issuer.issue(&[host.to_owned()]).unwrap().acceptor;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = listener.local_addr().unwrap();

        let (overlap_a_entered_tx, overlap_a_entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (overlap_a_release_tx, overlap_a_release_rx) = tokio::sync::oneshot::channel::<()>();
        let (overlap_c_entered_tx, overlap_c_entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (overlap_c_release_tx, overlap_c_release_rx) = tokio::sync::oneshot::channel::<()>();

        enum Action {
            Delayed {
                model: &'static str,
                entered: Option<tokio::sync::oneshot::Sender<()>>,
                release: tokio::sync::oneshot::Receiver<()>,
            },
            Immediate(&'static str),
        }

        let actions = Arc::new(Mutex::new(std::collections::VecDeque::from([
            // 1. Overlapping Req A (same model, starts first, finishes AFTER B1 mismatches)
            Action::Delayed {
                model: "gemini-4-neon",
                entered: Some(overlap_a_entered_tx),
                release: overlap_a_release_rx,
            },
            // 2. Req B1: mismatch #1 -> 503 attempt 1
            Action::Immediate("3.1-flash-lite-05-2026"),
            // 3. Req U: unrelated model match -> 200
            Action::Immediate("gemini-3.1-pro"),
            // 4. Req B2: mismatch #2 -> 503 attempt 2 (NOT reset by A or U!)
            Action::Immediate("3.1-flash-lite-05-2026"),
            // 5. Overlapping Req C (same model, starts before B3 mismatches)
            Action::Delayed {
                model: "gemini-4-neon",
                entered: Some(overlap_c_entered_tx),
                release: overlap_c_release_rx,
            },
            // 6. Req B3: mismatch #3 -> terminal 400 (NOT reset!)
            Action::Immediate("3.1-flash-lite-05-2026"),
            // 7. Fresh post-failure Req D: match -> 200 (genuinely resets streak)
            Action::Immediate("gemini-4-neon"),
            // 8. Subsequent fresh mismatch -> 503 attempt 1 again
            Action::Immediate("3.1-flash-lite-05-2026"),
        ])));

        let upstream_task = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acc = acceptor.clone();
                let queue = Arc::clone(&actions);
                tokio::spawn(async move {
                    let Ok(mut tls) = acc.accept(tcp).await else {
                        return;
                    };
                    let Ok(Some(_req)) = read_http_request(&mut tls).await else {
                        return;
                    };
                    let action = queue.lock().unwrap().pop_front().unwrap();
                    let model = match action {
                        Action::Delayed {
                            model,
                            mut entered,
                            release,
                        } => {
                            if let Some(tx) = entered.take() {
                                let _ = tx.send(());
                            }
                            let _ = release.await;
                            model
                        }
                        Action::Immediate(model) => model,
                    };
                    let frame = format!(
                        "data: {{\"response\":{{\"modelVersion\":\"{model}\",\"candidates\":[{{\"content\":{{\"parts\":[{{\"text\":\"OK\"}}]}}}}]}}}}\r\n\r\n"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{frame}",
                        frame.len()
                    );
                    let _ = tls.write_all(resp.as_bytes()).await;
                    let _ = tls.shutdown().await;
                });
            }
        });

        let mut upstream_roots = RootCertStore::empty();
        upstream_roots.add(issuer.cert).unwrap();
        let guard = start_guard(GuardConfig {
            retry_budget: 2,
            window: Duration::from_secs(60),
            inspected_hosts: vec![host.to_owned()],
            upstream_override: Some(upstream_addr),
            upstream_roots: Some(Arc::new(upstream_roots)),
        })
        .await
        .unwrap();
        let guard_cert = decode_pem_cert(&guard.cert_pem);

        // Start overlapping Req A and wait until it has entered upstream.
        let req_a = tokio::spawn(send_via_proxy(
            guard.addr,
            guard_cert.clone(),
            host,
            "gemini-4-neon-high",
        ));
        overlap_a_entered_rx.await.unwrap();

        // Req B1 mismatches while Req A is in flight -> 503 attempt 1.
        let (s_b1, b_b1) =
            send_via_proxy(guard.addr, guard_cert.clone(), host, "gemini-4-neon-high").await;
        assert_eq!(s_b1, 503);
        assert!(b_b1.contains("(attempt 1)"), "{b_b1}");

        // Now let overlapping Req A finish with a match -> must NOT reset B's retry sequence.
        let _ = overlap_a_release_tx.send(());
        let (s_a, _) = req_a.await.unwrap();
        assert_eq!(s_a, 200);

        // Unrelated model success must NOT reset gemini-4-neon's retry sequence.
        let (s_u, _) = send_via_proxy(guard.addr, guard_cert.clone(), host, "gemini-3.1-pro").await;
        assert_eq!(s_u, 200);

        // Req B2 mismatches -> MUST advance to 503 attempt 2.
        let (s_b2, b_b2) =
            send_via_proxy(guard.addr, guard_cert.clone(), host, "gemini-4-neon-high").await;
        assert_eq!(s_b2, 503);
        assert!(b_b2.contains("(attempt 2)"), "{b_b2}");

        // Start overlapping Req C before B3 mismatches.
        let req_c = tokio::spawn(send_via_proxy(
            guard.addr,
            guard_cert.clone(),
            host,
            "gemini-4-neon-high",
        ));
        overlap_c_entered_rx.await.unwrap();

        // Req B3 mismatches -> MUST hit terminal 400.
        let (s_b3, b_b3) =
            send_via_proxy(guard.addr, guard_cert.clone(), host, "gemini-4-neon-high").await;
        assert_eq!(
            s_b3, 400,
            "bounded retry budget must terminate at 400: {b_b3}"
        );
        assert!(
            b_b3.contains("Silent model downgrade rejected: requested gemini-4-neon-high"),
            "{b_b3}"
        );

        // Overlapping Req C finishes with 200 (started before B3 failed, so does not reset streak).
        let _ = overlap_c_release_tx.send(());
        let (s_c, _) = req_c.await.unwrap();
        assert_eq!(s_c, 200);

        // Fresh post-failure Req D succeeds -> genuinely resets streak.
        let (s_d, _) =
            send_via_proxy(guard.addr, guard_cert.clone(), host, "gemini-4-neon-high").await;
        assert_eq!(s_d, 200);

        // Next mismatch starts fresh at 503 attempt 1.
        let (s_fresh, b_fresh) =
            send_via_proxy(guard.addr, guard_cert.clone(), host, "gemini-4-neon-high").await;
        assert_eq!(s_fresh, 503);
        assert!(b_fresh.contains("(attempt 1)"), "{b_fresh}");

        guard.shutdown().await;
        upstream_task.abort();
    }
}
