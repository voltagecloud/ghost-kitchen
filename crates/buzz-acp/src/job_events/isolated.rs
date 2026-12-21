//! A managed Pod mounts this emptyDir read-only in tools. One connection
//! submits one untrusted execution. Only the harness computes the work split.
use std::{env, fs, os::unix::fs::PermissionsExt, path::Path};

use anyhow::{ensure, Result};
use buzz_sdk::job_events::{
    AdmissionOutcome, Body, HeavyGateAdmission, RunnerOutcome, RunnerResult, WorkSplit,
    MAX_GRANT_LIFETIME_SECS,
};
use serde::{Deserialize, Serialize};
use tokio::net::UnixListener;

use super::Producer;

pub(super) const TOOLS_UID: u32 = buzz_sdk::isolation::TOOLS_UID;
const DIRECTORY: &str = buzz_sdk::isolation::OBSERVATIONS_DIR;

pub(super) fn bind(producer: &Producer) -> Result<Option<(UnixListener, std::path::PathBuf)>> {
    let dir = Path::new(DIRECTORY);
    if !dir.try_exists()? {
        return Ok(None);
    }
    let binding_ok = match (&producer.grant, &producer.http_ingest) {
        (Some(grant), _) => {
            grant.projects.len() == 1 && env::var("BUZZ_JOB_EVENT_OWNER")? == grant.owner.to_hex()
        }
        (None, Some(http)) => env::var("BUZZ_JOB_EVENT_INGEST_URL")? == http.url,
        (None, None) => false,
    };
    ensure!(
        dir.canonicalize()? == dir
            && nix::unistd::Uid::effective().as_raw() == buzz_sdk::isolation::PROVIDER_UID
            && producer.socket == Path::new(buzz_sdk::isolation::JOB_JOURNAL_SOCKET)
            && env::var("BUZZ_TOOLS_SOCKET")? == buzz_sdk::isolation::TOOLS_SOCKET_PATH
            && binding_ok,
        "isolated observations require a managed journal"
    );
    // Pod replacement must always provide a fresh volume. Never unlink or
    // take over an existing endpoint. Stage the socket inside a private 0o700
    // sibling directory, chmod it to 0o660, and publish it with hard_link
    // (atomic no-clobber, zero world-permission window, no process-wide umask).
    let socket = dir.join(buzz_sdk::isolation::OBSERVATIONS_SOCKET_NAME);
    let listener = bind_group_socket(dir, &socket)?;
    Ok(Some((listener, socket)))
}

fn bind_group_socket(dir: &Path, socket: &Path) -> Result<UnixListener> {
    let staging = tempfile::Builder::new()
        .prefix(".bind-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(dir)?;
    // Explicitly strip any inherited setgid bit on the private staging dir.
    fs::set_permissions(staging.path(), fs::Permissions::from_mode(0o700))?;
    let staged = staging.path().join("s");
    let listener = UnixListener::bind(&staged)?;
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o660))?;
    fs::hard_link(&staged, socket)?;
    let _ = staging.close();
    Ok(listener)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Report {
    admission: Option<HeavyGateAdmission>,
    runner: String,
    outcome: RunnerOutcome,
    duration_ms: Option<u64>,
}

pub(super) fn parse(bytes: &[u8]) -> Result<Vec<Body>> {
    let report: Report = serde_json::from_slice(bytes)?;
    // The packaged wrapper sends exactly this compact shape, including nulls.
    // Reject tuple encodings, omitted fields and arbitrary trailing bytes.
    ensure!(serde_json::to_vec(&report)? == bytes, "invalid report");
    let Report {
        admission,
        runner,
        outcome,
        duration_ms,
    } = report;
    let duration = duration_ms.unwrap_or_default();
    let wait = admission.as_ref().map_or(0, |a| a.wait_ms);
    ensure!(
        duration.saturating_add(wait) <= MAX_GRANT_LIFETIME_SECS * 1000,
        "observation exceeds maximum grant lifetime"
    );
    ensure!(
        duration_ms.is_some() || matches!(outcome, RunnerOutcome::Errored | RunnerOutcome::Skipped),
        "missing execution time"
    );
    let managed = admission.is_some();
    let mut bodies = Vec::with_capacity(3);
    if let Some(admission) = admission {
        ensure!(
            admission.outcome == AdmissionOutcome::Admitted
                || (admission.outcome == AdmissionOutcome::TimedOut && duration_ms.is_none()),
            "invalid admission"
        );
        bodies.push(Body::HeavyGateAdmission(admission));
    }
    bodies.push(Body::RunnerResult(RunnerResult {
        runner,
        outcome,
        duration_ms: duration,
    }));
    if let Some(duration) = duration_ms {
        bodies.push(Body::WorkSplit(WorkSplit {
            managed_ms: if managed { duration } else { 0 },
            observed_ms: if managed { 0 } else { duration },
            idle_ms: 0,
        }));
    }
    Ok(bodies)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixStream;

    #[tokio::test]
    async fn bind_group_socket_sets_mode_660_connects_and_refuses_clobber() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("observations.sock");

        let listener = bind_group_socket(dir.path(), &socket).unwrap();
        let mode = fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o660);

        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["observations.sock".to_owned()]);

        let accept = tokio::spawn(async move { listener.accept().await.unwrap() });
        let _client = UnixStream::connect(&socket).await.unwrap();
        let _ = accept.await.unwrap();

        let err = bind_group_socket(dir.path(), &socket).unwrap_err();
        let io_err = err.downcast_ref::<std::io::Error>().unwrap();
        assert_eq!(io_err.kind(), std::io::ErrorKind::AlreadyExists);
    }
}
