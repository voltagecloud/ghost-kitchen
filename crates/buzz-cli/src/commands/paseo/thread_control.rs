//! `buzz paseo thread-control`: pause or resume every agent in a thread
//! (Decision 5 of `voltage/paseo-public-workspaces.md`). The **Pause all
//! agents** and **Resume** buttons of the Buzz threads plugin run it as the
//! daemon's gateway key.
//!
//! The control is a kind 9 direct reply to the thread root (one
//! `reply`-marked `e` tag, as `buzz_sdk::progress` posts summaries) with one
//! `["buzz-thread-control", "1", "stop" | "resume"]` tag: the shape
//! `buzz_sdk::thread_control::parse` accepts, so harnesses honor it.
//! Harnesses and readers count it only when its signer passes the human test
//! (`buzz_sdk::sharing::human::human_principal`); the daemon's gateway counts
//! as its owner while its delegation is live. An agent cannot pause or
//! resume, and this command refuses to run under `BUZZ_AUTH_TAG`.
use buzz_sdk::progress::{THREAD_CONTROL_TAG, VERSION};
use buzz_sdk::thread_control;
use nostr::{EventBuilder, EventId, Kind, Tag};
use serde_json::json;
use uuid::Uuid;

use crate::{
    client::{normalize_write_response, BuzzClient},
    error::CliError,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Action {
    /// Pause every agent in the thread.
    Stop,
    /// Let the thread's agents work again.
    Resume,
}

impl Action {
    /// The SDK action, whose wire value the harness parses.
    fn sdk(self) -> thread_control::Action {
        match self {
            Action::Stop => thread_control::Action::Stop,
            Action::Resume => thread_control::Action::Resume,
        }
    }

    fn as_str(self) -> &'static str {
        self.sdk().as_str()
    }

    /// The visible text of the control, for readers without the plugin.
    fn text(self) -> &'static str {
        match self {
            Action::Stop => "Paused all agents in this thread.",
            Action::Resume => "Resumed the agents in this thread.",
        }
    }
}

#[derive(clap::Args)]
pub(crate) struct ThreadControlArgs {
    /// The thread's channel.
    #[arg(long)]
    channel: Uuid,
    /// The thread root event id.
    #[arg(long)]
    root: EventId,
    /// `stop` pauses every agent in the thread; `resume` lets them work again.
    #[arg(long, value_enum)]
    action: Action,
}

/// The unsigned control event for `action` in the thread `root` of `channel`.
pub(crate) fn control(
    channel: Uuid,
    root: EventId,
    action: Action,
) -> Result<EventBuilder, CliError> {
    let tags = [
        vec!["h".to_owned(), channel.to_string()],
        vec![
            "e".to_owned(),
            root.to_hex(),
            String::new(),
            "reply".to_owned(),
        ],
        vec![
            THREAD_CONTROL_TAG.to_owned(),
            VERSION.to_owned(),
            action.as_str().to_owned(),
        ],
    ]
    .into_iter()
    .map(Tag::parse)
    .collect::<Result<Vec<_>, _>>()
    .map_err(|e| CliError::Other(format!("invalid control tag: {e}")))?;
    Ok(EventBuilder::new(Kind::Custom(9), action.text()).tags(tags))
}

/// Sign and publish the control; print `{event_id, accepted, message, action}`.
pub(super) async fn dispatch(args: ThreadControlArgs, client: &BuzzClient) -> Result<(), CliError> {
    if client.auth_tag().is_some() {
        return Err(CliError::Auth(
            "an agent cannot pause or resume a thread".into(),
        ));
    }
    let event = client.sign_event(control(args.channel, args.root, args.action)?)?;
    let raw = client.submit_event(event).await?;
    let mut response: serde_json::Value =
        serde_json::from_str(&normalize_write_response(&raw)).unwrap_or_default();
    if response
        .get("accepted")
        .and_then(serde_json::Value::as_bool)
        != Some(true)
    {
        return Err(CliError::Relay {
            status: 400,
            body: raw,
        });
    }
    response["action"] = json!(args.action.as_str());
    println!("{response}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::Keys;

    /// The pause control event shape: kind 9, the channel, one `reply`-marked
    /// `e` tag naming the root, and the control tag, with no `auth` tag.
    #[test]
    fn controls_are_direct_replies_with_one_control_tag() {
        let (channel, root) = (Uuid::new_v4(), EventId::all_zeros());
        for (action, value) in [(Action::Stop, "stop"), (Action::Resume, "resume")] {
            let event = control(channel, root, action)
                .unwrap()
                .sign_with_keys(&Keys::generate())
                .unwrap();
            let tags: Vec<Vec<String>> = event
                .tags
                .iter()
                .map(|tag| tag.as_slice().to_vec())
                .collect();
            assert_eq!(event.kind.as_u16(), 9);
            assert_eq!(
                tags,
                [
                    vec!["h".to_owned(), channel.to_string()],
                    vec![
                        "e".to_owned(),
                        root.to_hex(),
                        String::new(),
                        "reply".to_owned()
                    ],
                    vec![
                        "buzz-thread-control".to_owned(),
                        "1".to_owned(),
                        value.to_owned()
                    ],
                ]
            );
            assert!(!event.content.is_empty());
        }
    }

    /// The control this command publishes is one the harness honors: it
    /// round-trips through `buzz_sdk::thread_control::parse` with the same
    /// channel, root and action, so the two cannot drift.
    #[test]
    fn controls_parse_as_the_harness_parses_them() {
        let (channel, root) = (Uuid::new_v4(), EventId::from_byte_array([7; 32]));
        let keys = Keys::generate();
        for (action, expected) in [
            (Action::Stop, thread_control::Action::Stop),
            (Action::Resume, thread_control::Action::Resume),
        ] {
            let event = control(channel, root, action)
                .unwrap()
                .sign_with_keys(&keys)
                .unwrap();
            let parsed = thread_control::parse(&event).expect("the harness parses the control");
            assert_eq!(parsed.channel, channel);
            assert_eq!(parsed.root, root);
            assert_eq!(parsed.action, expected);
            assert_eq!(parsed.author, keys.public_key());
            assert_eq!(parsed.id, event.id);
        }
    }
}
