//! Invites: add a person to a channel together with their live, bound
//! gateways, and keep every later change to the person in step with them.
//!
//! A gateway counts only when both halves of the two-sided binding hold: the
//! invitee's own live kind 30181 head names it, and the gateway's own newest
//! kind 0 names the invitee (`buzz-gateway`, see
//! [`buzz_sdk::gateway::profile_gateway_owner`]). Heads that other keys sign
//! are never read. A gateway joins as a member, never as an admin.
//!
//! The host keeps an invite log of the gateway keys an invite added for each
//! person in each channel. Removal and demotion act only on those keys. The
//! log records an intent before each write, so a crash between the write and
//! the re-read leaves a record the next run prunes or keeps. A restriction
//! changes the gateways first, then the person; a grant of access changes the
//! person first. Success needs a strong re-read that shows the target state;
//! anything else stays pending in the log and `converge` retries it.

use std::{fs, path::PathBuf};

use buzz_core::{channel::MemberRole, kind::KIND_AGENT_GATEWAY_DELEGATION};
use buzz_sdk::gateway::{self, Delegation, MAX_LIVE_GATEWAYS};
use nostr::{Event, PublicKey, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use super::channel_agents::{events, strong};
use super::channel_members::{
    delegated_change, load, newest_profiles, plan, plan_delegated, refusal, Acting, Desired,
    Reason, Snapshot, Write,
};
use crate::{client::BuzzClient, error::CliError};

/// Why a gateway of the invitee was not added, or what happened to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Status {
    Added,
    AlreadyMember,
    /// The invitee has no live kind 30181 head.
    NoLiveGrant,
    /// The head names the key but the key's own profile does not name the
    /// invitee.
    Unbound,
    Expired,
    Revoked,
    /// Channel policy or role rules refuse the gateway.
    Policy,
    /// The relay could not be reached; retry.
    Unavailable,
    /// The write was accepted but the re-read does not show it; retry.
    Unconfirmed,
}

impl Status {
    /// Whether the invite should be retried rather than reported as final.
    fn retryable(self) -> bool {
        matches!(self, Self::Unavailable | Self::Unconfirmed)
    }
}

/// The gateways named by `invitee`'s newest heads, each judged at `now`:
/// `Ok` for a live, bound one, otherwise why it is skipped. A head the
/// invitee signed that does not parse counts as revoked (fail closed).
pub(super) fn classify_gateways(
    invitee: PublicKey,
    heads: &[Event],
    profiles: &[Event],
    now: u64,
) -> Vec<(PublicKey, Result<(), Status>)> {
    let mut newest: std::collections::BTreeMap<String, &Event> = Default::default();
    for head in heads {
        if head.pubkey != invitee {
            continue;
        }
        let (Some(rank), Some(coordinate)) = (gateway::head_order(head), head.tags.identifier())
        else {
            continue;
        };
        let replace = newest
            .get(coordinate)
            .and_then(|current| gateway::head_order(current))
            .is_none_or(|current| rank > current);
        if replace {
            newest.insert(coordinate.to_owned(), head);
        }
    }
    let profiles = newest_profiles(profiles.to_vec());
    let mut judged: Vec<(u64, PublicKey, Result<(), Status>)> = Vec::new();
    for head in newest.values() {
        let Ok((delegation, _)) = Delegation::parse(head) else {
            continue;
        };
        let key = delegation.gateway;
        if key == invitee {
            continue;
        }
        let verdict = if gateway::live(head, invitee, key, now).is_some() {
            match profiles.get(&key) {
                Some(profile) if gateway::profile_gateway_owner(profile) == Some(invitee) => Ok(()),
                _ => Err(Status::Unbound),
            }
        } else if delegation.enabled {
            Err(Status::Expired)
        } else {
            Err(Status::Revoked)
        };
        judged.push((head.created_at.as_secs(), key, verdict));
    }
    judged.sort_by_key(|(created, key, _)| (std::cmp::Reverse(*created), key.to_hex()));
    // Consumers act on at most MAX_LIVE_GATEWAYS; the rest wait for policy.
    let mut bound = 0;
    judged
        .into_iter()
        .map(|(_, key, verdict)| {
            if verdict.is_ok() {
                bound += 1;
                if bound > MAX_LIVE_GATEWAYS {
                    return (key, Err(Status::Policy));
                }
            }
            (key, verdict)
        })
        .collect()
}

/// The skip a refused gateway write or plan becomes.
fn skip_for(reason: Reason) -> Status {
    match reason {
        Reason::StateUnknown | Reason::Unavailable => Status::Unavailable,
        Reason::Unconfirmed => Status::Unconfirmed,
        _ => Status::Policy,
    }
}

/// The write that brings `gateway` to `target` (`None` removes it), `None`
/// when it is there already. A gateway is never admin, so the only roles are
/// member and absent.
pub(super) fn plan_gateway(
    snapshot: &Snapshot,
    channel: Uuid,
    gateway: &PublicKey,
    target: Option<MemberRole>,
) -> Result<Option<Write>, Reason> {
    let view = snapshot
        .channels
        .iter()
        .find(|view| view.channel.id == channel)
        .ok_or(Reason::IneligibleChannel)?;
    if view.channel.archived {
        return Err(Reason::ChannelArchived);
    }
    if *gateway == snapshot.owner {
        return Err(Reason::OwnKey);
    }
    let current = snapshot
        .role(channel, gateway)
        .ok_or(Reason::StateUnknown)?;
    if current == target {
        return Ok(None);
    }
    // A guest target stays a guest target: only the owner's own key assigns
    // it, so a delegated plan refuses it rather than adding a poster.
    let desired = match target {
        None => Desired::Absent,
        Some(MemberRole::Guest) => Desired::Guest,
        Some(_) => Desired::Member,
    };
    match (current, target) {
        (Some(MemberRole::Owner), _) => Err(Reason::OwnerRole),
        (Some(MemberRole::Bot), _) => Err(Reason::NotAPerson),
        (None, None) => Ok(None),
        _ => match snapshot.acting {
            Acting::Gateway(permissions) => {
                plan_delegated(snapshot, channel, gateway, permissions, current, desired)
            }
            Acting::Owner => match target {
                None => Ok(Some(Write::Remove)),
                Some(role) => match &snapshot.community {
                    None => Err(Reason::CommunityUnknown),
                    Some(community) if current.is_none() && !community.contains(gateway) => {
                        Err(Reason::NotCommunityMember)
                    }
                    Some(_) => Ok(Some(Write::Put(role))),
                },
            },
        },
    }
}

/// The role a gateway follows its person to: never admin, gone when the
/// person is gone.
pub(super) fn gateway_target(desired: Desired) -> Option<MemberRole> {
    match desired {
        Desired::Absent => None,
        // A guest's gateways read for them and never post.
        Desired::Guest => Some(MemberRole::Guest),
        Desired::Member | Desired::Admin => Some(MemberRole::Member),
    }
}

/// Whether moving a person to `desired` restricts them: gateways change
/// first. A grant of access changes the person first.
pub(super) fn restricts(current: Option<MemberRole>, desired: Desired) -> bool {
    match (current, desired) {
        (None, _) => false,
        (Some(_), Desired::Absent) => true,
        (Some(MemberRole::Guest), _) => false,
        // To guest removes posting: gateways become guests first.
        (Some(_), Desired::Guest) => true,
        // Admin to member narrows the person; their gateways are already
        // members, so this changes nothing for them.
        (Some(MemberRole::Admin), Desired::Member) => true,
        _ => false,
    }
}

/// Send one planned write for a gateway key.
pub(super) async fn send(
    client: &BuzzClient,
    snapshot: &Snapshot,
    channel: Uuid,
    key: PublicKey,
    write: Write,
) -> Result<(), CliError> {
    match snapshot.acting {
        Acting::Gateway(_) => {
            let current = snapshot.role(channel, &key).flatten();
            super::delegated::send_member_change(
                client,
                snapshot.owner,
                channel,
                key,
                delegated_change(current, write),
            )
            .await
        }
        Acting::Owner => match write {
            Write::Put(role) => {
                super::channels::put_member(client, channel, &key.to_hex(), role).await
            }
            Write::Remove => super::channels::remove_member(client, channel, &key.to_hex()).await,
        },
    }
}

/// Unfinished invite or removal work persisted in the invite log for `converge`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum InvitePendingState {
    #[default]
    None,
    /// An invite left a retryable gateway outcome.
    Invited,
    /// A removal or restriction of the person is not yet confirmed for every
    /// gateway.
    Removing,
    /// A new invite was logged while a prior removal was still pending (before
    /// the person add was confirmed). Removal still takes precedence on crash
    /// recovery so recorded gateways are not stranded if the person add never
    /// landed.
    RemovingAndInvited,
}

impl InvitePendingState {
    pub(super) const fn is_pending(self) -> bool {
        !matches!(self, Self::None)
    }

    pub(super) const fn is_invited(self) -> bool {
        matches!(self, Self::Invited)
    }

    /// Transition when recording invite intent before the person write lands.
    /// Preserves an existing pending removal until the person write succeeds.
    pub(super) const fn with_invite_started(self) -> Self {
        match self {
            Self::None | Self::Invited => Self::Invited,
            Self::Removing | Self::RemovingAndInvited => Self::RemovingAndInvited,
        }
    }

    /// Decode legacy v1 invite-log flags without losing an overlapping removal.
    pub(super) const fn from_legacy_flags(pending_remove: bool, invite_pending: bool) -> Self {
        match (pending_remove, invite_pending) {
            (false, false) => Self::None,
            (false, true) => Self::Invited,
            (true, false) => Self::Removing,
            (true, true) => Self::RemovingAndInvited,
        }
    }

    pub(super) const fn to_legacy_flags(self) -> (bool, bool) {
        match self {
            Self::None => (false, false),
            Self::Invited => (false, true),
            Self::Removing => (true, false),
            Self::RemovingAndInvited => (true, true),
        }
    }
}

/// What the host recorded for one person in one channel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "WireEntry", into = "WireEntry")]
pub(super) struct Entry {
    pub channel: Uuid,
    pub person: PublicKey,
    /// Gateway keys an invite added (or intended to add) for the person.
    pub gateways: Vec<PublicKey>,
    /// Unfinished invite or removal work for `converge`.
    pub pending: InvitePendingState,
}

#[derive(Serialize, Deserialize)]
struct WireEntry {
    channel: Uuid,
    person: PublicKey,
    gateways: Vec<PublicKey>,
    #[serde(default)]
    pending_remove: bool,
    #[serde(default)]
    invite_pending: bool,
}

impl From<WireEntry> for Entry {
    fn from(wire: WireEntry) -> Self {
        Self {
            channel: wire.channel,
            person: wire.person,
            gateways: wire.gateways,
            pending: InvitePendingState::from_legacy_flags(
                wire.pending_remove,
                wire.invite_pending,
            ),
        }
    }
}

impl From<Entry> for WireEntry {
    fn from(entry: Entry) -> Self {
        let (pending_remove, invite_pending) = entry.pending.to_legacy_flags();
        Self {
            channel: entry.channel,
            person: entry.person,
            gateways: entry.gateways,
            pending_remove,
            invite_pending,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct LogFile {
    version: u32,
    entries: Vec<Entry>,
}

/// The host's invite log, a JSON file replaced atomically on every save.
pub(super) struct InviteLog {
    path: PathBuf,
    max_write_bytes: usize,
    max_read_bytes: usize,
}

const LOG_VERSION: u32 = 1;
const MAX_LOG_ENTRIES: usize = 10_000;
/// Maximum encoded size for new or growing invite logs (32 MiB).
const MAX_LOG_BYTES: usize = 32 * 1024 * 1024;
/// Hard safety cap when reading an existing log so oversized logs written by
/// older versions can still be loaded and shrunk via removal / `converge`
/// without allowing unbounded OOM reads (128 MiB).
const MAX_LOG_READ_BYTES: usize = 128 * 1024 * 1024;

fn log_error(what: &str) -> CliError {
    CliError::Other(format!("the invite log {what}; nothing was changed"))
}

impl InviteLog {
    pub(super) fn at(path: PathBuf) -> Self {
        Self {
            path,
            max_write_bytes: MAX_LOG_BYTES,
            max_read_bytes: MAX_LOG_READ_BYTES,
        }
    }

    #[cfg(test)]
    pub(super) fn with_limits(mut self, max_write_bytes: usize, max_read_bytes: usize) -> Self {
        self.max_write_bytes = max_write_bytes;
        self.max_read_bytes = max_read_bytes;
        self
    }

    pub(super) fn default_path() -> Result<Self, CliError> {
        let directory = dirs::config_dir()
            .ok_or_else(|| log_error("has no config directory"))?
            .join("buzz");
        Ok(Self::at(directory.join("paseo-channel-invites-v1.json")))
    }

    fn read(&self) -> Result<LogFile, CliError> {
        self.read_with_limit(self.max_read_bytes)
    }

    fn read_with_limit(&self, max_read_bytes: usize) -> Result<LogFile, CliError> {
        use std::io::Read;
        let file = match fs::File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(LogFile {
                    version: LOG_VERSION,
                    entries: Vec::new(),
                });
            }
            Err(_) => return Err(log_error("could not be read")),
        };
        let mut buf = Vec::new();
        file.take(max_read_bytes as u64 + 1)
            .read_to_end(&mut buf)
            .map_err(|_| log_error("could not be read"))?;
        if buf.len() > max_read_bytes {
            return Err(log_error("exceeds size limit"));
        }
        let file: LogFile = serde_json::from_slice(&buf).map_err(|_| log_error("is unreadable"))?;
        if file.version != LOG_VERSION {
            return Err(log_error("has an unknown version"));
        }
        Ok(file)
    }

    #[cfg(test)]
    fn write(&self, file: &LogFile) -> Result<(), CliError> {
        self.write_with_policy(file, self.max_write_bytes, self.max_read_bytes, false)
    }

    #[cfg(test)]
    fn write_with_limit(&self, file: &LogFile, max_write_bytes: usize) -> Result<(), CliError> {
        self.write_with_policy(file, max_write_bytes, self.max_read_bytes, false)
    }

    fn write_with_policy(
        &self,
        file: &LogFile,
        max_write_bytes: usize,
        max_read_bytes: usize,
        allow_non_growing_removal: bool,
    ) -> Result<(), CliError> {
        if file.entries.len() > MAX_LOG_ENTRIES {
            return Err(log_error("is full"));
        }
        let text = serde_json::to_vec(file).map_err(|_| log_error("could not be encoded"))?;
        if text.len() > max_read_bytes {
            return Err(log_error("exceeds size limit"));
        }
        if text.len() > max_write_bytes {
            // Allow strictly shrinking writes (or non-growing removal state
            // transitions) on an already-oversized log so removals and
            // `converge` can recover it back under the limit, while never
            // letting a write create or grow a log past `max_write_bytes`.
            let existing_oversized = fs::metadata(&self.path)
                .ok()
                .and_then(|meta| usize::try_from(meta.len()).ok())
                .filter(|&existing| existing > max_write_bytes);
            let permitted = existing_oversized.is_some_and(|existing| {
                text.len() < existing || (allow_non_growing_removal && text.len() == existing)
            });
            if !permitted {
                return Err(log_error("exceeds size limit"));
            }
        }
        let directory = self.path.parent().ok_or_else(|| log_error("has no path"))?;
        fs::create_dir_all(directory).map_err(|_| log_error("could not be created"))?;
        let temporary = self.path.with_extension("tmp");
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut out = options
            .open(&temporary)
            .map_err(|_| log_error("could not be written"))?;
        std::io::Write::write_all(&mut out, &text)
            .map_err(|_| log_error("could not be written"))?;
        out.sync_all()
            .map_err(|_| log_error("could not be written"))?;
        fs::rename(&temporary, &self.path).map_err(|_| log_error("could not be replaced"))
    }

    /// Hold the log's lock for one read-modify-write, so two invites or a
    /// converge running at once cannot lose an entry. A lost entry would let a
    /// later removal skip a gateway.
    fn lock(&self) -> Result<fs::File, CliError> {
        let directory = self.path.parent().ok_or_else(|| log_error("has no path"))?;
        fs::create_dir_all(directory).map_err(|_| log_error("could not be created"))?;
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let lock = options
            .open(self.path.with_extension("lock"))
            .map_err(|_| log_error("could not be locked"))?;
        fs2::FileExt::lock_exclusive(&lock).map_err(|_| log_error("could not be locked"))?;
        Ok(lock)
    }

    /// The entry for a person in a channel, if any.
    pub(super) fn entry(
        &self,
        channel: Uuid,
        person: PublicKey,
    ) -> Result<Option<Entry>, CliError> {
        Ok(self
            .read()?
            .entries
            .into_iter()
            .find(|entry| entry.channel == channel && entry.person == person))
    }

    /// Every entry, for `converge`.
    fn entries(&self) -> Result<Vec<Entry>, CliError> {
        Ok(self.read()?.entries)
    }

    /// Change the entry for `channel` and `person` under the log's lock and
    /// return it. The change sees the current entry (a new empty one if none),
    /// so concurrent runs never overwrite each other's gateways or flags. An
    /// entry left with no gateway is dropped.
    pub(super) fn update(
        &self,
        channel: Uuid,
        person: PublicKey,
        change: impl FnOnce(&mut Entry),
    ) -> Result<Entry, CliError> {
        let _lock = self.lock()?;
        let mut file = self.read()?;
        let previous = file
            .entries
            .iter()
            .find(|e| e.channel == channel && e.person == person)
            .cloned();
        let mut entry = previous.clone().unwrap_or(Entry {
            channel,
            person,
            gateways: Vec::new(),
            pending: InvitePendingState::None,
        });
        change(&mut entry);
        // An unfinished invite is kept even before any gateway is recorded.
        let keep = !entry.gateways.is_empty() || entry.pending.is_invited();
        // If the durable state for this entry is unchanged, skip the rewrite
        // under the lock so resuming an already-durable removal on an oversized
        // log does not stall before removing gateways.
        if (keep && previous.as_ref() == Some(&entry)) || (!keep && previous.is_none()) {
            return Ok(entry);
        }
        let allow_non_growing_removal = !keep
            || previous.as_ref().is_some_and(|prev| {
                entry.gateways.len() < prev.gateways.len()
                    || (entry.pending == InvitePendingState::Removing
                        && entry.gateways.len() <= prev.gateways.len())
            });
        file.entries
            .retain(|e| !(e.channel == channel && e.person == person));
        if keep {
            file.entries.push(entry.clone());
        }
        self.write_with_policy(
            &file,
            self.max_write_bytes,
            self.max_read_bytes,
            allow_non_growing_removal,
        )?;
        Ok(entry)
    }

    /// Replace the entry for `entry`'s channel and person, or drop it when it
    /// holds no gateway and no pending work.
    #[cfg(test)]
    pub(super) fn put(&self, entry: Entry) -> Result<(), CliError> {
        let _lock = self.lock()?;
        let mut file = self.read()?;
        file.entries
            .retain(|e| !(e.channel == entry.channel && e.person == entry.person));
        if !entry.gateways.is_empty() {
            file.entries.push(entry);
        }
        self.write(&file)
    }
}

/// The invitee's gateway candidates from the relay, judged at `now`.
async fn candidates(
    client: &BuzzClient,
    invitee: PublicKey,
    now: u64,
) -> Result<Vec<(PublicKey, Result<(), Status>)>, CliError> {
    let heads = events(
        strong(
            client,
            json!({"kinds":[KIND_AGENT_GATEWAY_DELEGATION],"authors":[invitee]}),
        )
        .await?,
        "gateway delegation",
    )?;
    let named: Vec<PublicKey> = heads
        .iter()
        .filter_map(|head| Delegation::parse(head).ok().map(|(d, _)| d.gateway))
        .collect();
    let profiles = if named.is_empty() {
        Vec::new()
    } else {
        events(
            strong(client, json!({"kinds":[0],"authors":named})).await?,
            "profile",
        )?
    };
    Ok(classify_gateways(invitee, &heads, &profiles, now))
}

/// A posting role: what "already a member" means for a gateway.
fn posts(role: MemberRole) -> bool {
    role.can_post() && role != MemberRole::Bot
}

/// Add `invitee` to `channel`, then each live, bound gateway of theirs.
/// Idempotent: a retry reports `already_member` for what holds and finishes
/// the rest. The report's `ok` is true only when the strong re-read shows the
/// person and every gateway that was added or already there.
pub(super) async fn invite(
    client: &BuzzClient,
    owner: PublicKey,
    acting: Acting,
    log: &InviteLog,
    channel: Uuid,
    invitee: PublicKey,
    desired: Option<Desired>,
) -> Result<Value, CliError> {
    let now = Timestamp::now().as_secs();
    let before = load(client, owner, acting).await?;
    // `None` (a retry) keeps the person's current role, so a guest stays a
    // guest; a person not yet in the channel becomes a member.
    let desired = desired.unwrap_or(match before.role(channel, &invitee).flatten() {
        Some(MemberRole::Guest) => Desired::Guest,
        Some(MemberRole::Admin) => Desired::Admin,
        _ => Desired::Member,
    });
    // The role the person's gateways take: guest for a guest, else member.
    let gateway_role = gateway_target(desired).unwrap_or(MemberRole::Member);
    let gateway_done = |role: MemberRole| {
        if gateway_role == MemberRole::Guest {
            role == MemberRole::Guest
        } else {
            posts(role)
        }
    };
    let person_done = |role: MemberRole| {
        if desired == Desired::Guest {
            role == MemberRole::Guest
        } else {
            posts(role)
        }
    };
    let person = match plan(&before, channel, &invitee, desired) {
        Err(reason) => return Ok(person_failed(channel, invitee, reason, None)),
        Ok(None) => None,
        Ok(Some(write)) => Some(write),
    };
    if let Some(write) = person {
        // Intent first: once the person is added, a failed gateway lookup
        // leaves an unfinished invite on record for `converge` and a retry.
        let previous_pending = log
            .entry(channel, invitee)?
            .map_or(InvitePendingState::None, |entry| entry.pending);
        log.update(channel, invitee, |entry| {
            entry.pending = entry.pending.with_invite_started();
        })?;
        let result = send(client, &before, channel, invitee, write).await;
        if let Err(error) = result {
            log.update(channel, invitee, |entry| {
                entry.pending = previous_pending;
            })?;
            return Ok(person_failed(
                channel,
                invitee,
                refusal(&error),
                Some(error),
            ));
        }
    }
    // Intent first: if the gateway lookup fails after the person was added,
    // the log still holds an unfinished invite for `converge` and a retry,
    // even though no gateway is recorded yet. An explicit invite also
    // supersedes any removal that had not converged.
    log.update(channel, invitee, |entry| {
        entry.pending = InvitePendingState::Invited;
    })?;
    let judged = candidates(client, invitee, now).await?;
    let no_live_grant = !judged
        .iter()
        .any(|(_, verdict)| !matches!(verdict, Err(Status::Expired | Status::Revoked)));
    let record = |key: PublicKey| {
        log.update(channel, invitee, |entry| {
            if !entry.gateways.contains(&key) {
                entry.gateways.push(key);
            }
        })
    };
    let mut statuses: Vec<(PublicKey, Status)> = Vec::new();
    for (key, verdict) in &judged {
        let status = match verdict {
            Err(skip) => *skip,
            Ok(()) => match before.role(channel, key).flatten() {
                // A bound gateway already in the channel is still the
                // person's: log it, so removing the person removes it.
                Some(role) if gateway_done(role) => {
                    record(*key)?;
                    Status::AlreadyMember
                }
                // A posting gateway of a guest is moved to guest.
                Some(role) if gateway_role == MemberRole::Guest && posts(role) => {
                    record(*key)?;
                    match plan_gateway(&before, channel, key, Some(MemberRole::Guest)) {
                        Err(reason) => skip_for(reason),
                        Ok(None) => Status::AlreadyMember,
                        Ok(Some(write)) => {
                            match send(client, &before, channel, *key, write).await {
                                Ok(()) => Status::Added,
                                Err(error) => skip_for(refusal(&error)),
                            }
                        }
                    }
                }
                Some(_) => {
                    record(*key)?;
                    Status::Policy
                }
                None => match plan_gateway(&before, channel, key, Some(gateway_role)) {
                    Err(reason) => skip_for(reason),
                    Ok(None) => Status::AlreadyMember,
                    Ok(Some(write)) => {
                        // Intent first: a crash after the write leaves a record.
                        record(*key)?;
                        match send(client, &before, channel, *key, write).await {
                            Ok(()) => Status::Added,
                            Err(error) => skip_for(refusal(&error)),
                        }
                    }
                },
            },
        };
        statuses.push((*key, status));
    }
    let after = load(client, owner, acting).await.ok();
    let confirmed = |key: &PublicKey| {
        after
            .as_ref()
            .and_then(|after| after.role(channel, key))
            .flatten()
    };
    for (key, status) in &mut statuses {
        if matches!(status, Status::Added | Status::AlreadyMember)
            && !confirmed(key).is_some_and(gateway_done)
        {
            *status = Status::Unconfirmed;
        }
    }
    let person_ok = after.is_some() && confirmed(&invitee).is_some_and(person_done);
    // Drop only gateways this run judged and the re-read shows absent; a
    // refused or lost write leaves nothing for a later removal to act on.
    // Keys another run logged meanwhile are kept.
    let judged_keys: Vec<PublicKey> = statuses.iter().map(|(key, _)| *key).collect();
    let invite_pending = statuses.iter().any(|(_, status)| status.retryable());
    log.update(channel, invitee, |entry| {
        if let Some(after) = &after {
            entry.gateways.retain(|key| {
                !judged_keys.contains(key) || after.role(channel, key).flatten().is_some()
            });
        }
        entry.pending = if invite_pending {
            InvitePendingState::Invited
        } else {
            InvitePendingState::None
        };
    })?;
    let no_grant =
        no_live_grant.then(|| json!({"pubkey": null, "status": Status::NoLiveGrant, "ok": true}));
    let ok = person_ok && !statuses.iter().any(|(_, status)| status.retryable());
    Ok(json!({
        "channel_id": channel,
        "person": {
            "pubkey": invitee,
            "status": if !person_ok { "unconfirmed" } else if person.is_some() { "added" } else { "already_member" },
            "ok": person_ok,
        },
        "gateways": no_grant.into_iter().chain(statuses.iter().map(|(key, status)| json!({"pubkey": key, "status": status, "ok": !status.retryable()}))).collect::<Vec<_>>(),
        "no_live_grant": no_live_grant,
        "ok": ok,
    }))
}

fn person_failed(
    channel: Uuid,
    invitee: PublicKey,
    reason: Reason,
    detail: Option<CliError>,
) -> Value {
    json!({
        "channel_id": channel,
        "person": {"pubkey": invitee, "status": reason, "ok": false,
                   "detail": detail.map(|error| error.to_string())},
        "gateways": [],
        "no_live_grant": false,
        "ok": false,
    })
}

/// Retry what the log holds as pending: gateways of a restricted person that
/// are still in a channel, and invites with a retryable outcome. Returns one
/// report per entry touched.
pub(super) async fn converge(
    client: &BuzzClient,
    owner: Option<PublicKey>,
    log: &InviteLog,
) -> Result<Value, CliError> {
    let mut reports = Vec::new();
    let entries = log.entries()?;
    // Every hosted daemon polls, including gateways without membership grants.
    // Only an empty work queue can succeed without checking the live grant.
    if !entries.iter().any(|e| e.pending.is_pending()) {
        return Ok(json!({ "results": [] }));
    }
    let (owner, acting) = super::channel_members::acting(client, owner).await?;
    // Only read the roster when an invite may need finishing.
    let roster = if entries.iter().any(|e| e.pending.is_invited()) {
        Some(load(client, owner, acting).await?)
    } else {
        None
    };
    for entry in entries {
        match entry.pending {
            InvitePendingState::Removing | InvitePendingState::RemovingAndInvited => {
                let outcome = remove_gateways(client, owner, acting, log, entry.clone()).await?;
                reports.push(json!({"channel_id": entry.channel, "person": entry.person,
                                    "removed": outcome}));
            }
            InvitePendingState::Invited => {
                // An unfinished invite is finished only for a person still in the
                // channel. A person removed since (or never added) is not added
                // back; their pending flag is dropped instead.
                let present = roster
                    .as_ref()
                    .and_then(|roster| roster.role(entry.channel, &entry.person))
                    .is_some_and(|role| role.is_some());
                if !present {
                    log.update(entry.channel, entry.person, |current| {
                        current.pending = InvitePendingState::None;
                    })?;
                    reports.push(json!({"channel_id": entry.channel, "person": entry.person,
                                        "skipped": "not_a_member"}));
                    continue;
                }
                reports.push(
                    invite(
                        client,
                        owner,
                        acting,
                        log,
                        entry.channel,
                        entry.person,
                        None,
                    )
                    .await?,
                );
            }
            InvitePendingState::None => {}
        }
    }
    Ok(json!({ "results": reports }))
}

/// One gateway's outcome in a removal or follow.
pub(super) fn gateway_row(
    key: &PublicKey,
    confirmed: Option<Option<MemberRole>>,
    reason: Option<Reason>,
) -> Value {
    let confirmed = confirmed.map(|role| role.map_or("absent", |role| role.as_str()));
    json!({
        "pubkey": key,
        "status": reason.map_or_else(|| json!(match confirmed {
                Some("absent") => "removed",
                Some(role) => role,
                None => "unconfirmed",
            }), |reason| json!(reason)),
        "confirmed": confirmed,
        "ok": reason.is_none(),
    })
}

/// Remove the logged gateways of `entry`'s person, mark the entry pending
/// first, and prune it only for gateways a strong re-read shows absent.
pub(super) async fn remove_gateways(
    client: &BuzzClient,
    owner: PublicKey,
    acting: Acting,
    log: &InviteLog,
    entry: Entry,
) -> Result<Vec<Value>, CliError> {
    // Mark pending under the lock, and act on the current logged gateways.
    let entry = log.update(entry.channel, entry.person, |current| {
        current.pending = InvitePendingState::Removing;
        for key in &entry.gateways {
            if !current.gateways.contains(key) {
                current.gateways.push(*key);
            }
        }
    })?;
    let mut snapshot = load(client, owner, acting).await?;
    let mut reasons: Vec<(PublicKey, Option<Reason>)> = Vec::new();
    for key in &entry.gateways {
        let reason = match plan_gateway(&snapshot, entry.channel, key, None) {
            Err(reason) => Some(reason),
            Ok(None) => None,
            Ok(Some(write)) => match send(client, &snapshot, entry.channel, *key, write).await {
                Ok(()) => None,
                Err(error) => Some(refusal(&error)),
            },
        };
        reasons.push((*key, reason));
    }
    let after = load(client, owner, acting).await.ok();
    snapshot = after.unwrap_or(snapshot);
    let mut rows = Vec::new();
    let mut remaining = Vec::new();
    for (key, reason) in reasons {
        let confirmed = snapshot.role(entry.channel, &key);
        let gone = confirmed == Some(None);
        if !gone {
            remaining.push(key);
        }
        rows.push(gateway_row(
            &key,
            confirmed,
            if gone {
                None
            } else {
                Some(reason.unwrap_or(Reason::Unconfirmed))
            },
        ));
    }
    let removed: Vec<PublicKey> = entry
        .gateways
        .iter()
        .filter(|key| !remaining.contains(key))
        .copied()
        .collect();
    log.update(entry.channel, entry.person, |current| {
        current.gateways.retain(|key| !removed.contains(key));
        current.pending = if remaining.is_empty() {
            InvitePendingState::None
        } else {
            InvitePendingState::Removing
        };
    })?;
    Ok(rows)
}

/// Bring the logged gateways of a person to member after the person gained
/// access (a grant of access: person first, then gateways).
pub(super) async fn follow_gateways(
    client: &BuzzClient,
    owner: PublicKey,
    acting: Acting,
    entry: &Entry,
    desired: Desired,
) -> Result<Vec<Value>, CliError> {
    let target = gateway_target(desired);
    let snapshot = load(client, owner, acting).await?;
    let mut reasons = Vec::new();
    for key in &entry.gateways {
        let reason = match plan_gateway(&snapshot, entry.channel, key, target) {
            Err(reason) => Some(reason),
            Ok(None) => None,
            Ok(Some(write)) => send(client, &snapshot, entry.channel, *key, write)
                .await
                .err()
                .map(|error| refusal(&error)),
        };
        reasons.push((*key, reason));
    }
    let after = load(client, owner, acting).await?;
    Ok(reasons
        .into_iter()
        .map(|(key, reason)| {
            let confirmed = after.role(entry.channel, &key);
            let reached = confirmed == Some(target);
            gateway_row(
                &key,
                confirmed,
                if reached {
                    None
                } else {
                    Some(reason.unwrap_or(Reason::Unconfirmed))
                },
            )
        })
        .collect())
}

#[cfg(test)]
#[path = "channel_invite_tests.rs"]
mod tests;
