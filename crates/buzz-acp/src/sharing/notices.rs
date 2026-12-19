//! Durable, bounded refusal notices. Store before sending, preserve the exact
//! signed event after a lost acknowledgement, and retain exhausted records.

use super::{Client, Error};
use buzz_ws_client::NostrWsConnection;
use nostr::{Event, EventId};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use std::{
    collections::HashMap,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

const MAX_FILES: usize = 32;
const MAX_ATTEMPTS: u8 = 8;
const MAX_BYTES: u64 = 4096;
const STAGING_PREFIX: &str = ".tmp";

#[derive(Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Phase {
    Pending,
    #[default]
    Ready,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ReservationError {
    #[error("handoff completion capacity is full; retry this task")]
    Full,
    #[error("handoff completion storage is unavailable; retry this task")]
    Storage,
    #[error("handoff completion is pending recovery; retry this task")]
    Recovering,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Notice {
    pub trigger: EventId,
    #[serde(default)]
    pub phase: Phase,
    #[serde(default)]
    pub lookup_failures: u8,
    #[serde(default)]
    pub completion: bool,
    pub event: Event,
    pub attempts: u8,
    pub next_try: u64,
}

// Both owners suppress publication. Only an explicitly requeued handoff
// can be reclaimed by the queue sweep. Restart drops all live ownership.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Owner {
    Running,
    Requeued,
}

pub(super) struct Outbox {
    directory: PathBuf,
    owners: HashMap<EventId, Owner>,
    cursor: usize,
}

impl Outbox {
    pub fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            owners: HashMap::new(),
            cursor: 0,
        }
    }

    pub(super) fn wake_receipt_path(&self) -> PathBuf {
        self.directory.with_extension("wake-receipts.json")
    }

    fn files(&self) -> Result<Vec<PathBuf>, Error> {
        if !self.directory.exists() {
            return Ok(Vec::new());
        }
        let mut files = Vec::new();
        for entry in fs::read_dir(&self.directory).map_err(|_| Error)? {
            let entry = entry.map_err(|_| Error)?;
            if !entry.file_type().map_err(|_| Error)?.is_file() {
                return Err(Error);
            }
            // A crash before persist can leave a partial or fully signed
            // staging file. Only committed records consume outbox capacity.
            // Do not unlink staging files that another writer may still own.
            if entry
                .file_name()
                .as_encoded_bytes()
                .starts_with(STAGING_PREFIX.as_bytes())
            {
                continue;
            }
            if files.len() == MAX_FILES {
                return Err(Error);
            }
            files.push(entry.path());
        }
        files.sort();
        Ok(files)
    }

    pub fn reserve(&self, trigger: EventId, event: Event) -> Result<(), Error> {
        self.reserve_kind(trigger, event, false)
    }

    pub fn reserve_completion(
        &mut self,
        trigger: EventId,
        event: Event,
    ) -> Result<(), ReservationError> {
        let path = self.directory.join(format!("{trigger}.json"));
        if let Some(owner) = self.owners.get_mut(&trigger) {
            *owner = Owner::Running;
            return Ok(());
        }
        if path.try_exists().map_err(|_| ReservationError::Storage)? {
            return Err(ReservationError::Recovering);
        }
        fs::create_dir_all(&self.directory).map_err(|_| ReservationError::Storage)?;
        if self.files().map_err(|_| ReservationError::Storage)?.len() >= MAX_FILES {
            return Err(ReservationError::Full);
        }
        self.reserve_kind(trigger, event, true)
            .map_err(|_| ReservationError::Storage)?;
        self.owners.insert(trigger, Owner::Running);
        Ok(())
    }

    pub fn release_completion(&mut self, trigger: EventId, event: Event) -> Result<(), Error> {
        if self.owners.remove(&trigger).is_none() {
            return Ok(());
        }
        let path = self.directory.join(format!("{trigger}.json"));
        // Remove the live lease even if updating the record fails. The original
        // signed fallback stays recoverable on disk and may be reconciled.
        let mut notice = self.load(&path)?;
        notice.phase = Phase::Ready;
        notice.event = event;
        self.save(&path, &notice, false)
    }

    pub fn mark_queued(&mut self, ids: &[EventId]) {
        for id in ids {
            if let Some(owner) = self.owners.get_mut(id) {
                *owner = Owner::Requeued;
            }
        }
    }

    pub fn recover_abandoned(&mut self, retained: impl Fn(EventId) -> bool) -> Result<(), Error> {
        let abandoned: Vec<_> = self
            .owners
            .iter()
            .filter_map(|(&id, &owner)| (owner == Owner::Requeued && !retained(id)).then_some(id))
            .collect();
        for trigger in abandoned {
            let path = self.directory.join(format!("{trigger}.json"));
            let notice = self.load(&path)?;
            self.release_completion(trigger, notice.event)?;
        }
        Ok(())
    }

    fn reserve_kind(&self, trigger: EventId, event: Event, completion: bool) -> Result<(), Error> {
        fs::create_dir_all(&self.directory).map_err(|_| Error)?;
        let path = self.directory.join(format!("{trigger}.json"));
        if let Ok(metadata) = fs::symlink_metadata(&path) {
            return if metadata.file_type().is_file() {
                Ok(())
            } else {
                Err(Error)
            };
        }
        if self.files()?.len() >= MAX_FILES {
            return Err(Error);
        }
        let notice = Notice {
            trigger,
            phase: if completion {
                Phase::Pending
            } else {
                Phase::Ready
            },
            lookup_failures: 0,
            completion,
            event,
            attempts: 0,
            next_try: 0,
        };
        self.save(&path, &notice, true)
    }

    pub fn next(&mut self, now: u64) -> Result<Option<DueNotice<'_>>, Error> {
        let files = self.files()?;
        let count = files.len();
        for offset in 0..count {
            let index = (self.cursor + offset) % count;
            let path = &files[index];
            let notice = self.load(path)?;
            if self.owners.contains_key(&notice.trigger) {
                continue;
            }
            if (notice.completion || notice.attempts < MAX_ATTEMPTS) && notice.next_try <= now {
                self.cursor = (index + 1) % count;
                return Ok(Some(DueNotice {
                    outbox: self,
                    path: path.clone(),
                    notice,
                    now,
                }));
            }
        }
        Ok(None)
    }

    fn load(&self, path: &Path) -> Result<Notice, Error> {
        let mut bytes = Vec::new();
        fs::File::open(path)
            .map_err(|_| Error)?
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| Error)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(Error);
        }
        let notice: Notice = serde_json::from_slice(&bytes).map_err(|_| Error)?;
        if path.file_name().and_then(|s| s.to_str()) != Some(&format!("{}.json", notice.trigger)) {
            return Err(Error);
        }
        Ok(notice)
    }

    fn lookup_retry(&self, path: &Path, notice: &mut Notice, now: u64) -> Result<(), Error> {
        notice.lookup_failures = notice.lookup_failures.saturating_add(1);
        notice.next_try = now.saturating_add((5u64 << notice.lookup_failures.min(4)).min(60));
        self.save(path, notice, false)
    }

    fn attempt(&self, path: &Path, notice: &mut Notice, now: u64) -> Result<(), Error> {
        notice.phase = Phase::Ready;
        notice.lookup_failures = 0;
        notice.attempts = notice.attempts.saturating_add(1);
        notice.next_try = now.saturating_add((5u64 << notice.attempts.min(4)).min(60));
        self.save(path, notice, false)
    }

    fn complete(&self, path: &Path) -> Result<(), Error> {
        fs::remove_file(path).map_err(|_| Error)?;
        #[cfg(unix)]
        fs::File::open(&self.directory)
            .map_err(|_| Error)?
            .sync_all()
            .map_err(|_| Error)?;
        Ok(())
    }

    fn save(&self, path: &Path, notice: &Notice, create: bool) -> Result<(), Error> {
        let data = serde_json::to_vec(notice).map_err(|_| Error)?;
        if data.len() as u64 > MAX_BYTES {
            return Err(Error);
        }
        let mut file = tempfile::Builder::new()
            .prefix(STAGING_PREFIX)
            .tempfile_in(&self.directory)
            .map_err(|_| Error)?;
        file.write_all(&data).map_err(|_| Error)?;
        file.as_file().sync_all().map_err(|_| Error)?;
        if create {
            if let Err(error) = file.persist_noclobber(path) {
                if error.error.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(Error);
                }
            }
        } else {
            file.persist(path).map_err(|_| Error)?;
        }
        #[cfg(unix)]
        fs::File::open(&self.directory)
            .map_err(|_| Error)?
            .sync_all()
            .map_err(|_| Error)?;
        Ok(())
    }
}

/// A due record can still require reconciliation with the relay.
pub(super) struct DueNotice<'a> {
    outbox: &'a mut Outbox,
    path: PathBuf,
    notice: Notice,
    now: u64,
}

impl<'a> DueNotice<'a> {
    #[cfg(test)]
    pub(super) fn record(&self) -> &Notice {
        &self.notice
    }

    pub(super) fn retire(self) -> Result<(), Error> {
        self.outbox.complete(&self.path)
    }

    pub(super) async fn prepare(
        mut self,
        client: &'a Client,
    ) -> Result<Option<Publication<'a>>, Error> {
        let notice = &mut self.notice;
        if notice.event.pubkey != client.keys.public_key()
            || notice.event.verify().is_err()
            || !notice
                .event
                .tags
                .iter()
                .any(|t| t.as_slice() == ["h", &client.scope.channel.to_string()])
            || !notice
                .event
                .tags
                .iter()
                .any(|t| t.as_slice() == ["e", &client.scope.root.to_hex(), "", "root"])
            || (!notice.completion
                && notice
                    .event
                    .tags
                    .iter()
                    .any(|t| t.as_slice().first().map(String::as_str) == Some("p")))
            || (notice.completion && !client.valid_completion(notice.trigger, &notice.event))
        {
            return Err(Error);
        }
        if notice.completion {
            match client.completion_needed(&notice.event).await {
                Ok(false) => {
                    self.retire()?;
                    return Ok(None);
                }
                Ok(true) if notice.attempts < MAX_ATTEMPTS => {}
                result => {
                    if result.is_err() {
                        tracing::warn!(
                            code = "handoff_completion_lookup_retry",
                            category = "transport",
                            "handoff completion retained until return status can be established"
                        );
                    }
                    self.outbox.lookup_retry(&self.path, notice, self.now)?;
                    return Ok(None);
                }
            }
        }
        self.outbox.attempt(&self.path, notice, self.now)?;
        Ok(Some(Publication {
            path: self.path,
            event: self.notice.event,
            outbox: self.outbox,
            client,
        }))
    }
}

/// Only a validated notice with a durably recorded attempt can be sent.
/// Retain the outbox lock until the relay confirms or the attempt times out.
pub(super) struct Publication<'a> {
    path: PathBuf,
    event: Event,
    outbox: &'a mut Outbox,
    client: &'a Client,
}

impl Publication<'_> {
    pub(super) async fn send(self) -> Result<(), Error> {
        let delivered = tokio::time::timeout(Duration::from_secs(10), async {
            let auth = buzz_sdk::nip_oa::parse_auth_tag(&self.client.auth).map_err(|_| Error)?;
            let mut connection = NostrWsConnection::connect_authenticated(
                &self.client.relay,
                &self.client.keys,
                Some(&auth),
            )
            .await
            .map_err(|_| Error)?;
            if connection
                .send_event(self.event)
                .await
                .map_err(|_| Error)?
                .accepted
            {
                Ok(())
            } else {
                Err(Error)
            }
        })
        .await;
        if matches!(delivered, Ok(Ok(()))) {
            self.outbox.complete(&self.path)?;
        } else {
            tracing::warn!("shared task notice retained for bounded delivery retry");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind};
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn handoff_ownership_survives_reordering_and_restart(
            actions in prop::collection::vec(0u8..6, 1..32)
        ) {
            let dir = tempfile::tempdir().unwrap();
            let mut outbox = Outbox::new(dir.path().into());
            let signed = EventBuilder::new(Kind::Custom(9), "fallback")
                .sign_with_keys(&Keys::generate()).unwrap();
            let id = signed.id;
            outbox.reserve_completion(id, signed.clone()).unwrap();
            let mut live = true;
            let mut queued = false;
            for action in actions {
                match action {
                    0 => {
                        outbox.mark_queued(&[id]);
                        queued = live;
                    }
                    1 => {
                        let result = outbox.reserve_completion(id, signed.clone());
                        if live {
                            prop_assert!(result.is_ok());
                        } else {
                            prop_assert!(matches!(result, Err(ReservationError::Recovering)));
                        }
                        queued = false;
                    }
                    2 | 3 => {
                        let retained = action == 2;
                        outbox.recover_abandoned(|_| retained).unwrap();
                        if queued && !retained {
                            live = false;
                        }
                    }
                    4 => {
                        outbox.release_completion(id, signed.clone()).unwrap();
                        live = false;
                    }
                    _ => {
                        outbox = Outbox::new(dir.path().into());
                        live = false;
                    }
                }
                let due = outbox.next(0).unwrap();
                prop_assert_eq!(due.is_none(), live);
                if let Some(due) = due {
                    let notice = due.record();
                    prop_assert_eq!(&notice.event, &signed);
                    prop_assert_eq!(notice.attempts, 0);
                }
            }
        }
    }
}
