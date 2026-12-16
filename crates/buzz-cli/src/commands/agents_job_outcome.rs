//! Read a bounded worker outcome through the Sandbox's authenticated tool.

use std::{process::Stdio, time::Duration};

use serde::{Deserialize, Serialize};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

use crate::error::CliError;

const MAX_OUTCOME_BYTES: u64 = 8192;

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Passed,
    Failed,
    Interrupted,
    TimedOut,
    Canceled,
    Lost,
    Unknown,
    Unavailable,
    Submitted,
    Pending,
    CancelRequested,
}

#[derive(Debug, Deserialize, Serialize)]
struct Outcome {
    version: u32,
    job_id: String,
    state: State,
    revision: String,
    tested_revision: Option<String>,
    exit_code: Option<u8>,
    elapsed_ms: Option<u64>,
}

fn valid_hex(text: &str, digits: usize) -> bool {
    text.len() == digits
        && text
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn format_outcome(raw: &[u8], id: &str) -> Result<String, CliError> {
    let invalid = || CliError::Other("worker outcome failed validation".into());
    let outcome: Outcome = serde_json::from_slice(raw).map_err(|_| invalid())?;
    if outcome.version != 1
        || outcome.job_id != id
        || !valid_hex(&outcome.revision, 40)
        || outcome
            .tested_revision
            .as_ref()
            .is_some_and(|tested| tested != &outcome.revision)
    {
        return Err(invalid());
    }
    let summary = match outcome.state {
        State::Passed if outcome.tested_revision.is_some() && outcome.exit_code == Some(0) => {
            "The build or test passed."
        }
        State::Passed => return Err(invalid()),
        State::Failed
            if outcome.tested_revision.is_some()
                && outcome.exit_code.is_some_and(|code| code != 0) =>
        {
            "The build or test failed. Inspect the worker log while the worker is available."
        }
        State::Failed => return Err(invalid()),
        State::Interrupted => "The worker or its command received a signal.",
        State::TimedOut => "The worker time limit expired.",
        State::Canceled => "The job was canceled.",
        State::Lost => {
            "The worker outcome could not be recovered. Check the job record before resubmitting."
        }
        State::Unavailable => "The worker could not verify or execute the requested revision.",
        State::Unknown => {
            return Err(CliError::Conflict(
                "job outcome is unresolved; check status before returning".into(),
            ));
        }
        State::Submitted | State::Pending | State::CancelRequested => {
            return Err(CliError::Usage("job is still pending".into()));
        }
    };
    let state = serde_json::to_string(&outcome).map_err(|_| invalid())?;
    Ok(format!("{summary}\n{state}"))
}

pub(super) async fn read(id: &str) -> Result<String, CliError> {
    if !id
        .strip_prefix("job-")
        .is_some_and(|suffix| valid_hex(suffix, 32))
    {
        return Err(CliError::Usage(
            "expected job- followed by 32 lowercase hex digits".into(),
        ));
    }
    let unavailable = || CliError::Other("worker status unavailable or unauthorized".into());
    let mut command = Command::new("buzz-subagent");
    command
        .args(["job", "status", id])
        .env_remove("BUZZ_PRIVATE_KEY")
        .env_remove("BUZZ_AUTH_TAG")
        .env_remove("NOSTR_PRIVATE_KEY")
        .env_remove("BUZZ_ACP_PRIVATE_KEY")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    let (mut interrupt, mut terminate) = {
        use tokio::signal::unix::{signal, SignalKind};
        command.process_group(0);
        (
            signal(SignalKind::interrupt()).map_err(|_| unavailable())?,
            signal(SignalKind::terminate()).map_err(|_| unavailable())?,
        )
    };
    let mut child = command.spawn().map_err(|_| unavailable())?;
    #[cfg(unix)]
    let group = child.id().and_then(|id| i32::try_from(id).ok());
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(unavailable)?
        .take(MAX_OUTCOME_BYTES + 1);
    let mut raw = Vec::new();
    let fetch = timeout(Duration::from_secs(60), async {
        stdout
            .read_to_end(&mut raw)
            .await
            .map_err(|_| unavailable())?;
        if raw.len() as u64 > MAX_OUTCOME_BYTES {
            return Err(CliError::Other("worker outcome exceeds size limit".into()));
        }
        if !child.wait().await.map_err(|_| unavailable())?.success() {
            return Err(unavailable());
        }
        format_outcome(&raw, id)
    });
    #[cfg(unix)]
    let result = tokio::select! {
        biased;
        _ = interrupt.recv() => Err(CliError::Other("worker status read interrupted".into())),
        _ = terminate.recv() => Err(CliError::Other("worker status read interrupted".into())),
        result = fetch => result.map_err(|_| unavailable()).and_then(|result| result),
    };
    #[cfg(not(unix))]
    let result = fetch
        .await
        .map_err(|_| unavailable())
        .and_then(|result| result);
    if result.is_err() {
        #[cfg(unix)]
        if let Some(group) = group {
            use nix::{
                errno::Errno,
                sys::signal::{killpg, Signal},
                unistd::Pid,
            };
            match killpg(Pid::from_raw(group), Signal::SIGKILL) {
                Ok(()) | Err(Errno::ESRCH) => {}
                Err(_) => {
                    return Err(CliError::Other(
                        "worker status process cleanup failed".into(),
                    ))
                }
            }
        }
        #[cfg(not(unix))]
        child.kill().await.map_err(|_| unavailable())?;
        child.wait().await.map_err(|_| unavailable())?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reports_only_bounded_worker_metadata() {
        let id = "job-12345678123456781234567812345678";
        let sha = "0123456789012345678901234567890123456789";
        let mut raw = json!({
            "version": 1, "job_id": id, "state": "passed",
            "revision": sha, "tested_revision": sha, "exit_code": 0,
            "elapsed_ms": 123, "summary": "private worker output"
        });
        let result = format_outcome(raw.to_string().as_bytes(), id).unwrap();
        assert!(result.contains(id));
        assert!(result.contains(sha));
        assert!(!result.contains("private worker output"));
        raw["state"] = json!("pending");
        assert!(format_outcome(raw.to_string().as_bytes(), id).is_err());
        raw["state"] = json!("passed");
        raw["tested_revision"] = json!("other");
        assert!(format_outcome(raw.to_string().as_bytes(), id).is_err());
        raw["tested_revision"] = json!(sha);
        raw["job_id"] = json!("different job");
        assert!(format_outcome(raw.to_string().as_bytes(), id).is_err());
    }
}
