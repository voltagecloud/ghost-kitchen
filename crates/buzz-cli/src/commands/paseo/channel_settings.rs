//! Show and change one channel's name, description and archive state.
//!
//! One change is one kind:9002 event, so a rename, a new description and an
//! archive or unarchive asked for together apply together or not at all.
//! Each event carries a nonce: the SDK would sign the same event for the
//! same change within one second, and the relay answers a stored event ID as
//! a duplicate without applying it again. Every outcome is confirmed by
//! re-reading the relay-signed metadata.
//!
//! Only a channel owner or admin changes these settings, with the owner's
//! direct key. An archived channel refuses every other change until it is
//! unarchived, which the same event may do. Deleting a channel is not here.

use buzz_core::channel::MemberRole;
use nostr::{EventBuilder, Kind, Tag};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::channel_create::{self, Found, NAME_TAKEN};
use super::channels::{Channel, SHARED_TYPES};
use crate::{client::BuzzClient, error::CliError};

/// Channel metadata reads fail visibly above this many events.
const READ_BOUND: u32 = 2_000;
/// The relay's limit on a channel description, in characters.
const MAX_DESCRIPTION_CHARS: usize = 1_000;

/// Fixed refusal markers. Callers match these, never relay text.
pub(super) const INVALID: &str = "invalid_channel_settings";
pub(super) const NOT_FOUND: &str = "channel_not_found";
pub(super) const INELIGIBLE: &str = "channel_ineligible";
pub(super) const NOT_ALLOWED: &str = "channel_not_allowed";
pub(super) const ARCHIVED: &str = "channel_archived";
pub(super) const CHANGED: &str = "channel_changed";
pub(super) const REFUSED: &str = "channel_update_refused";
pub(super) const UNCONFIRMED: &str = "channel_update_unconfirmed";

/// The settings asked for on stdin. A missing field stays as it is.
#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Input {
    pub name: Option<String>,
    pub description: Option<String>,
    pub archived: Option<bool>,
}

/// A validated request: the canonical name and the trimmed description.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Request {
    pub name: Option<String>,
    /// `Some("")` clears the description.
    pub description: Option<String>,
    pub archived: Option<bool>,
}

impl Request {
    pub(super) fn parse(text: &str) -> Result<Self, CliError> {
        let input: Input =
            serde_json::from_str(text).map_err(|e| CliError::Usage(format!("{INVALID}: {e}")))?;
        let name = match input.name.as_deref() {
            Some(name) => {
                if let Some(error) = buzz_core::channel::channel_name_error(name) {
                    return Err(CliError::Usage(format!("{INVALID}: {error}")));
                }
                Some(buzz_core::channel::canonical_channel_name(name).to_owned())
            }
            None => None,
        };
        let description = input.description.map(|text| text.trim().to_owned());
        if description
            .as_deref()
            .is_some_and(|text| text.chars().count() > MAX_DESCRIPTION_CHARS)
        {
            return Err(CliError::Usage(format!(
                "{INVALID}: the description is longer than {MAX_DESCRIPTION_CHARS} characters"
            )));
        }
        Ok(Self {
            name,
            description,
            archived: input.archived,
        })
    }
}

/// What a request changes, against the current settings.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Changes {
    pub name: Option<String>,
    pub description: Option<String>,
    pub archived: Option<bool>,
}

impl Changes {
    fn is_empty(&self) -> bool {
        self.name.is_none() && self.description.is_none() && self.archived.is_none()
    }

    fn json(&self) -> Value {
        json!({"name": self.name, "description": self.description, "archived": self.archived})
    }
}

fn may_edit(role: Option<MemberRole>) -> bool {
    matches!(role, Some(MemberRole::Owner | MemberRole::Admin))
}

/// Decide what the request changes, or refuse it, without any I/O.
pub(super) fn plan(found: &Found, request: &Request) -> Result<Changes, CliError> {
    if !SHARED_TYPES.contains(&found.channel.channel_type.as_str()) {
        return Err(CliError::Other(format!(
            "{INELIGIBLE}: only stream and forum channels change here"
        )));
    }
    if !may_edit(found.role) {
        return Err(CliError::Auth(format!(
            "{NOT_ALLOWED}: only an owner or admin of the channel can change these settings"
        )));
    }
    let current = found.description.as_deref().unwrap_or_default();
    let changes = Changes {
        name: request
            .name
            .clone()
            .filter(|name| *name != found.channel.name),
        description: request.description.clone().filter(|text| text != current),
        archived: request.archived.filter(|a| *a != found.channel.archived),
    };
    if found.channel.archived
        && changes.archived != Some(false)
        && (changes.name.is_some() || changes.description.is_some())
    {
        return Err(CliError::Conflict(format!(
            "{ARCHIVED}: the channel is archived; unarchive it in the same change to rename it or edit its description"
        )));
    }
    Ok(changes)
}

/// The kind:9002 event for `changes`, made a new event by a nonce
/// ([`super::super::unique_write`]).
pub(super) fn event(id: Uuid, changes: &Changes) -> Result<EventBuilder, CliError> {
    let tag = |parts: &[&str]| {
        Tag::parse(parts.iter().copied()).map_err(|e| CliError::Other(format!("tag error: {e}")))
    };
    let mut tags = vec![tag(&["h", &id.to_string()])?];
    if let Some(name) = &changes.name {
        tags.push(tag(&["name", name])?);
    }
    if let Some(description) = &changes.description {
        tags.push(tag(&["about", description])?);
    }
    if let Some(archived) = changes.archived {
        tags.push(tag(&["archived", if archived { "true" } else { "false" }])?);
    }
    super::super::unique_write(EventBuilder::new(Kind::Custom(9002), "").tags(tags))
}

/// The relay's refusals when the archive state differs from what the
/// event assumed (`buzz-db` `store/channel.rs`).
const ARCHIVE_STATE_REFUSALS: [&str; 3] = [
    "channel is archived",
    "channel is already archived",
    "channel is not archived",
];

/// What the relay said about an update.
#[derive(Debug, PartialEq)]
pub(super) enum Submitted {
    /// Stored and applied. With the nonce, a duplicate reply can only mean
    /// this same event was stored by an earlier send.
    Written,
    NameTaken,
    NotAllowed,
    /// The archive state moved since the read: archived, or not, already.
    Changed,
    /// A transient refusal, such as a rate limit; nothing was written.
    Transient(String),
    Refused(String),
}

/// Classify the relay's reply. Transport failures, whose outcome is
/// unknown, propagate so the caller re-reads before retrying.
pub(super) fn classify(result: Result<String, CliError>) -> Result<Submitted, CliError> {
    let (accepted, message) = match result {
        Ok(raw) => {
            let reply: Value = serde_json::from_str(&raw)
                .map_err(|e| CliError::Other(format!("relay response is not JSON: {e}")))?;
            (
                reply["accepted"].as_bool().unwrap_or(false),
                reply["message"].as_str().unwrap_or_default().to_owned(),
            )
        }
        Err(CliError::Relay { status, body }) if (400..500).contains(&status) => (false, body),
        Err(error) => return Err(error),
    };
    Ok(
        if accepted || message == "duplicate" || message.starts_with("duplicate:") {
            Submitted::Written
        } else if message.contains("already exists") {
            Submitted::NameTaken
        } else if message.contains("not authorized") {
            Submitted::NotAllowed
        } else if ARCHIVE_STATE_REFUSALS
            .iter()
            .any(|text| message.contains(text))
        {
            Submitted::Changed
        } else if message.starts_with("rate-limited:") || message.starts_with("error:") {
            Submitted::Transient(message)
        } else {
            Submitted::Refused(message)
        },
    )
}

/// Whether the re-read settings hold every change.
pub(super) fn confirmed(found: &Found, changes: &Changes) -> bool {
    changes
        .name
        .as_ref()
        .is_none_or(|name| *name == found.channel.name)
        && changes
            .description
            .as_deref()
            .is_none_or(|text| text == found.description.as_deref().unwrap_or_default())
        && changes
            .archived
            .is_none_or(|archived| archived == found.channel.archived)
}

/// The channel's settings and the caller's role, as printed.
pub(super) fn summary(found: &Found) -> Value {
    json!({
        "channel_id": found.channel.id,
        "name": found.channel.name,
        "description": found.description,
        "type": found.channel.channel_type,
        "visibility": if found.channel.private { "private" } else { "open" },
        "listed": found.listed,
        "archived": found.channel.archived,
        "role": found.role.map(|role| role.as_str()),
        "can_edit": may_edit(found.role),
    })
}

fn owner_key_only(client: &BuzzClient) -> Result<(), CliError> {
    if client.auth_tag_owner_hex().is_some() {
        return Err(CliError::Auth(
            "channel settings require the owner's direct signing key".into(),
        ));
    }
    Ok(())
}

async fn read(client: &BuzzClient, id: Uuid) -> Result<Found, CliError> {
    channel_create::read(client, id)
        .await?
        .ok_or_else(|| CliError::Other(format!("{NOT_FOUND}: no channel {id} that you can read")))
}

/// `buzz paseo channel show`.
pub(super) async fn show(client: &BuzzClient, id: Uuid) -> Result<(), CliError> {
    owner_key_only(client)?;
    println!("{}", summary(&read(client, id).await?));
    Ok(())
}

/// Whether another listed channel has `name`, ignoring case. None when
/// there are too many channels to read completely; the relay still refuses
/// a taken name when it applies the rename.
async fn name_taken(client: &BuzzClient, id: Uuid, name: &str) -> Result<Option<bool>, CliError> {
    match client
        .query_all_bounded(
            json!({"consistency": "strong", "kinds": [39000]}),
            READ_BOUND,
        )
        .await
    {
        Ok(events) => {
            let others: Vec<Value> = events
                .into_iter()
                .filter(|event| Channel::parse(event).is_none_or(|channel| channel.id != id))
                .collect();
            Ok(Some(channel_create::listed_name_taken(&others, name)))
        }
        Err(CliError::Other(message)) if message.contains("exhaustive") => Ok(None),
        Err(error) => Err(error),
    }
}

fn name_refusal(name: &str) -> CliError {
    CliError::Conflict(format!(
        "{NAME_TAKEN}: an open channel named {name:?} already exists; choose another name"
    ))
}

/// `buzz paseo channel update`.
pub(super) async fn update(client: &BuzzClient, id: Uuid, check: bool) -> Result<(), CliError> {
    owner_key_only(client)?;
    let request = Request::parse(&super::read_stdin(super::MAX_SETUP_INPUT_BYTES)?)?;
    let found = read(client, id).await?;
    let changes = plan(&found, &request)?;
    let mut taken = Some(false);
    if let Some(name) = changes.name.as_deref().filter(|_| found.listed) {
        taken = name_taken(client, id, name).await?;
        if taken == Some(true) && !check {
            return Err(name_refusal(name));
        }
    }
    if check {
        println!(
            "{}",
            json!({"channel": summary(&found), "changes": changes.json(), "taken": taken})
        );
        return Ok(());
    }
    if changes.is_empty() {
        println!("{}", json!({"channel": summary(&found), "changed": false}));
        return Ok(());
    }
    match classify(
        client
            .submit_event(client.sign_event(event(id, &changes)?)?)
            .await,
    )? {
        Submitted::Written => {}
        Submitted::NameTaken => {
            return Err(name_refusal(changes.name.as_deref().unwrap_or_default()))
        }
        Submitted::NotAllowed => {
            return Err(CliError::Auth(format!(
                "{NOT_ALLOWED}: the relay refused: only an owner or admin of the channel can change these settings"
            )))
        }
        Submitted::Changed => {
            return Err(CliError::Conflict(format!(
                "{CHANGED}: the channel's archive state changed since it was read; read it again"
            )))
        }
        Submitted::Transient(message) => {
            return Err(CliError::Other(format!(
                "the relay did not apply the change now; retry: {message}"
            )))
        }
        Submitted::Refused(message) => {
            return Err(CliError::Other(format!(
                "{REFUSED}: the relay refused the change: {message}"
            )))
        }
    }
    let after = read(client, id).await?;
    if !confirmed(&after, &changes) {
        return Err(CliError::Other(format!(
            "{UNCONFIRMED}: the relay accepted the change, but its channel metadata does not show it; read it again"
        )));
    }
    println!("{}", json!({"channel": summary(&after), "changed": true}));
    Ok(())
}

#[cfg(test)]
#[path = "channel_settings_tests.rs"]
mod tests;
