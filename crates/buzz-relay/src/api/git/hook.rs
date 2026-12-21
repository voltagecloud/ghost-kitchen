//! Native Rust Git `pre-receive` hook and per-push Unix domain socket server.
//!
//! Replaces the legacy bash/`mktemp`/`sed`/`openssl`/`curl` pre-receive script
//! with an in-binary native hook subcommand (`buzz-relay __git-pre-receive`)
//! sharing the canonical [`HookCallbackRequest`] schema and HMAC signing logic
//! directly with [`super::policy`].
//!
//! Security invariants:
//! - Fail-closed: any missing env var, malformed stdin, socket I/O error,
//!   timeout, or non-200 verdict exits non-zero.
//! - Secret never appears in command-line arguments (`argv`) or temporary files.
//! - Talks to the relay over a private per-push Unix domain socket (`0o600`
//!   inside a short `0o700` runtime temp directory so deeply nested scratch
//!   paths never hit Linux's 107-byte `sun_path` limit).
//! - Splits Git's `pre-receive` stdin strictly on ASCII spaces so Unicode
//!   characters permitted in Git ref names (such as U+00A0) are never stripped
//!   or split differently from Git.
//! - Inherits Git quarantine env vars (`GIT_OBJECT_DIRECTORY`,
//!   `GIT_ALTERNATE_OBJECT_DIRECTORIES`) for `git merge-base --is-ancestor`.

use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use tracing::{error, info, warn};

use super::policy::{
    evaluate_hook_callback, generate_hook_hmac, HookCallbackRequest, HookRefUpdate,
};
use crate::state::AppState;

const ZERO_OID: &str = "0000000000000000000000000000000000000000";
const HOOK_IO_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REQUEST_BYTES: usize = 512 * 1024;
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// Environment variable pointing the pre-receive hook to the per-push UDS.
pub const HOOK_SOCKET_ENV: &str = "BUZZ_HOOK_SOCKET";
/// Optional absolute-path override for the executable invoked by `hooks/pre-receive`.
pub const HOOK_BIN_ENV: &str = "BUZZ_GIT_HOOK_BIN";
/// Internal subcommand passed to `buzz-relay` when invoked as a git hook.
pub const HOOK_SUBCOMMAND: &str = "__git-pre-receive";

#[derive(Debug, Serialize, Deserialize)]
struct HookSocketReply {
    status: u16,
    body: String,
}

/// Private per-push Unix domain socket server handling pre-receive policy
/// evaluation for a single `git receive-pack` subprocess.
pub struct HookPolicyServer {
    /// Short private `0o700` runtime directory holding `p.sock`; kept alive
    /// for the duration of `receive-pack` so socket paths stay well under
    /// Linux's 107-byte `sun_path` limit regardless of scratch path depth.
    _socket_dir: tempfile::TempDir,
    listener: UnixListener,
    socket_path: PathBuf,
}

impl HookPolicyServer {
    /// Bind a private `0o600` Unix domain socket inside a short `0o700`
    /// per-push runtime directory.
    pub fn bind() -> anyhow::Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix("bg-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let socket_dir = builder
            .tempdir()
            .map_err(|e| anyhow::anyhow!("create private pre-receive socket dir: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(socket_dir.path(), std::fs::Permissions::from_mode(0o700))
                .map_err(|e| anyhow::anyhow!("chmod private pre-receive socket dir: {e}"))?;
        }

        let socket_path = socket_dir.path().join("p.sock");
        let listener = UnixListener::bind(&socket_path).map_err(|e| {
            anyhow::anyhow!(
                "bind pre-receive policy socket {}: {e}",
                socket_path.display()
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| {
                    anyhow::anyhow!(
                        "chmod pre-receive policy socket {}: {e}",
                        socket_path.display()
                    )
                })?;
        }
        Ok(Self {
            _socket_dir: socket_dir,
            listener,
            socket_path,
        })
    }

    /// Path to the bound per-push Unix domain socket.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Serve policy requests until the caller aborts the task after
    /// `git receive-pack` finishes.
    pub async fn serve(self, state: Arc<AppState>) {
        self.serve_with(move |req| {
            let state = Arc::clone(&state);
            async move {
                let verdict = evaluate_hook_callback(&state, req).await;
                HookSocketReply {
                    status: verdict.status.as_u16(),
                    body: verdict.body,
                }
            }
        })
        .await;
    }

    async fn serve_with<F, Fut>(self, evaluator: F)
    where
        F: Fn(HookCallbackRequest) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = HookSocketReply> + Send,
    {
        // Hold `_socket_dir` for the full lifetime of `serve_with` so the
        // socket directory is removed automatically when the task exits/aborts.
        let _socket_dir = self._socket_dir;
        while let Ok((mut stream, _)) = self.listener.accept().await {
            let reply = match tokio::time::timeout(HOOK_IO_TIMEOUT, async {
                let mut buf = Vec::new();
                let mut limited = (&mut stream).take((MAX_REQUEST_BYTES + 1) as u64);
                limited.read_to_end(&mut buf).await?;
                if buf.len() > MAX_REQUEST_BYTES {
                    return Ok::<HookSocketReply, std::io::Error>(HookSocketReply {
                        status: 403,
                        body: "hook payload too large".to_string(),
                    });
                }
                match serde_json::from_slice::<HookCallbackRequest>(&buf) {
                    Ok(req) => Ok(evaluator(req).await),
                    Err(_) => Ok(HookSocketReply {
                        status: 403,
                        body: "malformed hook payload".to_string(),
                    }),
                }
            })
            .await
            {
                Ok(Ok(reply)) => reply,
                Ok(Err(e)) => {
                    warn!(error = %e, "pre-receive policy socket read error");
                    continue;
                }
                Err(_) => HookSocketReply {
                    status: 403,
                    body: "hook request timeout".to_string(),
                },
            };

            if let Ok(encoded) = serde_json::to_vec(&reply) {
                let _ = tokio::time::timeout(HOOK_IO_TIMEOUT, async {
                    let _ = stream.write_all(&encoded).await;
                    let _ = stream.shutdown().await;
                })
                .await;
            }
        }
    }
}

fn ensure_private_hooks_dir(hooks_dir: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(hooks_dir)
            .map_err(|e| {
                error!(path = %hooks_dir.display(), error = %e, "failed to create hooks dir");
                anyhow::anyhow!("failed to create hooks directory: {e}")
            })?;
        std::fs::set_permissions(hooks_dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| anyhow::anyhow!("failed to chmod hooks directory: {e}"))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(hooks_dir)
            .map_err(|e| anyhow::anyhow!("failed to create hooks directory: {e}"))?;
    }
    Ok(())
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn resolve_hook_binary() -> anyhow::Result<PathBuf> {
    if let Ok(explicit) = std::env::var(HOOK_BIN_ENV) {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if !path.is_absolute() || !is_executable_file(&path) {
                anyhow::bail!(
                    "{HOOK_BIN_ENV} must be an absolute path to an executable file: {}",
                    path.display()
                );
            }
            return Ok(path);
        }
    }
    // Always execute the currently running relay binary directly rather than
    // scanning parent directories for another executable.
    std::env::current_exe()
        .map_err(|e| anyhow::anyhow!("failed to locate buzz-relay executable: {e}"))
}

fn shell_single_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

/// Install the native pre-receive hook shim into a bare repository.
///
/// Creates a private `0o700` `hooks/` directory and writes a two-line POSIX
/// `exec` wrapper that invokes `buzz-relay __git-pre-receive` directly — no
/// bash, `mktemp`, `sed`, `openssl`, or `curl`.
pub async fn install_hook(repo_path: &Path) -> anyhow::Result<()> {
    let hook_bin = resolve_hook_binary()?;
    install_hook_with_binary(repo_path, &hook_bin).await
}

async fn install_hook_with_binary(repo_path: &Path, hook_bin: &Path) -> anyhow::Result<()> {
    let hooks_dir = repo_path.join("hooks");
    ensure_private_hooks_dir(&hooks_dir)?;

    let hook_bin_str = hook_bin
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("hook binary path is not valid UTF-8"))?;
    let wrapper = format!(
        "#!/bin/sh\nexec {} {} \"$@\"\n",
        shell_single_quote(hook_bin_str),
        HOOK_SUBCOMMAND,
    );

    let hook_path = hooks_dir.join("pre-receive");
    tokio::fs::write(&hook_path, wrapper).await.map_err(|e| {
        error!(path = %hook_path.display(), error = %e, "failed to write hook");
        anyhow::anyhow!("failed to write pre-receive hook: {e}")
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755)).map_err(
            |e| {
                error!(path = %hook_path.display(), error = %e, "failed to chmod hook");
                anyhow::anyhow!("failed to set hook permissions: {e}")
            },
        )?;
    }

    info!(repo = %repo_path.display(), "pre-receive hook installed");
    Ok(())
}

/// Entrypoint for `buzz-relay __git-pre-receive`.
///
/// Runs synchronously before Tokio runtime initialization so every Git push
/// incurs minimal overhead and fails closed on any error.
pub fn run_pre_receive_hook_code() -> i32 {
    let stdin = std::io::stdin();
    let mut stderr = std::io::stderr();
    run_pre_receive_hook_io(
        stdin.lock(),
        &mut stderr,
        |key| std::env::var(key).ok(),
        git_is_ancestor,
    )
}

fn git_is_ancestor(old_oid: &str, new_oid: &str) -> bool {
    Command::new("git")
        .args(["merge-base", "--is-ancestor", old_oid, new_oid])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn required_env(
    env_get: &impl Fn(&str) -> Option<String>,
    key: &str,
    stderr: &mut impl Write,
) -> Option<String> {
    match env_get(key) {
        Some(value) if !value.is_empty() => Some(value),
        _ => {
            let _ = writeln!(stderr, "error: {key} not set");
            None
        }
    }
}

/// Parse one Git `pre-receive` stdin line strictly on ASCII space delimiters:
/// `<old_oid> SP <new_oid> SP <ref_name>`.
///
/// Unlike `str::split_whitespace`, this preserves Unicode characters that Git
/// permits inside ref names (such as U+00A0 NBSP, embedded or trailing).
fn parse_pre_receive_line(raw: &str) -> Option<(&str, &str, &str)> {
    let line = raw.strip_suffix('\r').unwrap_or(raw);
    let (old_oid, rest) = line.split_once(' ')?;
    let (new_oid, ref_name) = rest.split_once(' ')?;
    if old_oid.is_empty() || new_oid.is_empty() || ref_name.is_empty() || ref_name.contains(' ') {
        return None;
    }
    Some((old_oid, new_oid, ref_name))
}

fn run_pre_receive_hook_io(
    stdin: impl BufRead,
    stderr: &mut impl Write,
    env_get: impl Fn(&str) -> Option<String>,
    is_ancestor_fn: impl Fn(&str, &str) -> bool,
) -> i32 {
    let Some(repo_id) = required_env(&env_get, "BUZZ_REPO_ID", stderr) else {
        return 1;
    };
    let Some(repo_owner) = required_env(&env_get, "BUZZ_REPO_OWNER", stderr) else {
        return 1;
    };
    let Some(community_id) = required_env(&env_get, "BUZZ_COMMUNITY_ID", stderr) else {
        return 1;
    };
    let Some(pusher_pubkey) = required_env(&env_get, "BUZZ_PUSHER_PUBKEY", stderr) else {
        return 1;
    };
    let Some(secret) = required_env(&env_get, "BUZZ_HOOK_SECRET", stderr) else {
        return 1;
    };
    let Some(socket_path) = required_env(&env_get, HOOK_SOCKET_ENV, stderr) else {
        return 1;
    };

    let mut ref_updates = Vec::new();
    for line_res in stdin.lines() {
        let line = match line_res {
            Ok(line) => line,
            Err(e) => {
                let _ = writeln!(stderr, "error: failed to read pre-receive stdin: {e}");
                return 1;
            }
        };
        if line.is_empty() {
            continue;
        }
        let Some((old_oid, new_oid, ref_name)) = parse_pre_receive_line(&line) else {
            let _ = writeln!(stderr, "error: malformed pre-receive ref line");
            return 1;
        };
        let is_ancestor =
            old_oid != ZERO_OID && new_oid != ZERO_OID && is_ancestor_fn(old_oid, new_oid);
        ref_updates.push(HookRefUpdate {
            old_oid: old_oid.to_string(),
            new_oid: new_oid.to_string(),
            ref_name: ref_name.to_string(),
            is_ancestor,
        });
    }

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let signature = generate_hook_hmac(
        secret.as_bytes(),
        &repo_id,
        &repo_owner,
        &community_id,
        &pusher_pubkey,
        &ref_updates,
        timestamp,
    );
    let request = HookCallbackRequest {
        repo_id,
        repo_owner,
        community_id,
        pusher_pubkey,
        ref_updates,
        timestamp,
        signature,
    };

    let payload = match serde_json::to_vec(&request) {
        Ok(bytes) => bytes,
        Err(e) => {
            let _ = writeln!(stderr, "error: failed to encode policy payload: {e}");
            return 1;
        }
    };

    #[cfg(unix)]
    {
        use std::os::unix::net::UnixStream;
        let mut stream = match UnixStream::connect(&socket_path) {
            Ok(stream) => stream,
            Err(e) => {
                let _ = writeln!(
                    stderr,
                    "error: push authorization failed (cannot reach policy socket: {e})"
                );
                return 1;
            }
        };
        let _ = stream.set_read_timeout(Some(HOOK_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(HOOK_IO_TIMEOUT));
        if let Err(e) = stream.write_all(&payload).and_then(|()| stream.flush()) {
            let _ = writeln!(
                stderr,
                "error: push authorization failed (socket write error: {e})"
            );
            return 1;
        }
        let _ = stream.shutdown(std::net::Shutdown::Write);

        let mut resp_bytes = Vec::new();
        if let Err(e) = (&stream)
            .take((MAX_RESPONSE_BYTES + 1) as u64)
            .read_to_end(&mut resp_bytes)
        {
            let _ = writeln!(
                stderr,
                "error: push authorization failed (socket read error: {e})"
            );
            return 1;
        }
        if resp_bytes.len() > MAX_RESPONSE_BYTES {
            let _ = writeln!(stderr, "error: policy response exceeded size limit");
            return 1;
        }
        let reply: HookSocketReply = match serde_json::from_slice(&resp_bytes) {
            Ok(reply) => reply,
            Err(e) => {
                let _ = writeln!(stderr, "error: malformed policy response: {e}");
                return 1;
            }
        };
        if reply.status != 200 {
            let _ = writeln!(
                stderr,
                "error: push denied by policy (HTTP {})",
                reply.status
            );
            if !reply.body.is_empty() {
                let _ = writeln!(stderr, "{}", reply.body);
            }
            return 1;
        }
        0
    }
    #[cfg(not(unix))]
    {
        let _ = (socket_path, payload);
        let _ = writeln!(stderr, "error: unix sockets required for pre-receive hook");
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::Cursor;

    fn sample_env(socket_path: &Path) -> HashMap<&'static str, String> {
        HashMap::from([
            ("BUZZ_REPO_ID", "demo-repo".to_string()),
            ("BUZZ_REPO_OWNER", "a".repeat(64)),
            ("BUZZ_COMMUNITY_ID", uuid::Uuid::from_u128(42).to_string()),
            ("BUZZ_PUSHER_PUBKEY", "b".repeat(64)),
            ("BUZZ_HOOK_SECRET", "top-secret-hmac-key".to_string()),
            (HOOK_SOCKET_ENV, socket_path.display().to_string()),
        ])
    }

    #[test]
    fn parse_pre_receive_line_preserves_embedded_and_trailing_nbsp() {
        let old = "1".repeat(40);
        let new = "2".repeat(40);

        let embedded = format!("{old} {new} refs/heads/feat\u{00a0}branch");
        let parsed_embedded = parse_pre_receive_line(&embedded).expect("embedded NBSP must parse");
        assert_eq!(parsed_embedded.2, "refs/heads/feat\u{00a0}branch");

        let trailing = format!("{old} {new} refs/heads/main\u{00a0}");
        let parsed_trailing = parse_pre_receive_line(&trailing).expect("trailing NBSP must parse");
        assert_eq!(parsed_trailing.2, "refs/heads/main\u{00a0}");

        // Reject ASCII spaces inside the ref field.
        let bad = format!("{old} {new} refs/heads/two words");
        assert!(parse_pre_receive_line(&bad).is_none());
    }

    #[tokio::test]
    async fn native_hook_uds_allow_and_deny_roundtrip_and_nbsp_refs() {
        let server = HookPolicyServer::bind().unwrap();
        let sock = server.socket_path().to_path_buf();
        let seen_refs = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

        let seen_for_srv = Arc::clone(&seen_refs);
        let task = tokio::spawn(server.serve_with(move |req| {
            let seen_for_srv = Arc::clone(&seen_for_srv);
            async move {
                let expected = generate_hook_hmac(
                    b"top-secret-hmac-key",
                    &req.repo_id,
                    &req.repo_owner,
                    &req.community_id,
                    &req.pusher_pubkey,
                    &req.ref_updates,
                    req.timestamp,
                );
                if req.signature != expected {
                    return HookSocketReply {
                        status: 403,
                        body: "bad signature".to_string(),
                    };
                }
                seen_for_srv
                    .lock()
                    .unwrap()
                    .extend(req.ref_updates.iter().map(|r| r.ref_name.clone()));
                if req.ref_updates.iter().all(|r| r.is_ancestor) {
                    HookSocketReply {
                        status: 200,
                        body: "{\"allowed\":true}".to_string(),
                    }
                } else {
                    HookSocketReply {
                        status: 403,
                        body: "force-push denied".to_string(),
                    }
                }
            }
        }));

        let env = sample_env(&sock);
        let line = format!(
            "{} {} refs/heads/main\u{00a0}\n{} {} refs/heads/a\u{00a0}b\n",
            "1".repeat(40),
            "2".repeat(40),
            "1".repeat(40),
            "2".repeat(40),
        );

        let env_allow = env.clone();
        let line_allow = line.clone();
        let (allow_code, allow_err) = tokio::task::spawn_blocking(move || {
            let mut err = Vec::new();
            let code = run_pre_receive_hook_io(
                Cursor::new(line_allow),
                &mut err,
                |k| env_allow.get(k).cloned(),
                |_, _| true,
            );
            (code, String::from_utf8_lossy(&err).into_owned())
        })
        .await
        .unwrap();
        assert_eq!(allow_code, 0, "stderr: {allow_err}");
        assert!(allow_err.is_empty());
        assert_eq!(
            *seen_refs.lock().unwrap(),
            vec![
                "refs/heads/main\u{00a0}".to_string(),
                "refs/heads/a\u{00a0}b".to_string(),
            ]
        );

        let env_deny = env.clone();
        let (deny_code, deny_err) = tokio::task::spawn_blocking(move || {
            let mut err = Vec::new();
            let code = run_pre_receive_hook_io(
                Cursor::new(line),
                &mut err,
                |k| env_deny.get(k).cloned(),
                |_, _| false,
            );
            (code, String::from_utf8_lossy(&err).into_owned())
        })
        .await
        .unwrap();
        assert_eq!(deny_code, 1);
        assert!(deny_err.contains("HTTP 403"), "stderr: {deny_err}");
        assert!(deny_err.contains("force-push denied"), "stderr: {deny_err}");

        task.abort();
    }

    #[tokio::test]
    async fn hook_policy_socket_binds_cleanly_even_with_deeply_nested_scratch_repo() {
        let dir = tempfile::tempdir().unwrap();
        // Exceed Linux's 107-byte sun_path limit for the repository path itself.
        let deep_repo = dir
            .path()
            .join("a".repeat(40))
            .join("b".repeat(40))
            .join("c".repeat(40));
        std::fs::create_dir_all(&deep_repo).unwrap();
        assert!(deep_repo.display().to_string().len() > 120);

        install_hook(&deep_repo).await.unwrap();
        let server = HookPolicyServer::bind().unwrap();
        assert!(
            server.socket_path().display().to_string().len() < 100,
            "socket path {} must stay safely under sun_path limit",
            server.socket_path().display()
        );
    }

    #[test]
    fn native_hook_fails_closed_on_missing_socket_or_env() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.sock");
        let env = sample_env(&missing);
        let line = format!("{} {} refs/heads/main\n", ZERO_OID, "2".repeat(40));

        let mut err = Vec::new();
        let code = run_pre_receive_hook_io(
            Cursor::new(line.clone()),
            &mut err,
            |k| env.get(k).cloned(),
            |_, _| false,
        );
        assert_eq!(code, 1);
        assert!(String::from_utf8_lossy(&err).contains("cannot reach policy socket"));

        let mut env_missing_secret = env;
        env_missing_secret.remove("BUZZ_HOOK_SECRET");
        let mut err2 = Vec::new();
        let code2 = run_pre_receive_hook_io(
            Cursor::new(line),
            &mut err2,
            |k| env_missing_secret.get(k).cloned(),
            |_, _| false,
        );
        assert_eq!(code2, 1);
        assert!(String::from_utf8_lossy(&err2).contains("BUZZ_HOOK_SECRET"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn installed_shim_executes_configured_binary_through_git_push() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let bare = dir.path().join("remote.git");
        let work = dir.path().join("work");
        let marker = dir.path().join("hook-invoked.txt");
        let fake_bin = dir.path().join("fake-relay");
        std::fs::write(
            &fake_bin,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" > {}\ncat >> {}\nexit 0\n",
                shell_single_quote(marker.to_str().unwrap()),
                shell_single_quote(marker.to_str().unwrap()),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let git = || {
            let mut cmd = Command::new("git");
            cmd.env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("HOME", "/dev/null");
            cmd
        };

        assert!(git()
            .args(["init", "--bare", bare.to_str().unwrap()])
            .status()
            .unwrap()
            .success());
        install_hook_with_binary(&bare, &fake_bin).await.unwrap();

        let script = std::fs::read_to_string(bare.join("hooks/pre-receive")).unwrap();
        assert!(script.starts_with("#!/bin/sh\nexec "));
        assert!(script.contains(HOOK_SUBCOMMAND));
        assert!(!script.contains("openssl"));
        assert!(!script.contains("curl"));
        assert!(!script.contains("mktemp"));

        assert!(git()
            .args(["init", work.to_str().unwrap()])
            .status()
            .unwrap()
            .success());
        std::fs::write(work.join("hello.txt"), "hi\n").unwrap();
        for args in [
            vec!["config", "user.name", "Test"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "commit.gpgsign", "false"],
            vec!["add", "hello.txt"],
            vec!["commit", "-m", "init"],
        ] {
            assert!(git()
                .current_dir(&work)
                .args(&args)
                .status()
                .unwrap()
                .success());
        }
        assert!(git()
            .current_dir(&work)
            .args(["push", bare.to_str().unwrap(), "HEAD:refs/heads/main"])
            .status()
            .unwrap()
            .success());

        let recorded = std::fs::read_to_string(&marker).unwrap();
        let mut lines = recorded.lines();
        assert_eq!(lines.next(), Some(HOOK_SUBCOMMAND));
        assert!(
            lines
                .next()
                .is_some_and(|l| l.ends_with(" refs/heads/main")),
            "expected git pre-receive ref line in {recorded:?}"
        );
    }

    #[test]
    fn runtime_image_ships_buzz_relay_binary_for_native_hook() {
        let dockerfile = include_str!("../../../../../Dockerfile");
        assert!(
            dockerfile.contains("/usr/local/bin/buzz-relay"),
            "runtime image must ship buzz-relay so hooks/pre-receive can exec __git-pre-receive"
        );
    }
}
