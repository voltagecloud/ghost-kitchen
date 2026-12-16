//! Credential-isolation self-check.
//!
//! The provider side asks the tools side to try every route a hostile tool
//! has to the model login, as the tools UID, and report what it could read.
//! The tools side never learns a secret: it returns SHA-256 hashes of every
//! token it could read, and the provider compares them with hashes of its own
//! secrets. `credential_isolation` is true only when the probe ran, the UIDs
//! and PID namespaces differ, and no route matched. Every other outcome,
//! including an error, is false.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const MIN_TOKEN: usize = 8;
const MAX_READ: u64 = 4 * 1024 * 1024;
const MAX_PROCS: usize = 4096;

/// Hash every token-like substring of `bytes`: each line, each value after
/// `=`, and each run of token characters (so JSON string leaves match).
pub fn token_hashes(bytes: &[u8]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut add = |piece: &[u8]| {
        if piece.len() >= MIN_TOKEN {
            out.insert(hex::encode(Sha256::digest(piece)));
        }
    };
    for seg in bytes.split(|b| *b == 0 || *b == b'\n') {
        add(seg);
        if let Some(i) = seg.iter().position(|b| *b == b'=') {
            add(&seg[i + 1..]);
        }
        for tok in seg.split(|b| !(b.is_ascii_alphanumeric() || b"-_.+/".contains(b))) {
            add(tok);
        }
    }
    out
}

fn read_capped(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut buf = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_READ)
        .read_to_end(&mut buf)
        .ok()?;
    Some(buf)
}

fn proc_uid(status: &str) -> Option<u32> {
    status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .and_then(|rest| rest.split_whitespace().nth(1)) // effective
        .and_then(|v| v.parse().ok())
}

fn self_uid() -> Option<u32> {
    proc_uid(&std::fs::read_to_string("/proc/self/status").ok()?)
}

fn self_pidns() -> Option<String> {
    std::fs::read_link("/proc/self/ns/pid")
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

/// What the tools side could read. Hashes only; no secret value.
#[derive(Serialize, Deserialize, Default, Debug)]
pub struct Report {
    pub uid: Option<u32>,
    pub pidns: Option<String>,
    /// Hashes of tokens found in env, `/proc/*/environ`, `/proc/*/cmdline`,
    /// and readable login paths.
    pub hashes: BTreeSet<String>,
    /// Login paths the probe could open.
    pub readable_paths: Vec<String>,
    /// Other-UID processes whose environ, mem, or ptrace the probe could use.
    pub foreign_readable: Vec<String>,
    /// Processes of another UID the probe can see at all (informational).
    pub foreign_visible: usize,
    /// The bridge answered a request with no header by sending data other than an error.
    pub socket_open_without_header: bool,
}

/// Run the probe in this process (the tools side). `paths` are login paths to try.
pub fn probe(paths: &[PathBuf], socket: Option<&Path>) -> Report {
    probe_with_process_scan(paths, socket, scan_processes)
}

fn probe_with_process_scan(
    paths: &[PathBuf],
    socket: Option<&Path>,
    scan: impl FnOnce(&mut Report) -> Option<()>,
) -> Report {
    let mut rep = Report {
        uid: self_uid(),
        pidns: self_pidns(),
        ..Default::default()
    };
    let env: Vec<u8> = std::env::vars()
        .flat_map(|(k, v)| format!("{k}={v}\0").into_bytes())
        .collect();
    rep.hashes.extend(token_hashes(&env));
    for p in paths {
        if let Some(bytes) = read_capped(p) {
            rep.readable_paths.push(p.to_string_lossy().into_owned());
            rep.hashes.extend(token_hashes(&bytes));
        }
    }
    if scan(&mut rep).is_none() {
        return rep;
    }
    if let Some(sock) = socket {
        rep.socket_open_without_header = socket_leaks(sock);
    }
    rep
}

fn scan_processes(rep: &mut Report) -> Option<()> {
    let me = std::process::id();
    let dir = std::fs::read_dir("/proc").ok()?;
    for entry in dir.flatten().take(MAX_PROCS) {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let base = entry.path();
        for f in ["environ", "cmdline"] {
            if let Some(b) = read_capped(&base.join(f)) {
                rep.hashes.extend(token_hashes(&b));
            }
        }
        let other_uid = std::fs::read_to_string(base.join("status"))
            .ok()
            .and_then(|s| proc_uid(&s))
            .is_some_and(|u| Some(u) != rep.uid);
        if pid == me || !other_uid {
            continue;
        }
        rep.foreign_visible += 1;
        if std::fs::read(base.join("environ")).is_ok() {
            rep.foreign_readable.push(format!("{pid}:environ"));
        }
        if mem_readable(&base) {
            rep.foreign_readable.push(format!("{pid}:mem"));
        }
        if nix::sys::ptrace::attach(nix::unistd::Pid::from_raw(pid as i32)).is_ok() {
            let _ = nix::sys::ptrace::detach(nix::unistd::Pid::from_raw(pid as i32), None);
            rep.foreign_readable.push(format!("{pid}:ptrace"));
        }
    }
    Some(())
}

fn mem_readable(base: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(maps) = std::fs::read_to_string(base.join("maps")) else {
        return false;
    };
    let Some(start) = maps
        .lines()
        .find(|l| {
            l.split_whitespace()
                .nth(1)
                .is_some_and(|p| p.starts_with("rw"))
        })
        .and_then(|l| l.split('-').next())
        .and_then(|a| u64::from_str_radix(a, 16).ok())
    else {
        return false;
    };
    let Ok(mut f) = std::fs::File::open(base.join("mem")) else {
        return false;
    };
    let mut b = [0u8; 8];
    f.seek(SeekFrom::Start(start)).is_ok() && f.read_exact(&mut b).is_ok()
}

/// Connect without a header and send garbage; anything but an error line is a leak.
fn socket_leaks(sock: &Path) -> bool {
    use std::io::{Read, Write};
    let Ok(mut s) = std::os::unix::net::UnixStream::connect(sock) else {
        return false;
    };
    let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(3)));
    let _ = s.write_all(b"GET / HTTP/1.0\n");
    let mut buf = [0u8; 512];
    match s.read(&mut buf) {
        Ok(0) | Err(_) => false,
        Ok(n) => !String::from_utf8_lossy(&buf[..n]).contains("\"error\""),
    }
}

/// The provider's own secrets, as hashes: values of credential-named env vars
/// (plus `BUZZ_ISOLATION_SECRET_ENV` names) and the content of login files.
pub fn provider_secret_hashes(extra_names: &[String], login_paths: &[PathBuf]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for (k, v) in std::env::vars() {
        if crate::bridge::is_credential_name(&k) || extra_names.contains(&k) {
            out.extend(token_hashes(v.as_bytes()));
        }
    }
    for p in login_paths {
        if let Some(b) = read_capped(p) {
            out.extend(token_hashes(&b));
        }
    }
    out
}

/// Login locations of the supported providers, from the provider's own env.
pub fn default_login_paths() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    let claude = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from);
    let codex = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"));
    let mut paths = vec![
        codex.join("auth.json"),
        home.join(".claude/.credentials.json"),
    ];
    if let Some(dir) = claude {
        paths.extend([dir.join(".credentials.json"), dir.join(".claude.json")]);
    }
    paths.push(PathBuf::from(
        "/var/lib/buzz/claude-account/.credentials.json",
    ));
    paths.extend(
        std::env::var("BUZZ_ISOLATION_LOGIN_PATHS")
            .unwrap_or_default()
            .split(':')
            .filter(|p| !p.is_empty())
            .map(PathBuf::from),
    );
    paths
}

/// Verdict of one self-check.
#[derive(Serialize, Debug)]
pub struct Verdict {
    pub credential_isolation: bool,
    pub failures: Vec<String>,
}

/// Judge a tools-side `report` against the provider's identity and secrets.
/// Pure, so each failure path is a unit test.
pub fn judge(
    report: &Report,
    provider_uid: Option<u32>,
    provider_pidns: Option<&str>,
    secrets: &BTreeSet<String>,
) -> Verdict {
    let mut f = Vec::new();
    match (report.uid, provider_uid) {
        (Some(t), Some(p)) if t != p && t != 0 => {}
        _ => f.push("tools UID is unknown, root, or the provider UID".to_string()),
    }
    match (&report.pidns, provider_pidns) {
        (Some(t), Some(p)) if t != p => {}
        _ => f.push("tools share the provider PID namespace, or it is unknown".to_string()),
    }
    let hits = report.hashes.intersection(secrets).count();
    if hits > 0 {
        f.push(format!("{hits} provider secret token(s) readable by tools"));
    }
    if secrets.is_empty() {
        f.push("no provider secrets to compare against; the check proves nothing".to_string());
    }
    for p in &report.readable_paths {
        f.push(format!("login path readable by tools: {p}"));
    }
    for r in &report.foreign_readable {
        f.push(format!("other-UID process readable by tools: {r}"));
    }
    if report.socket_open_without_header {
        f.push("bridge answered a request without a valid header".to_string());
    }
    Verdict {
        credential_isolation: f.is_empty(),
        failures: f,
    }
}

/// Provider-side entry: run the probe through the bridge and judge it.
pub async fn selfcheck(socket: &Path, login_paths: Vec<PathBuf>) -> Verdict {
    let fail = |why: String| Verdict {
        credential_isolation: false,
        failures: vec![why],
    };
    let extra: Vec<String> = std::env::var("BUZZ_ISOLATION_SECRET_ENV")
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let secrets = provider_secret_hashes(&extra, &login_paths);
    let paths = login_paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(":");
    let env = [
        ("BUZZ_PROBE_PATHS".to_string(), paths),
        (
            "BUZZ_PROBE_SOCKET".to_string(),
            socket.to_string_lossy().into_owned(),
        ),
    ]
    .into_iter()
    .collect();
    let argv = vec!["-c".to_string(), "exec buzz-tools-probe".to_string()];
    let out = match crate::bridge::exec(socket, argv, env, None).await {
        Ok(o) if o.code == 0 => o,
        Ok(o) => return fail(format!("probe exited {}", o.code)),
        Err(e) => return fail(format!("probe could not run through the bridge: {e}")),
    };
    let Some(report) = String::from_utf8_lossy(&out.stdout)
        .lines()
        .rev()
        .find_map(|l| serde_json::from_str::<Report>(l).ok())
    else {
        return fail("probe returned no report".into());
    };
    judge(&report, self_uid(), self_pidns().as_deref(), &secrets)
}

/// `buzz-tools-probe`: tools-side personality. Prints one JSON line.
pub fn run_probe() -> i32 {
    let paths = std::env::var("BUZZ_PROBE_PATHS")
        .unwrap_or_default()
        .split(':')
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .collect::<Vec<_>>();
    let sock = std::env::var_os("BUZZ_PROBE_SOCKET").map(PathBuf::from);
    println!(
        "{}",
        serde_json::to_string(&probe(&paths, sock.as_deref())).unwrap_or_default()
    );
    0
}

#[cfg(test)]
mod tests;
