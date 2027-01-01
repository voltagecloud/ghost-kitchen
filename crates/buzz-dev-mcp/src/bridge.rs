//! Tool bridge: runs tools in a separate container from the model provider.
//!
//! In a hosted Sandbox the provider container (harness, adapter, model login)
//! and the tools container (shell, file tools, MCP servers) share only the
//! workspace volume and a socket directory. This module is the socket between
//! them.
//!
//! * **Server** (`buzz-tools-bridge`, runs in the tools container as the tools
//!   UID): accepts a connection, reads one JSON header line, then starts the
//!   requested child with an environment built here from an allow-list. The
//!   child is either the stdio MCP server (`mcp`) or a shell (`exec`).
//! * **Connector** (`buzz-dev-mcp` with `BUZZ_TOOLS_SOCKET` set, runs in the
//!   provider container): the MCP command the harness already starts. It
//!   proxies stdio to the socket instead of running tools itself, and filters
//!   the environment it forwards.
//! * **Shell** (`buzz-tools-shell`): a `bash`-compatible shim for adapters that
//!   take a shell path (`CLAUDE_CODE_SHELL`). It runs `argv` in the tools
//!   container and returns the exit status.
//!
//! The environment policy exists on both sides. The connector never sends a
//! model credential; the server refuses one even if a client sends it.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::Semaphore;

const CONNECT_RETRY_BUDGET: Duration = Duration::from_secs(3);

/// Names the bridge socket. Set in the provider container to select connector
/// mode; set in the tools container for the bridge to bind.
pub const SOCKET_ENV: &str = "BUZZ_TOOLS_SOCKET";
/// Comma-separated extra variable names the tools container passes from its own
/// environment. Credential-looking names are still refused.
pub const ENV_ALLOW_VAR: &str = "BUZZ_TOOLS_ENV_ALLOW";

// Only the managed, isolated reporting profile has this mount. It exists
// before either container starts and is independent of socket readiness.
const OBSERVATIONS: &str = "/run/buzz-observations";
const TOOLS_OBSERVATIONS: &str = "/run/buzz-tools-observations";

const MAX_HEADER_BYTES: u64 = 256 * 1024;
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONNECTIONS: usize = 32;
/// Cap on bytes streamed back from one `exec` before the group is killed.
const MAX_EXEC_OUTPUT: usize = 64 * 1024 * 1024;

/// Variables the tools container's own environment may supply to a tool.
const BASE_ENV: &[&str] = &[
    "HOME",
    "PATH",
    "LANG",
    "LANGUAGE",
    "TZ",
    "TERM",
    "PLAYWRIGHT_BROWSERS_PATH",
    "WALKTHROUGH_CACHE",
];
/// Variables a provider-side client may supply. Every one is a non-model value.
const CLIENT_ENV: &[&str] = &[
    "BUZZ_OUTPUT_FORMAT",
    "BUZZ_RELAY_URL",
    "BUZZ_PRIVATE_KEY",
    "BUZZ_AUTH_TAG",
    "BUZZ_ACP_DISPLAY_NAME",
    "BUZZ_PROBE_PATHS",
    "BUZZ_PROBE_SOCKET",
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
];
/// Substrings that mark a name as a model, vault or provider credential.
const CREDENTIAL_MARKERS: &[&str] = &[
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "API_KEY",
    "APIKEY",
    "REFRESH",
    "CREDENTIAL",
    "AUTH_JSON",
    "OPENAI",
    "ANTHROPIC",
    "CODEX",
    "CLAUDE",
    "GEMINI",
    "GROK",
    "XAI",
    "CHATGPT",
    "OP_SERVICE",
    "VIA_",
];

/// True for a variable name that must never reach a tool.
pub fn is_credential_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    CREDENTIAL_MARKERS.iter().any(|m| upper.contains(m)) || upper == "ONEPASSWORD"
}

fn operator_allow(snapshot: &BTreeMap<String, String>) -> Vec<String> {
    snapshot
        .get(ENV_ALLOW_VAR)
        .map(|list| {
            list.split(',')
                .map(|n| n.trim().to_string())
                .filter(|n| !n.is_empty() && !is_credential_name(n))
                .collect()
        })
        .unwrap_or_default()
}

fn base_allowed(name: &str) -> bool {
    BASE_ENV.contains(&name) || name.starts_with("LC_")
}

/// Environment the connector sends: only `CLIENT_ENV` names that are not
/// credentials, plus operator-listed names (`BUZZ_TOOLS_ENV_ALLOW`).
pub fn client_env(local: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let extra = operator_allow(local);
    local
        .iter()
        .filter(|(k, _)| {
            !is_credential_name(k) && (CLIENT_ENV.contains(&k.as_str()) || extra.contains(k))
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// The complete environment of a tool child. Nothing outside the allow-lists
/// is inherited: `server` is the tools container's own environment.
pub fn build_child_env(
    server: &BTreeMap<String, String>,
    client: &BTreeMap<String, String>,
    workspace: &Path,
) -> BTreeMap<String, String> {
    let extra = operator_allow(server);
    let mut env = BTreeMap::new();
    for (k, v) in server {
        if !is_credential_name(k) && (base_allowed(k) || extra.contains(k)) {
            env.insert(k.clone(), v.clone());
        }
    }
    for (k, v) in client {
        if !is_credential_name(k)
            && (CLIENT_ENV.contains(&k.as_str()) || extra.contains(k))
            && !k.contains('=')
            && !k.contains('\0')
            && !v.contains('\0')
        {
            env.insert(k.clone(), v.clone());
        }
    }
    env.entry("PATH".into())
        .or_insert_with(|| "/usr/local/bin:/usr/bin:/bin".into());
    env.entry("HOME".into())
        .or_insert_with(|| workspace.to_string_lossy().into_owned());
    env.insert(
        "BUZZ_WORKSPACE".into(),
        workspace.to_string_lossy().into_owned(),
    );
    env
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Mcp,
    Exec,
}

#[derive(Serialize, Deserialize)]
struct Header {
    v: u32,
    mode: Mode,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    argv: Vec<String>,
}

fn resolve_cwd(workspace: &Path, requested: Option<&str>) -> PathBuf {
    requested
        .and_then(|c| std::fs::canonicalize(c).ok())
        .filter(|c| c.starts_with(workspace))
        .unwrap_or_else(|| workspace.to_path_buf())
}

const TAG_OUT: u8 = 1;
const TAG_ERR: u8 = 2;
const TAG_EXIT: u8 = 3;

async fn write_frame<W: AsyncWriteExt + Unpin>(w: &mut W, tag: u8, data: &[u8]) -> io::Result<()> {
    let mut head = [0u8; 5];
    head[0] = tag;
    head[1..5].copy_from_slice(&(data.len() as u32).to_be_bytes());
    w.write_all(&head).await?;
    if !data.is_empty() {
        w.write_all(data).await?;
    }
    Ok(())
}

/// Bind `socket` and serve until the process ends. `workspace` is the only
/// directory a client may select as a working directory.
pub async fn serve(socket: &Path, workspace: &Path) -> io::Result<()> {
    serve_with(socket, workspace, std::env::vars().collect()).await
}

type ActiveGroups = Arc<Mutex<HashSet<i32>>>;

struct GroupGuard {
    groups: ActiveGroups,
    pgid: i32,
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = self.groups.lock() {
            set.remove(&self.pgid);
        }
    }
}

fn kill_active_groups(groups: &ActiveGroups) {
    let snapshot: Vec<i32> = groups
        .lock()
        .map(|s| s.iter().copied().collect())
        .unwrap_or_default();
    for pgid in snapshot {
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(pgid),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
}

/// [`serve`] with an explicit snapshot of the server environment.
pub async fn serve_with(
    socket: &Path,
    workspace: &Path,
    snapshot: BTreeMap<String, String>,
) -> io::Result<()> {
    serve_with_groups(socket, workspace, snapshot, Arc::default()).await
}

async fn serve_with_groups(
    socket: &Path,
    workspace: &Path,
    snapshot: BTreeMap<String, String>,
    groups: ActiveGroups,
) -> io::Result<()> {
    let workspace = std::fs::canonicalize(workspace)?;
    let _ = std::fs::remove_file(socket);
    // Bind under umask 0o007 so the socket inode is born 0o660 (no pre-chmod
    // world-writable window), then switch to 0o002 so files tools create stay
    // group-writable for the provider UID via the shared pod fsGroup.
    nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o007));
    let bind_res = UnixListener::bind(socket);
    nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o002));
    let listener = bind_res?;
    {
        use std::os::unix::fs::PermissionsExt;
        // Owner and the shared pod group: the provider UID reaches it by group.
        std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o660))?;
    }
    let snapshot = Arc::new(snapshot);
    let limit = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let (stream, _) = listener.accept().await?;
        let Ok(permit) = limit.clone().try_acquire_owned() else {
            drop(stream); // over the bound: refuse rather than queue
            continue;
        };
        let (snapshot, workspace, groups) = (snapshot.clone(), workspace.clone(), groups.clone());
        tokio::spawn(async move {
            if let Err(error) = handle(stream, &snapshot, &workspace, groups).await {
                eprintln!("buzz-tools-bridge: connection ended: {error}");
            }
            drop(permit);
        });
    }
}

async fn reject(w: &mut tokio::net::unix::OwnedWriteHalf, why: &str) -> io::Result<()> {
    let line = serde_json::json!({ "error": why }).to_string() + "\n";
    w.write_all(line.as_bytes()).await
}

async fn handle(
    stream: UnixStream,
    snapshot: &BTreeMap<String, String>,
    workspace: &Path,
    groups: ActiveGroups,
) -> io::Result<()> {
    let (r, mut w) = stream.into_split();
    let mut r = BufReader::new(r);
    let mut line = Vec::new();
    let read = tokio::time::timeout(
        HEADER_TIMEOUT,
        (&mut r)
            .take(MAX_HEADER_BYTES + 1)
            .read_until(b'\n', &mut line),
    )
    .await;
    let header: Option<Header> = match read {
        Ok(Ok(n)) if n > 0 && line.last() == Some(&b'\n') => serde_json::from_slice(&line).ok(),
        _ => None,
    };
    let Some(header) = header.filter(|h| h.v == 1) else {
        return reject(&mut w, "bad request").await;
    };
    let mut env = build_child_env(snapshot, &header.env, workspace);
    restrict_job_env(&mut env, Path::new(TOOLS_OBSERVATIONS), true)?;
    let cwd = resolve_cwd(workspace, header.cwd.as_deref());
    match header.mode {
        Mode::Mcp => run_mcp(r, w, env, cwd).await,
        Mode::Exec => run_exec(w, env, cwd, header.argv, groups).await,
    }
}

async fn run_mcp(
    mut r: BufReader<tokio::net::unix::OwnedReadHalf>,
    mut w: tokio::net::unix::OwnedWriteHalf,
    env: BTreeMap<String, String>,
    cwd: PathBuf,
) -> io::Result<()> {
    use std::os::unix::process::CommandExt as _;
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    // Run the ordinary MCP personality; the child gets no bridge variable, so
    // it cannot proxy onward.
    cmd.arg0("buzz-dev-mcp")
        .env_clear()
        .envs(&env)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = Command::from(cmd).kill_on_drop(true).spawn()?;
    let (Some(mut cin), Some(mut cout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(io::Error::other("child pipes missing"));
    };
    let up = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut r, &mut cin).await;
        drop(cin);
    });
    // Always drain child stdout to EOF before returning so trailing JSON-RPC
    // responses are never truncated when the child exits right after writing.
    let _ = tokio::io::copy(&mut cout, &mut w).await;
    let _ = w.shutdown().await;
    up.abort();
    let _ = child.wait().await;
    Ok(())
}

async fn pump<R: AsyncRead + Unpin>(
    mut r: R,
    tag: u8,
    tx: tokio::sync::mpsc::Sender<(u8, Vec<u8>)>,
) {
    let mut buf = vec![0u8; 16 * 1024];
    while let Ok(n) = r.read(&mut buf).await {
        if n == 0 || tx.send((tag, buf[..n].to_vec())).await.is_err() {
            break;
        }
    }
}

async fn run_exec(
    mut w: tokio::net::unix::OwnedWriteHalf,
    env: BTreeMap<String, String>,
    cwd: PathBuf,
    argv: Vec<String>,
    groups: ActiveGroups,
) -> io::Result<()> {
    if argv.iter().map(String::len).sum::<usize>() > 1 << 20 {
        return reject(&mut w, "argv too large").await;
    }
    let mut cmd = Command::new("bash");
    cmd.args(&argv)
        .env_clear()
        .envs(&env)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(_) => return reject(&mut w, "spawn failed").await,
    };
    let pgid = child.id().map(|p| nix::unistd::Pid::from_raw(p as i32));
    let _guard = pgid.map(|pg| {
        let raw = pg.as_raw();
        if let Ok(mut set) = groups.lock() {
            set.insert(raw);
        }
        GroupGuard { groups, pgid: raw }
    });
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    if let Some(o) = child.stdout.take() {
        tokio::spawn(pump(o, TAG_OUT, tx.clone()));
    }
    if let Some(e) = child.stderr.take() {
        tokio::spawn(pump(e, TAG_ERR, tx.clone()));
    }
    drop(tx);
    let mut sent = 0usize;
    let mut failed = false;
    while let Some((tag, data)) = rx.recv().await {
        sent += data.len();
        if sent > MAX_EXEC_OUTPUT || write_frame(&mut w, tag, &data).await.is_err() {
            failed = true;
            break;
        }
    }
    if failed {
        if let Some(pg) = pgid {
            let _ = nix::sys::signal::killpg(pg, nix::sys::signal::Signal::SIGKILL);
        }
    }
    let status = child.wait().await?;
    let code = status.code().unwrap_or(137);
    write_frame(&mut w, TAG_EXIT, &(code as i32).to_be_bytes()).await
}

// Both exec and MCP carry the provider's environment, including values
// merged from the sealed MCP file or extra_env. Filter the complete header
// before it reaches a tools-owned socket. Repeat in the child environment.
fn restrict_job_env(
    env: &mut BTreeMap<String, String>,
    mount: &Path,
    child: bool,
) -> io::Result<()> {
    if mount.try_exists()? {
        env.retain(|name, _| {
            (child && (base_allowed(name) || name == "BUZZ_WORKSPACE"))
                || (CLIENT_ENV.contains(&name.as_str())
                    && !matches!(name.as_str(), "BUZZ_PRIVATE_KEY" | "BUZZ_AUTH_TAG"))
        });
    }
    Ok(())
}

async fn connect_with_retry(socket: &Path) -> io::Result<UnixStream> {
    let parent_exists = socket.parent().is_some_and(Path::is_dir);
    let deadline = tokio::time::Instant::now() + CONNECT_RETRY_BUDGET;
    let mut delay = Duration::from_millis(25);
    loop {
        match UnixStream::connect(socket).await {
            Ok(stream) => return Ok(stream),
            Err(err)
                if parent_exists
                    && matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    )
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_millis(200));
            }
            Err(err) => return Err(err),
        }
    }
}

/// Connect, send `header`, and return the stream.
async fn open(
    socket: &Path,
    mut header: Header,
    mount: &Path,
) -> io::Result<(
    BufReader<tokio::net::unix::OwnedReadHalf>,
    tokio::net::unix::OwnedWriteHalf,
)> {
    restrict_job_env(&mut header.env, mount, false)?;
    if std::env::var_os("BUZZ_CODER_VERIFY").is_some() {
        header.env.remove("BUZZ_PRIVATE_KEY");
        header.env.remove("BUZZ_AUTH_TAG");
    }
    let stream = connect_with_retry(socket).await?;
    let (r, mut w) = stream.into_split();
    let mut line = serde_json::to_vec(&header).map_err(io::Error::other)?;
    line.push(b'\n');
    w.write_all(&line).await?;
    Ok((BufReader::new(r), w))
}

fn local_env() -> BTreeMap<String, String> {
    std::env::vars().collect()
}

/// Provider-side MCP command: proxy stdio to the tools container. Returns the
/// process exit code. Never falls back to local tools: with the socket missing
/// it fails, because local tools would run beside the model login.
pub async fn run_connector(socket: &Path) -> i32 {
    let mut env = client_env(&local_env());
    if let Ok(vars) = crate::env_file::read_from_env() {
        for (k, v) in vars {
            if !is_credential_name(&k) && CLIENT_ENV.contains(&k.as_str()) {
                env.insert(k, v);
            }
        }
    }
    let header = Header {
        v: 1,
        mode: Mode::Mcp,
        env,
        cwd: std::env::current_dir()
            .ok()
            .map(|p| p.to_string_lossy().into_owned()),
        argv: vec![],
    };
    let (mut r, mut w) = match open(socket, header, Path::new(OBSERVATIONS)).await {
        Ok(x) => x,
        Err(e) => {
            eprintln!("buzz-dev-mcp: tools bridge unavailable: {e}");
            return 1;
        }
    };
    let mut up = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut tokio::io::stdin(), &mut w).await;
        let _ = w.shutdown().await;
    });
    let mut down = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut r, &mut tokio::io::stdout()).await;
    });
    // Exit as soon as the remote MCP stream closes so an idle stdin pipe
    // never hangs connector shutdown; if stdin closes first, drain stdout.
    tokio::select! {
        _ = &mut down => {
            up.abort();
        }
        _ = &mut up => {
            let _ = down.await;
        }
    }
    0
}

/// Receives each output frame (tag, bytes) as it arrives.
pub type Sink<'a> = dyn FnMut(u8, &[u8]) + Send + 'a;

/// Result of an `exec` through the bridge.
pub struct ExecOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub code: i32,
}

/// Run `bash argv...` in the tools container. `extra_env` is filtered by the
/// same policy as every other client environment. When `sink` is `Some`,
/// stdout/stderr frames are streamed directly to it rather than duplicated
/// into [`ExecOutput::stdout`]/[`ExecOutput::stderr`].
pub async fn exec(
    socket: &Path,
    argv: Vec<String>,
    extra_env: BTreeMap<String, String>,
    mut sink: Option<&mut Sink<'_>>,
) -> io::Result<ExecOutput> {
    let mut env = client_env(&local_env());
    env.extend(extra_env);
    let header = Header {
        v: 1,
        mode: Mode::Exec,
        env,
        cwd: std::env::current_dir()
            .ok()
            .map(|p| p.to_string_lossy().into_owned()),
        argv,
    };
    let (mut r, _w) = open(socket, header, Path::new(OBSERVATIONS)).await?;
    let mut out = ExecOutput {
        stdout: vec![],
        stderr: vec![],
        code: -1,
    };
    let mut data = Vec::new();
    loop {
        let mut head = [0u8; 5];
        if r.read_exact(&mut head).await.is_err() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "bridge closed or rejected the request",
            ));
        }
        let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
        if len > 1 << 20 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "frame too large",
            ));
        }
        data.resize(len, 0);
        r.read_exact(&mut data).await?;
        match head[0] {
            TAG_OUT | TAG_ERR => {
                if let Some(s) = sink.as_deref_mut() {
                    s(head[0], &data);
                } else if head[0] == TAG_OUT {
                    out.stdout.extend_from_slice(&data);
                } else {
                    out.stderr.extend_from_slice(&data);
                }
            }
            TAG_EXIT if len == 4 => {
                out.code = i32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                return Ok(out);
            }
            _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "bad frame")),
        }
    }
}

/// `buzz-tools-shell`: a bash-compatible shim. Streams output, exits with the
/// remote status.
pub async fn run_shell_shim(socket: &Path, argv: Vec<String>) -> i32 {
    use std::io::Write as _;
    let mut sink = |tag: u8, data: &[u8]| {
        if tag == TAG_OUT {
            let _ = std::io::stdout().write_all(data);
            let _ = std::io::stdout().flush();
        } else {
            let _ = std::io::stderr().write_all(data);
        }
    };
    match exec(socket, argv, BTreeMap::new(), Some(&mut sink)).await {
        Ok(o) => o.code,
        Err(e) => {
            eprintln!("buzz-tools-shell: {e}");
            1
        }
    }
}

/// Socket path from the environment, for the personalities that need it.
pub fn socket_from_env() -> Option<PathBuf> {
    std::env::var_os(SOCKET_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// `buzz-tools-bridge`: bind and serve. The socket comes from argv[1] or
/// `BUZZ_TOOLS_SOCKET`; the workspace is the current directory.
pub async fn run_server(arg: Option<String>) -> Result<(), Box<dyn std::error::Error>> {
    let socket = arg
        .map(PathBuf::from)
        .or_else(socket_from_env)
        .ok_or("no socket path")?;
    let workspace = std::env::current_dir()?;
    let groups: ActiveGroups = Arc::default();
    let snapshot = std::env::vars().collect();
    // The tools container starts this process as PID 1. Linux ignores the
    // default action for SIGTERM there. Register before exposing the socket
    // so shutdown never waits out the agent's checkpoint grace period.
    let mut terminate = signal(SignalKind::terminate())?;
    let result = tokio::select! {
        biased;
        _ = terminate.recv() => Ok(()),
        result = serve_with_groups(&socket, &workspace, snapshot, groups.clone()) => result,
    };
    kill_active_groups(&groups);
    let _ = std::fs::remove_file(&socket);
    result?;
    Ok(())
}

#[cfg(test)]
mod tests;
