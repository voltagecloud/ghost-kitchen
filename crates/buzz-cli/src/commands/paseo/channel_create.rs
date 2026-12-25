//! Create the owner's channel for a new workspace, idempotently by channel ID.
//! `show` and `update` (in `channel_settings`) read and change one channel.
//!
//! The caller chooses the channel ID before the first attempt and reuses it on
//! every retry. A create whose reply was lost is then found by that ID, never
//! created twice. Every outcome is confirmed by re-reading the relay-signed
//! metadata and roster: the channel exists and the caller is its owner.
//!
//! Channel names follow the relay's rule: within a community, no two listed
//! channels (open, not unlisted, stream or forum, not deleted; archived ones
//! included) share a name, ignoring case. Private channels may repeat names.

use buzz_core::channel::MemberRole;
use nostr::PublicKey;
use serde_json::{json, Value};
use uuid::Uuid;

use super::channels::Channel;
use crate::client::BuzzClient;
use crate::error::{ChannelCreateFailure, ChannelRefusal, CliError};

/// Channel metadata reads fail visibly above this many events.
const READ_BOUND: u32 = 2_000;
/// The relay's limit on a channel description, in characters.
const MAX_DESCRIPTION_CHARS: usize = 1_000;

/// Preserve the message prefixes used by older Setup bundles.
pub(super) const NAME_TAKEN: &str = "channel_name_taken";
pub(super) const CREATE_REFUSED: &str = "channel_create_refused";
pub(super) const ID_TAKEN: &str = "channel_id_taken";
pub(super) const DIFFERS: &str = "channel_differs";

#[derive(clap::Subcommand)]
pub(crate) enum ChannelCmd {
    /// Create a stream channel you own, or confirm the one an earlier attempt created.
    Create {
        /// The new channel's ID. Choose it once and reuse it on every retry,
        /// so a lost reply never creates a second channel.
        #[arg(long, required_unless_present = "check")]
        id: Option<Uuid>,
        #[arg(long)]
        name: String,
        /// Open channels are listed for the whole community; private ones only for members.
        #[arg(long, value_parser = ["open", "private"])]
        visibility: String,
        #[arg(long)]
        description: Option<String>,
        /// Check the name against the relay's rules and write nothing.
        #[arg(long, conflicts_with = "id")]
        check: bool,
    },
    /// Print one channel's name, description, visibility, archive state and
    /// your role there, as JSON.
    Show {
        #[arg(long)]
        id: Uuid,
    },
    /// Rename a channel you own or administer, edit its description, or
    /// archive or unarchive it, in one change confirmed by re-reading the relay.
    ///
    /// Input on stdin: {"name":"…","description":"…","archived":true|false},
    /// each field optional. An empty description clears it. Deleting a
    /// channel is not offered here.
    Update {
        #[arg(long)]
        id: Uuid,
        /// Check the change against the relay's rules and write nothing.
        #[arg(long)]
        check: bool,
    },
}

pub(super) async fn dispatch(command: ChannelCmd, client: &BuzzClient) -> Result<(), CliError> {
    let (id, name, visibility, description, check) = match command {
        ChannelCmd::Create {
            id,
            name,
            visibility,
            description,
            check,
        } => (id, name, visibility, description, check),
        ChannelCmd::Show { id } => return super::channel_settings::show(client, id).await,
        ChannelCmd::Update { id, check } => {
            return super::channel_settings::update(client, id, check).await
        }
    };
    let request = Request::new(&name, &visibility, description.as_deref())?;
    let report = match id {
        Some(id) if !check => create(client, id, &request).await.map_err(create_error)?,
        _ => json!({
            "name": request.name,
            "visibility": request.visibility(),
            "taken": name_taken(client, &request).await?,
        }),
    };
    println!("{report}");
    Ok(())
}

/// A validated create request.
#[derive(Debug, PartialEq)]
pub(super) struct Request {
    /// The canonical name the relay stores.
    pub name: String,
    pub private: bool,
    pub description: Option<String>,
}

impl Request {
    pub(super) fn new(
        name: &str,
        visibility: &str,
        description: Option<&str>,
    ) -> Result<Self, CliError> {
        if let Some(error) = buzz_core::channel::channel_name_error(name) {
            return Err(CliError::Usage(error.into()));
        }
        let description = description.map(str::trim).filter(|text| !text.is_empty());
        if description.is_some_and(|text| text.chars().count() > MAX_DESCRIPTION_CHARS) {
            return Err(CliError::Usage(format!(
                "channel description is longer than {MAX_DESCRIPTION_CHARS} characters"
            )));
        }
        Ok(Self {
            name: buzz_core::channel::canonical_channel_name(name).to_owned(),
            private: visibility == "private",
            description: description.map(str::to_owned),
        })
    }

    fn visibility(&self) -> &'static str {
        if self.private {
            "private"
        } else {
            "open"
        }
    }
}

/// Whether a listed channel already has this name. Always false for a private
/// channel, whose name may repeat. None when there are too many channels to
/// read completely; the relay still refuses a taken name when it creates.
async fn name_taken(client: &BuzzClient, request: &Request) -> Result<Option<bool>, CliError> {
    if request.private {
        return Ok(Some(false));
    }
    match client
        .query_all_bounded(
            json!({"consistency": "strong", "kinds": [39000]}),
            READ_BOUND,
        )
        .await
    {
        Ok(events) => Ok(Some(listed_name_taken(&events, &request.name))),
        Err(CliError::Other(message)) if message.contains("exhaustive") => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether one of `events` is a listed stream or forum channel named `name`,
/// ignoring case.
pub(super) fn listed_name_taken(events: &[Value], name: &str) -> bool {
    let name = name.to_lowercase();
    events.iter().any(|event| {
        Channel::parse(event)
            .is_some_and(|channel| listed(event, &channel) && channel.name.to_lowercase() == name)
    })
}

/// Whether the relay's name rule covers this channel: an open, listed stream
/// or forum channel, archived or not.
pub(super) fn listed(event: &Value, channel: &Channel) -> bool {
    let flag = |flag: &str| {
        event["tags"].as_array().is_some_and(|tags| {
            tags.iter()
                .any(|tag| tag.as_array().is_some_and(|t| t.len() == 1 && t[0] == flag))
        })
    };
    !channel.private
        && flag("public")
        && !flag("unlisted")
        && super::channels::SHARED_TYPES.contains(&channel.channel_type.as_str())
}

/// What the relay said about a create.
#[derive(Debug, PartialEq)]
pub(super) enum Submitted {
    Created,
    /// The ID already names a channel: an earlier attempt's, if it is ours.
    IdTaken,
    NameTaken,
    /// A policy refusal: the relay will not create this channel for this key.
    Refused(String),
    /// A transient refusal, such as a rate limit; nothing was created.
    Transient(String),
}

/// Classify the relay's reply to a create. Transport failures, whose outcome
/// is unknown, propagate so the caller retries with the same ID.
pub(super) fn classify(result: Result<String, CliError>) -> Result<Submitted, CliError> {
    let (accepted, message) = match result {
        Ok(raw) => {
            let reply = buzz_core::RelayWriteAck::parse_strict(&raw).map_err(|e| {
                CliError::Other(format!("invalid channel create acknowledgement: {e}"))
            })?;
            (reply.accepted, reply.message)
        }
        Err(CliError::Relay {
            status: 400 | 401 | 403 | 409 | 422,
            body,
        }) => (false, body),
        Err(error) => return Err(error),
    };
    Ok(
        if message == "duplicate" || message.starts_with("duplicate:") {
            // A resent event (accepted) or another create for this ID (refused).
            Submitted::IdTaken
        } else if accepted {
            Submitted::Created
        } else if message.starts_with("invalid: an open channel named ")
            && message.ends_with(" already exists")
        {
            Submitted::NameTaken
        } else if message.starts_with("rate-limited:") || message.starts_with("error:") {
            Submitted::Transient(message)
        } else {
            Submitted::Refused(message)
        },
    )
}

// A readback error can look just like a preflight refusal. Never infer
// whether the write happened from the error type or message at this boundary.
fn create_error(error: CliError) -> CliError {
    match error {
        CliError::ChannelCreate { .. } => error,
        _ => error.channel_create(ChannelCreateFailure::Unconfirmed),
    }
}

fn preflight_error(error: CliError) -> CliError {
    match &error {
        CliError::Relay { status: 403, body } if body == "relay_membership_required" => error
            .channel_create(ChannelCreateFailure::Refused(
                ChannelRefusal::MembershipRequired,
            )),
        _ => error,
    }
}

fn relay_refusal(message: &str) -> CliError {
    let reason = match message {
        "relay_membership_required" | "restricted: relay_membership_required" => {
            ChannelRefusal::MembershipRequired
        }
        _ if message.starts_with("policy:") => ChannelRefusal::Policy,
        _ => ChannelRefusal::NotAllowed,
    };
    CliError::Other(format!(
        "{CREATE_REFUSED}: the relay refused to create the channel: {message}"
    ))
    .channel_create(ChannelCreateFailure::Refused(reason))
}

async fn create(client: &BuzzClient, id: Uuid, request: &Request) -> Result<Value, CliError> {
    // A lost reply may have created it already: create only when absent.
    let created = if read(client, id).await.map_err(preflight_error)?.is_some() {
        false
    } else {
        if name_taken(client, request).await.map_err(preflight_error)? == Some(true) {
            return Err(name_refusal(&request.name));
        }
        let builder = buzz_sdk::build_create_channel(
            id,
            &request.name,
            Some(if request.private {
                buzz_sdk::Visibility::Private
            } else {
                buzz_sdk::Visibility::Open
            }),
            Some(buzz_sdk::ChannelKind::Stream),
            request.description.as_deref(),
            None,
            false,
        )
        .map_err(|e| CliError::Other(format!("build_create_channel failed: {e}")))?;
        match classify(
            client
                .submit_channel_create_once(client.sign_event(builder)?)
                .await,
        )? {
            Submitted::Created => true,
            Submitted::IdTaken => false,
            Submitted::NameTaken => return Err(name_refusal(&request.name)),
            Submitted::Refused(message) => return Err(relay_refusal(&message)),
            Submitted::Transient(message) => {
                return Err(CliError::Other(format!(
                    "the relay did not create the channel now; retry with the same --id: {message}"
                )))
            }
        }
    };
    let id_taken = || {
        CliError::Conflict(format!(
            "{ID_TAKEN}: channel {id} exists and you are not its owner; choose a new --id"
        ))
        .channel_create(ChannelCreateFailure::IdTaken)
    };
    let found = match read(client, id).await? {
        Some(found) => found,
        // The relay said the ID is taken, yet this key cannot read the channel.
        None if !created => return Err(id_taken()),
        None => {
            return Err(CliError::Conflict(format!(
                "channel {id} was not found after its create; retry with the same --id"
            )))
        }
    };
    if found.role != Some(MemberRole::Owner) {
        return Err(id_taken());
    }
    // An earlier attempt's channel must be the one asked for now, so a retry
    // never adopts a channel with other visibility or name than requested.
    if !created && differs(&found, request) {
        return Err(CliError::Conflict(format!(
            "{DIFFERS}: channel {id} already exists as the {} channel {:?}, which differs from this request; retry with its settings or choose a new --id",
            if found.channel.private { "private" } else { "open" },
            found.channel.name
        )).channel_create(ChannelCreateFailure::Differs));
    }
    Ok(json!({
        "channel_id": id,
        "name": found.channel.name,
        "visibility": if found.channel.private { "private" } else { "open" },
        "description": found.description,
        "archived": found.channel.archived,
        "created": created,
        "owner": true,
    }))
}

fn name_refusal(name: &str) -> CliError {
    CliError::Conflict(format!(
        "{NAME_TAKEN}: an open channel named {name:?} already exists; choose another name or make it private"
    )).channel_create(ChannelCreateFailure::Refused(ChannelRefusal::NameTaken))
}

/// Whether an existing channel's name, visibility or description differs
/// from the request.
pub(super) fn differs(found: &Found, request: &Request) -> bool {
    found.channel.name != request.name
        || found.channel.private != request.private
        || found.description != request.description
}

/// The channel as the relay's signed metadata and roster describe it.
pub(super) struct Found {
    pub channel: Channel,
    pub description: Option<String>,
    /// The relay's name rule covers it (see [`listed`]).
    pub listed: bool,
    /// The caller's role, when the roster lists the caller exactly once.
    pub role: Option<MemberRole>,
}

/// Read `id`'s relay-signed metadata and the caller's role. None when no
/// channel has this ID, or the caller cannot read it.
pub(super) async fn read(client: &BuzzClient, id: Uuid) -> Result<Option<Found>, CliError> {
    let relay = super::workspace_membership::relay_key(client).await?;
    let raw = client
        .query(&json!({"consistency": "strong", "kinds": [39000], "authors": [relay], "#d": [id.to_string()], "limit": 1}))
        .await?;
    let events: Vec<Value> = serde_json::from_str(&raw)
        .map_err(|e| CliError::Other(format!("invalid channel metadata: {e}")))?;
    let Some(event) = events.first() else {
        return Ok(None);
    };
    let trusted = serde_json::from_value::<nostr::Event>(event.clone())
        .is_ok_and(|event| event.pubkey == relay && event.verify().is_ok());
    let channel = Channel::parse(event).filter(|channel| trusted && channel.id == id);
    let channel = channel.ok_or_else(|| CliError::Other("untrusted channel metadata".into()))?;
    let description = event["tags"].as_array().and_then(|tags| {
        tags.iter()
            .find(|tag| tag[0] == "about")
            .and_then(|tag| tag[1].as_str().map(str::to_owned))
    });
    let owner: PublicKey = client.keys().public_key();
    let role = super::workspace_membership::roster_role(client, id, owner).await?;
    Ok(Some(Found {
        listed: listed(event, &channel),
        channel,
        description,
        role,
    }))
}

#[cfg(test)]
#[path = "channel_create_tests.rs"]
mod tests;
