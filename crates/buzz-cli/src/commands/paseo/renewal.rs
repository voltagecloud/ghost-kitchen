//! Personal-host journal for owner-signed, revision-checked gateway renewal.

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::PathBuf,
};

use buzz_sdk::gateway::{self, RenewalError};
use nostr::{Event, PublicKey, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{Manager, PROFILE_BUDGET};
use crate::{client::BuzzClient, error::CliError};

const RENEW_BEFORE_SECS: u64 = 14 * 24 * 60 * 60;
// Bound recovery across repeated unresolved renewals and setup attempts.
const MAX_ALTERNATE_REVISIONS: usize = 4;
const MAX_JOURNAL_BYTES: u64 = 32 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Retained {
    owner: PublicKey,
    relay: String,
    manager: PublicKey,
    gateway: PublicKey,
    anchor: Event,
    alternate_revisions: Vec<Event>,
    pending: Option<Event>,
    #[serde(default)]
    next_predecessor: usize,
    #[serde(default)]
    next_confirmation: usize,
    #[serde(default = "unconfirmed_enrollment")]
    enrollment_pending: bool,
}

// Earlier journal schemas cannot establish that enrollment publication completed.
fn unconfirmed_enrollment() -> bool {
    true
}

pub(super) struct Journal {
    path: PathBuf,
    _lock: File,
}

impl Journal {
    pub(super) fn open() -> Result<Self, CliError> {
        let directory = dirs::config_dir().ok_or_else(journal_error)?.join("buzz");
        fs::create_dir_all(&directory).map_err(|_| journal_error())?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let lock = options
            .open(directory.join("paseo-gateway-renewal.lock"))
            .map_err(|_| journal_error())?;
        fs2::FileExt::try_lock_exclusive(&lock).map_err(|_| {
            CliError::Conflict("another gateway enrollment or renewal is running".into())
        })?;
        Ok(Self {
            path: directory.join("paseo-gateway-renewal-v1.json"),
            _lock: lock,
        })
    }

    pub(super) fn enroll(
        &self,
        client: &BuzzClient,
        manager: &Manager,
        anchor: &Event,
    ) -> Result<(), CliError> {
        let owner = client.keys().public_key();
        let (delegation, _) = gateway::Delegation::parse(anchor).map_err(|_| journal_error())?;
        gateway::retained_expiry(owner, delegation.gateway, anchor).map_err(|_| journal_error())?;
        let mut alternate_revisions = Vec::new();
        if let Ok(previous) = self.load() {
            if previous.owner == owner
                && previous.relay == manager.relay
                && previous.manager == manager.manager
                && previous.gateway == delegation.gateway
            {
                alternate_revisions = previous.alternate_revisions;
                alternate_revisions.push(previous.anchor);
                alternate_revisions.extend(previous.pending);
                alternate_revisions.retain(|event| event.id != anchor.id);
                alternate_revisions.sort_by_key(|event| event.id);
                alternate_revisions.dedup_by_key(|event| event.id);
            }
        }
        // Explicit setup can recover even when automatic renewal exhausted
        // its retained revisions. Keep the oldest and most recent candidates
        // until setup confirms the new anchor.
        if alternate_revisions.len() > MAX_ALTERNATE_REVISIONS {
            alternate_revisions.sort_by_key(|event| event.created_at);
            let excess = alternate_revisions.len() - MAX_ALTERNATE_REVISIONS;
            alternate_revisions.drain(1..=excess);
        }
        self.save(&Retained {
            owner,
            relay: manager.relay.clone(),
            manager: manager.manager,
            gateway: delegation.gateway,
            anchor: anchor.clone(),
            alternate_revisions,
            pending: None,
            next_predecessor: 0,
            next_confirmation: 0,
            enrollment_pending: true,
        })
    }

    pub(super) fn confirm_enrollment(&self) -> Result<(), CliError> {
        let mut retained = self.load()?;
        retained.alternate_revisions.clear();
        retained.enrollment_pending = false;
        retained.next_confirmation = 0;
        self.save(&retained)
    }

    fn load(&self) -> Result<Retained, CliError> {
        let mut bytes = Vec::new();
        File::open(&self.path)
            .and_then(|file| file.take(MAX_JOURNAL_BYTES + 1).read_to_end(&mut bytes))
            .map_err(|_| journal_error())?;
        if bytes.len() as u64 > MAX_JOURNAL_BYTES {
            return Err(journal_error());
        }
        serde_json::from_slice(&bytes).map_err(|_| journal_error())
    }

    fn save(&self, retained: &Retained) -> Result<(), CliError> {
        let parent = self.path.parent().ok_or_else(journal_error)?;
        let bytes = serde_json::to_vec(retained).map_err(|_| journal_error())?;
        if bytes.len() as u64 > MAX_JOURNAL_BYTES {
            return Err(journal_error());
        }
        let mut temporary = tempfile::NamedTempFile::new_in(parent).map_err(|_| journal_error())?;
        temporary.write_all(&bytes).map_err(|_| journal_error())?;
        temporary
            .as_file()
            .sync_all()
            .map_err(|_| journal_error())?;
        temporary.persist(&self.path).map_err(|_| journal_error())?;
        File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|_| journal_error())
    }
}

fn journal_error() -> CliError {
    CliError::Other("the personal host's retained gateway renewal journal is unavailable".into())
}

pub(super) async fn check(client: &BuzzClient, manager: &Manager) -> Result<(), CliError> {
    let journal = Journal::open()?;
    check_with_journal(client, manager, &journal).await
}

async fn check_with_journal(
    client: &BuzzClient,
    manager: &Manager,
    journal: &Journal,
) -> Result<(), CliError> {
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        check_inner(client, manager, journal),
    )
    .await
    .unwrap_or_else(|_| {
        Err(CliError::Conflict(
            "gateway renewal deadline reached; retained progress will resume".into(),
        ))
    });
    if result.is_err() {
        if let Ok(retained) = journal.load() {
            if let Some(expiry) = retry_expiry(client, manager, &retained) {
                println!("{}", json!({"status": "retry_due", "expires_at": expiry}));
            }
        }
    }
    result
}

// Retry conservatively while any signed revision could still be canonical.
fn retry_expiry(client: &BuzzClient, manager: &Manager, retained: &Retained) -> Option<u64> {
    if retained.owner != client.keys().public_key()
        || retained.relay != manager.relay
        || retained.manager != manager.manager
    {
        return None;
    }
    [&retained.anchor]
        .into_iter()
        .chain(retained.alternate_revisions.iter())
        .chain(retained.pending.iter())
        .filter_map(|event| gateway::retained_expiry(retained.owner, retained.gateway, event).ok())
        .min()
}

async fn check_inner(
    client: &BuzzClient,
    manager: &Manager,
    journal: &Journal,
) -> Result<(), CliError> {
    let mut retained = journal.load()?;
    if retained.owner != client.keys().public_key()
        || retained.relay != manager.relay
        || retained.manager != manager.manager
    {
        return Err(CliError::Conflict(
            "the retained gateway enrollment belongs to another Buzz target or owner".into(),
        ));
    }
    let expiry = gateway::retained_expiry(retained.owner, retained.gateway, &retained.anchor)
        .map_err(|_| journal_error())?;
    let now = Timestamp::now().as_secs();
    if !retained.enrollment_pending
        && retained.pending.is_none()
        && retained.alternate_revisions.is_empty()
        && expiry > now.saturating_add(RENEW_BEFORE_SECS)
    {
        println!("{}", json!({"status": "not_due", "expires_at": expiry}));
        return Ok(());
    }

    // An authenticated reply from this manager must still bind the original gateway.
    let profile = manager
        .call(buzz_session_control::Op::Profile, json!({}), PROFILE_BUDGET)
        .await?;
    let (public, _) = super::pairing(&profile)?;
    if public["gateway_pubkey"].as_str() != Some(retained.gateway.to_hex().as_str()) {
        return Err(CliError::Conflict(
            "the enrolled Paseo gateway changed".into(),
        ));
    }

    if retained.enrollment_pending {
        // A failed explicit setup is not permission to renew a different retained
        // grant. Confirm that exact setup anchor before automatic maintenance.
        gateway::confirm_renewal(&manager.relay, client.keys(), retained.gateway, &retained.anchor)
            .await.map_err(|_| CliError::Conflict("gateway setup is unconfirmed; retry explicit Ghost Kitchen Setup if its grant was not published".into()))?;
        retained.enrollment_pending = false;
        retained.pending = None;
        retained.alternate_revisions.clear();
        retained.next_predecessor = 0;
        retained.next_confirmation = 0;
        journal.save(&retained)?;
        if expiry > Timestamp::now().as_secs().saturating_add(RENEW_BEFORE_SECS) {
            println!("{}", json!({"status":"not_due", "expires_at":expiry}));
            return Ok(());
        }
    }
    for _ in 0..2 {
        let expiry = renew_due(client, &manager.relay, journal, retained).await?;
        if expiry > Timestamp::now().as_secs().saturating_add(RENEW_BEFORE_SECS) {
            println!("{}", json!({"status": "renewed", "expires_at": expiry}));
            return Ok(());
        }
        retained = journal.load()?;
    }
    Err(CliError::Conflict(
        "the confirmed gateway grant is still due for renewal".into(),
    ))
}

async fn renew_due(
    client: &BuzzClient,
    relay: &str,
    journal: &Journal,
    retained: Retained,
) -> Result<u64, CliError> {
    renew_due_at(client, relay, journal, retained, Timestamp::now().as_secs()).await
}

async fn renew_due_at(
    client: &BuzzClient,
    relay: &str,
    journal: &Journal,
    mut retained: Retained,
    now: u64,
) -> Result<u64, CliError> {
    let latest_issue = now.saturating_add(gateway::MAX_FUTURE_SKEW_SECS);
    if let Some(candidate) = &retained.pending {
        let expiry = gateway::retained_expiry(retained.owner, retained.gateway, candidate)
            .map_err(|_| journal_error())?;
        let newer_predecessor = retained
            .alternate_revisions
            .iter()
            .chain([&retained.anchor])
            .any(|previous| {
                previous.created_at >= candidate.created_at
                    && previous.created_at.as_secs() < latest_issue
            });
        if expiry <= now || candidate.created_at.as_secs() > latest_issue || newer_predecessor {
            if retained.alternate_revisions.len() >= MAX_ALTERNATE_REVISIONS {
                if !promote_confirmed_revision(client, relay, journal, &mut retained, now).await? {
                    return Err(CliError::Conflict(
                        "retained gateway revisions remain unconfirmed; recovery will retry".into(),
                    ));
                }
                let expiry =
                    gateway::retained_expiry(retained.owner, retained.gateway, &retained.anchor)
                        .map_err(|_| journal_error())?;
                if expiry > now.saturating_add(RENEW_BEFORE_SECS) {
                    return Ok(expiry);
                }
            } else {
                // Preserve uncertain candidates. A corrected candidate may use only
                // an eligible retained predecessor, never overwrite an unknown head.
                retained
                    .alternate_revisions
                    .push(retained.pending.take().ok_or_else(journal_error)?);
            }
        }
    }
    if retained.pending.is_none() {
        let latest = retained
            .alternate_revisions
            .iter()
            .chain([&retained.anchor])
            .filter(|previous| previous.created_at.as_secs() < latest_issue)
            .max_by_key(|event| event.created_at)
            .ok_or_else(|| {
                CliError::Conflict("no retained gateway predecessor fits the owner clock".into())
            })?;
        let candidate = gateway::sign_renewal(client.keys(), retained.gateway, latest, now)
            .map_err(|error| CliError::Conflict(error.to_string()))?;
        retained.pending = Some(candidate);
        retained.next_predecessor = 0;
        retained.next_confirmation = 0;
        journal.save(&retained)?;
    }
    let candidate = retained.pending.clone().ok_or_else(journal_error)?;
    let expiry = gateway::retained_expiry(retained.owner, retained.gateway, &candidate)
        .map_err(|_| journal_error())?;
    confirm_candidate(client, relay, journal, &mut retained, &candidate).await?;
    retained.anchor = candidate;
    retained.enrollment_pending = false;
    retained.pending = None;
    retained.next_predecessor = 0;
    retained.next_confirmation = 0;
    retained.alternate_revisions.clear();
    journal.save(&retained)?;
    Ok(expiry)
}

// At capacity, only a retained signed candidate confirmed by the locked
// authority can resolve uncertainty and free journal slots. No query adopts
// an unrelated head. A durable cursor prevents a slow reply starving others.
async fn promote_confirmed_revision(
    client: &BuzzClient,
    relay: &str,
    journal: &Journal,
    retained: &mut Retained,
    now: u64,
) -> Result<bool, CliError> {
    let mut candidates: Vec<_> = [&retained.anchor]
        .into_iter()
        .chain(retained.alternate_revisions.iter())
        .chain(retained.pending.iter())
        .filter(|head| {
            head.created_at.as_secs() <= now.saturating_add(gateway::MAX_FUTURE_SKEW_SECS)
                && gateway::retained_expiry(retained.owner, retained.gateway, head).is_ok()
        })
        .cloned()
        .collect();
    candidates.sort_by_key(|head| (std::cmp::Reverse(head.created_at), head.id));
    candidates.dedup_by_key(|head| head.id);
    for _ in 0..candidates.len() {
        let index = retained.next_confirmation % candidates.len();
        let candidate = &candidates[index];
        retained.next_confirmation = (index + 1) % candidates.len();
        journal.save(retained)?;
        match gateway::confirm_renewal(relay, client.keys(), retained.gateway, candidate).await {
            Ok(()) => {
                retained.anchor = candidate.clone();
                retained.enrollment_pending = false;
                retained.pending = None;
                retained.alternate_revisions.clear();
                retained.next_predecessor = 0;
                retained.next_confirmation = 0;
                journal.save(retained)?;
                return Ok(true);
            }
            Err(RenewalError::RevisionConflict) => {}
            Err(RenewalError::Unconfirmed) => return Ok(false),
            Err(RenewalError::Refused) => {
                return Err(CliError::Conflict(
                    "the relay refused retained gateway confirmation".into(),
                ))
            }
        }
    }
    Ok(false)
}

async fn confirm_candidate(
    client: &BuzzClient,
    relay: &str,
    journal: &Journal,
    retained: &mut Retained,
    candidate: &Event,
) -> Result<(), CliError> {
    if retained.alternate_revisions.len() > MAX_ALTERNATE_REVISIONS {
        return Err(journal_error());
    }
    // Confirmation uses the authority's all-row predicate, never an expiry-filtered query.
    match gateway::confirm_renewal(relay, client.keys(), retained.gateway, candidate).await {
        Ok(()) => return Ok(()),
        Err(RenewalError::Refused) => {
            return Err(CliError::Conflict(
                "the relay refused guarded gateway confirmation".into(),
            ))
        }
        Err(_) => {}
    }
    let predecessors: Vec<_> = [&retained.anchor]
        .into_iter()
        .chain(retained.alternate_revisions.iter().rev())
        .filter(|previous| previous.created_at < candidate.created_at)
        .cloned()
        .collect();
    if retained.next_predecessor >= predecessors.len() {
        return Err(journal_error());
    }
    for _ in 0..predecessors.len() {
        let expected = &predecessors[retained.next_predecessor];
        // Advance durably before a request can consume the shared watchdog budget.
        retained.next_predecessor = (retained.next_predecessor + 1) % predecessors.len();
        journal.save(retained)?;
        match gateway::submit_renewal(relay, client.keys(), retained.gateway, expected, candidate)
            .await
        {
            Ok(()) => return Ok(()),
            Err(RenewalError::Refused) => {
                return Err(CliError::Conflict(
                    "the relay refused guarded gateway renewal".into(),
                ))
            }
            Err(RenewalError::RevisionConflict) => {}
            Err(RenewalError::Unconfirmed) => break,
        }
    }
    Err(CliError::Conflict(
        "the signed gateway renewal candidate is unconfirmed; retained progress will resume".into(),
    ))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod binding_tests;
