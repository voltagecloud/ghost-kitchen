//! Loopback HTTP client that durably records verified job observations into
//! Order Up (`POST /api/v1/events`) and checks explicit storage confirmation.

use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use buzz_sdk::job_events::{
    issuance::Issued,
    owner::{Observation, ObservationId},
};
use reqwest::header::{HeaderValue, AUTHORIZATION};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use url::Url;
use zeroize::Zeroizing;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_TOKEN_BYTES: u64 = 4096;
const MAX_REPLY_BYTES: usize = 64 * 1024;

/// Authentication mode for `POST /api/v1/events`.
#[derive(Debug, Clone)]
pub enum OrderUpAuth {
    /// Scoped `observer = "gate"` bearer token read from a mode-`0600`/`0400` file.
    BearerTokenFile(PathBuf),
    /// Loopback owner header (`X-Order-Up-Local: 1`) when running inside the
    /// controller Pod without a separate observer token.
    LoopbackLocal,
}

/// Hardened loopback-only Order Up event writer client.
#[derive(Debug, Clone)]
pub struct OrderUpClient {
    events_url: String,
    auth: OrderUpAuth,
    http: reqwest::Client,
}

/// Outcome of a durable commit to Order Up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitStatus {
    Accepted,
    Duplicate,
}

/// Order Up event observer identity.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Observer {
    Gate,
    Unknown(String),
}

impl Observer {
    fn parse(raw: &str) -> Option<Self> {
        if raw.is_empty() {
            return None;
        }
        Some(match raw {
            "gate" => Self::Gate,
            other => Self::Unknown(other.to_owned()),
        })
    }

    fn as_str(&self) -> &str {
        match self {
            Self::Gate => "gate",
            Self::Unknown(other) => other.as_str(),
        }
    }
}

impl Serialize for Observer {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Observer {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl serde::de::Visitor<'_> for Visitor {
            type Value = Observer;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a non-empty observer name")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Observer::parse(value).ok_or_else(|| E::custom("observer must not be empty"))
            }
        }

        deserializer.deserialize_str(Visitor)
    }
}

/// Per-event acknowledgement status returned by Order Up (`POST /api/v1/events`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum EventAckStatus {
    Accepted,
    Duplicate,
    Conflict,
    Unknown(String),
}

impl EventAckStatus {
    fn parse(raw: &str) -> Option<Self> {
        if raw.is_empty() {
            return None;
        }
        Some(match raw {
            "accepted" => Self::Accepted,
            "duplicate" => Self::Duplicate,
            "conflict" => Self::Conflict,
            other => Self::Unknown(other.to_owned()),
        })
    }
}

impl<'de> Deserialize<'de> for EventAckStatus {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl serde::de::Visitor<'_> for Visitor {
            type Value = EventAckStatus;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a non-empty acknowledgement status string")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                EventAckStatus::parse(value).ok_or_else(|| E::custom("status must not be empty"))
            }
        }

        deserializer.deserialize_str(Visitor)
    }
}

#[derive(Debug, Deserialize)]
struct BatchReply {
    kitchen_id: String,
    events: Vec<EventReply>,
}

#[derive(Debug, Deserialize)]
struct EventReply {
    source_event_id: String,
    #[serde(default)]
    observer: Option<Observer>,
    status: EventAckStatus,
    #[serde(default)]
    job_observation_stored: bool,
}

#[derive(Serialize)]
struct CommitEventRow<'a> {
    schema_version: u8,
    observer: Observer,
    kind: &'static str,
    source_event_id: &'a str,
    kitchen_id: &'a str,
    repo: &'a str,
    run_id: &'a str,
    attempt: u32,
    source_time_ns: i64,
    payload: CommitEventPayload<'a>,
}

#[derive(Serialize)]
struct CommitEventPayload<'a> {
    job_observation: JobObservation<'a>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum JobObservation<'a> {
    Plain(&'a buzz_sdk::job_events::Body),
    Usage {
        #[serde(flatten)]
        body: &'a buzz_sdk::job_events::Body,
        session: &'a str,
        project: &'a str,
    },
}

impl OrderUpClient {
    /// Construct a loopback-only client targeting `base_url` (for example
    /// `http://127.0.0.1:8741`). Refuses non-loopback hosts, non-root paths,
    /// embedded credentials, queries, and fragments.
    pub fn new(base_url: &str, auth: OrderUpAuth) -> Result<Self> {
        let parsed = Url::parse(base_url).context("invalid Order Up URL")?;
        ensure!(
            parsed.scheme() == "http",
            "Order Up loopback URL must use http://"
        );
        ensure!(
            parsed.username().is_empty()
                && parsed.password().is_none()
                && parsed.query().is_none()
                && parsed.fragment().is_none()
                && parsed.path() == "/",
            "Order Up URL must be an origin-only URL without path, credentials, query, or fragment"
        );
        let is_loopback = match parsed.host() {
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
            None => false,
        };
        ensure!(is_loopback, "Order Up URL must be loopback-only");
        let events_url = format!("{}/api/v1/events", parsed.as_str().trim_end_matches('/'));
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("building Order Up HTTP client")?;
        Ok(Self {
            events_url,
            auth,
            http,
        })
    }

    /// Deterministic `source_event_id` shared across replays and grant renewals.
    pub fn source_event_id(id: &ObservationId) -> Result<String> {
        let tuple = serde_json::to_vec(&(
            "job.v1",
            id.owner.to_hex(),
            id.producer.to_hex(),
            &id.scope,
            id.seq,
        ))
        .context("serializing observation identity")?;
        Ok(hex::encode(Sha256::digest(tuple)))
    }

    /// Persist one observation into Order Up and require explicit confirmation
    /// (`job_observation_stored == true` and `status` in `accepted | duplicate`).
    ///
    /// A conflict (`status == "conflict"`) or older server that omits
    /// `job_observation_stored` returns an error so the caller never signs a
    /// receipt.
    pub async fn commit(&self, observation: &Observation, issued: &Issued) -> Result<CommitStatus> {
        let id = &observation.id;
        ensure!(
            id.owner == issued.grant.owner
                && id.scope == issued.binding.scope
                && id.producer == issued.binding.producer,
            "observation identity does not match issued binding"
        );
        let source_event_id = Self::source_event_id(id)?;
        let source_time_ns: i64 = i64::try_from(issued.issued_at)
            .ok()
            .and_then(|s| s.checked_mul(1_000_000_000))
            .context("issued_at timestamp overflow")?;
        let row = CommitEventRow {
            schema_version: 1,
            observer: Observer::Gate,
            kind: "point",
            source_event_id: &source_event_id,
            kitchen_id: &id.scope.kitchen,
            repo: &issued.binding.repository,
            run_id: &id.scope.run,
            attempt: issued.binding.attempt_number,
            source_time_ns,
            payload: CommitEventPayload {
                job_observation: match &observation.body {
                    // Only the verified binding supplies usage scope.
                    body @ buzz_sdk::job_events::Body::TurnUsage(_) => JobObservation::Usage {
                        body,
                        session: &issued.binding.scope.session,
                        project: &issued.binding.scope.project,
                    },
                    body => JobObservation::Plain(body),
                },
            },
        };

        let mut req = self.http.post(&self.events_url).json(&[row]);
        match &self.auth {
            OrderUpAuth::BearerTokenFile(path) => {
                let path = path.clone();
                let token = tokio::task::spawn_blocking(move || read_private_token(&path))
                    .await
                    .context("reading observer token file")??;
                let bearer = Zeroizing::new(format!("Bearer {}", token.as_str()));
                let mut header = HeaderValue::from_str(bearer.as_str())
                    .context("invalid bearer token header")?;
                header.set_sensitive(true);
                req = req.header(AUTHORIZATION, header);
            }
            OrderUpAuth::LoopbackLocal => {
                req = req.header("x-order-up-local", "1");
            }
        }

        let mut response = req
            .send()
            .await
            .context("sending job observation to Order Up")?
            .error_for_status()
            .context("Order Up rejected job observation batch")?;
        if let Some(len) = response.content_length() {
            ensure!(
                len <= MAX_REPLY_BYTES as u64,
                "Order Up event acknowledgement exceeds {MAX_REPLY_BYTES} bytes"
            );
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .context("reading Order Up event acknowledgement")?
        {
            ensure!(
                body.len().saturating_add(chunk.len()) <= MAX_REPLY_BYTES,
                "Order Up event acknowledgement exceeds {MAX_REPLY_BYTES} bytes"
            );
            body.extend_from_slice(&chunk);
        }
        let reply: BatchReply =
            serde_json::from_slice(&body).context("decoding Order Up event acknowledgement")?;
        reply.confirm(&id.scope.kitchen, &source_event_id)
    }
}

impl BatchReply {
    fn confirm(&self, kitchen: &str, source_event_id: &str) -> Result<CommitStatus> {
        let [ack] = self.events.as_slice() else {
            bail!("expected exactly one Order Up event acknowledgement");
        };
        ensure!(
            self.kitchen_id == kitchen
                && ack.source_event_id == source_event_id
                && ack.observer == Some(Observer::Gate)
                && ack.job_observation_stored,
            "Order Up did not confirm durable job_observation storage"
        );
        match &ack.status {
            EventAckStatus::Accepted => Ok(CommitStatus::Accepted),
            EventAckStatus::Duplicate => Ok(CommitStatus::Duplicate),
            EventAckStatus::Conflict => {
                bail!("Order Up did not commit job observation (status=conflict)")
            }
            EventAckStatus::Unknown(other) => {
                bail!("Order Up did not commit job observation (status={other})")
            }
        }
    }
}

/// Read an owner- or group-private secret file (`0400`, `0600`, or Kubernetes
/// `0440` Secret mount). Allows same-directory relative symlinks such as
/// kubelet's `..data/<key>` projection while refusing world-readable,
/// group-writable, or directory-escaping paths.
pub fn read_private_token(path: &Path) -> Result<Zeroizing<String>> {
    let lmeta = path
        .symlink_metadata()
        .with_context(|| format!("inspecting private credential file {}", path.display()))?;
    if lmeta.file_type().is_symlink() {
        let target = std::fs::read_link(path)
            .with_context(|| format!("reading credential symlink {}", path.display()))?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .context("credential symlink has no parent directory")?;
        let canon_parent = std::fs::canonicalize(parent)
            .with_context(|| format!("resolving parent dir {}", parent.display()))?;
        let canon_target = std::fs::canonicalize(path)
            .with_context(|| format!("resolving credential symlink {}", path.display()))?;
        ensure!(
            target.is_relative() && canon_target.starts_with(&canon_parent),
            "credential symlink {} must stay within its mount directory",
            path.display()
        );
    } else {
        ensure!(
            lmeta.is_file() && matches!(lmeta.mode() & 0o7777, 0o400 | 0o440 | 0o600),
            "credential file {} must be a regular 0400/0440/0600 file",
            path.display()
        );
    }
    let file =
        File::open(path).with_context(|| format!("opening credential file {}", path.display()))?;
    let fmeta = file
        .metadata()
        .with_context(|| format!("inspecting opened credential file {}", path.display()))?;
    let identity_ok = if lmeta.file_type().is_symlink() {
        true
    } else {
        fmeta.dev() == lmeta.dev() && fmeta.ino() == lmeta.ino() && fmeta.uid() == lmeta.uid()
    };
    ensure!(
        fmeta.is_file() && identity_ok && matches!(fmeta.mode() & 0o7777, 0o400 | 0o440 | 0o600),
        "credential file {} changed or has unsafe permissions",
        path.display()
    );
    let mut raw = Zeroizing::new(String::new());
    file.take(MAX_TOKEN_BYTES + 1)
        .read_to_string(&mut raw)
        .with_context(|| format!("reading credential file {}", path.display()))?;
    ensure!(
        raw.len() as u64 <= MAX_TOKEN_BYTES,
        "credential file {} exceeds maximum size",
        path.display()
    );
    let trimmed = Zeroizing::new(raw.trim().to_owned());
    ensure!(
        !trimmed.is_empty(),
        "credential file {} is empty",
        path.display()
    );
    Ok(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_sdk::job_events::{Body, WorkSplit};

    #[test]
    fn only_an_explicit_gate_ack_can_confirm_storage() {
        for (observer, status, stored, expected) in [
            (
                Some("gate"),
                "accepted",
                Some(true),
                Some(CommitStatus::Accepted),
            ),
            (
                Some("gate"),
                "duplicate",
                Some(true),
                Some(CommitStatus::Duplicate),
            ),
            (Some("gate"), "conflict", Some(true), None),
            (Some("gate"), "future_status", Some(true), None),
            (Some("future_observer"), "accepted", Some(true), None),
            (None, "accepted", Some(true), None),
            (Some("gate"), "accepted", None, None),
            (Some("gate"), "accepted", Some(false), None),
        ] {
            let mut event = serde_json::json!({"source_event_id": "e", "status": status});
            if let Some(name) = observer {
                event["observer"] = name.into();
            }
            if let Some(flag) = stored {
                event["job_observation_stored"] = flag.into();
            }
            let reply: BatchReply = serde_json::from_value(serde_json::json!({
                "kitchen_id": "k", "events": [event]
            }))
            .unwrap();
            assert_eq!(reply.confirm("k", "e").ok(), expected, "{reply:?}");
            assert!(reply.confirm("other", "e").is_err());
            assert!(reply.confirm("k", "other").is_err());
        }
    }

    #[test]
    fn commit_event_row_serializes_without_dom_identically() {
        let body = Body::WorkSplit(WorkSplit {
            observed_ms: 10,
            managed_ms: 20,
            idle_ms: 30,
        });
        let row = CommitEventRow {
            schema_version: 1,
            observer: Observer::Gate,
            kind: "point",
            source_event_id: "evt-1",
            kitchen_id: "k1",
            repo: "owner/repo",
            run_id: "run-1",
            attempt: 2,
            source_time_ns: 1_700_000_000_000_000_000,
            payload: CommitEventPayload {
                job_observation: super::JobObservation::Plain(&body),
            },
        };
        let actual: serde_json::Value =
            serde_json::from_slice(&serde_json::to_vec(&[row]).unwrap()).unwrap();
        let expected = serde_json::json!([{
            "schema_version": 1,
            "observer": "gate",
            "kind": "point",
            "source_event_id": "evt-1",
            "kitchen_id": "k1",
            "repo": "owner/repo",
            "run_id": "run-1",
            "attempt": 2,
            "source_time_ns": 1_700_000_000_000_000_000_i64,
            "payload": {
                "job_observation": body,
            },
        }]);
        assert_eq!(actual, expected);
    }
}
