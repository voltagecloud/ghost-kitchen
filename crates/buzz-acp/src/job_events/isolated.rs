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

pub(super) const TOOLS_UID: u32 = 10002;
const DIRECTORY: &str = "/run/buzz-observations";

pub(super) fn bind(producer: &Producer) -> Result<Option<UnixListener>> {
    let dir = Path::new(DIRECTORY);
    if !dir.try_exists()? {
        return Ok(None);
    }
    ensure!(
        dir.canonicalize()? == dir
            && nix::unistd::Uid::effective().as_raw() == 10001
            && producer.socket == Path::new("/run/buzz-job/private/events.sock")
            && producer.grant.projects.len() == 1
            && env::var("BUZZ_TOOLS_SOCKET")? == "/run/buzz-tools/tools.sock"
            && env::var("BUZZ_JOB_EVENT_OWNER")? == producer.grant.owner.to_hex(),
        "isolated observations require a managed journal"
    );
    // Pod replacement must always provide a fresh volume. Never unlink or
    // take over an existing endpoint.
    let socket = dir.join("submit.sock");
    let listener = UnixListener::bind(&socket)?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o660))?;
    Ok(Some(listener))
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
