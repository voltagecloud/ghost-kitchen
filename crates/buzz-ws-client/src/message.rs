use nostr::{Event, EventBuilder, Keys, RelayUrl, Tag};
use serde_json::value::RawValue;
use serde_json::Value;

use crate::error::WsClientError;

/// A message received from a Nostr relay.
#[derive(Debug, Clone)]
pub enum RelayMessage {
    /// An event matching an active subscription.
    Event {
        /// The subscription ID this event belongs to.
        subscription_id: String,
        /// The Nostr event payload.
        event: Box<Event>,
    },
    /// Acknowledgement of a published event.
    Ok(OkResponse),
    /// End-of-stored-events marker for a subscription.
    Eose {
        /// The subscription ID that has reached end-of-stored-events.
        subscription_id: String,
    },
    /// The relay closed a subscription, usually with an error.
    Closed {
        /// The subscription ID that was closed.
        subscription_id: String,
        /// Human-readable reason for the closure.
        message: String,
    },
    /// A human-readable notice from the relay.
    Notice {
        /// The notice text.
        message: String,
    },
    /// A NIP-42 authentication challenge from the relay.
    Auth {
        /// The challenge string to sign.
        challenge: String,
    },
    /// A NIP-45 COUNT response.
    Count {
        /// The subscription ID this count belongs to.
        subscription_id: String,
        /// The number of matching events.
        count: u64,
    },
}

/// The relay's response to a published event (NIP-01 `OK` message).
#[derive(Debug, Clone)]
pub struct OkResponse {
    /// Hex-encoded ID of the event that was acknowledged.
    pub event_id: String,
    /// Whether the relay accepted the event.
    pub accepted: bool,
    /// Human-readable reason string (empty when accepted without comment).
    pub message: String,
}

fn parse_raw_string(raw: &RawValue) -> Option<String> {
    serde_json::from_str::<String>(raw.get()).ok()
}

/// Parse a raw relay text frame into a typed [`RelayMessage`].
#[allow(clippy::result_large_err)]
pub fn parse_relay_message(text: &str) -> Result<RelayMessage, WsClientError> {
    let arr: Vec<&RawValue> = serde_json::from_str(text)?;

    let msg_type = arr
        .first()
        .copied()
        .and_then(parse_raw_string)
        .ok_or_else(|| WsClientError::UnexpectedMessage(text.to_string()))?;

    match msg_type.as_str() {
        "EVENT" => {
            let sub_id = arr
                .get(1)
                .copied()
                .and_then(parse_raw_string)
                .ok_or_else(|| WsClientError::UnexpectedMessage(text.to_string()))?;
            let event_raw = arr
                .get(2)
                .ok_or_else(|| WsClientError::UnexpectedMessage(text.to_string()))?;
            let event: Event = serde_json::from_str(event_raw.get())?;
            Ok(RelayMessage::Event {
                subscription_id: sub_id,
                event: Box::new(event),
            })
        }
        "OK" => {
            let event_id = arr
                .get(1)
                .copied()
                .and_then(parse_raw_string)
                .ok_or_else(|| WsClientError::UnexpectedMessage(text.to_string()))?;
            let accepted = arr
                .get(2)
                .and_then(|v| serde_json::from_str::<bool>(v.get()).ok())
                .unwrap_or(false);
            let message = arr
                .get(3)
                .copied()
                .and_then(parse_raw_string)
                .unwrap_or_default();
            Ok(RelayMessage::Ok(OkResponse {
                event_id,
                accepted,
                message,
            }))
        }
        "EOSE" => {
            let sub_id = arr
                .get(1)
                .copied()
                .and_then(parse_raw_string)
                .ok_or_else(|| WsClientError::UnexpectedMessage(text.to_string()))?;
            Ok(RelayMessage::Eose {
                subscription_id: sub_id,
            })
        }
        "CLOSED" => {
            let sub_id = arr
                .get(1)
                .copied()
                .and_then(parse_raw_string)
                .ok_or_else(|| WsClientError::UnexpectedMessage(text.to_string()))?;
            let message = arr
                .get(2)
                .copied()
                .and_then(parse_raw_string)
                .unwrap_or_default();
            Ok(RelayMessage::Closed {
                subscription_id: sub_id,
                message,
            })
        }
        "NOTICE" => {
            let message = arr
                .get(1)
                .copied()
                .and_then(parse_raw_string)
                .unwrap_or_default();
            Ok(RelayMessage::Notice { message })
        }
        "AUTH" => {
            let challenge = arr
                .get(1)
                .copied()
                .and_then(parse_raw_string)
                .ok_or_else(|| WsClientError::UnexpectedMessage(text.to_string()))?;
            Ok(RelayMessage::Auth { challenge })
        }
        "COUNT" => {
            let sub_id = arr
                .get(1)
                .copied()
                .and_then(parse_raw_string)
                .ok_or_else(|| WsClientError::UnexpectedMessage(text.to_string()))?;
            let count = arr
                .get(2)
                .and_then(|v| serde_json::from_str::<Value>(v.get()).ok())
                .and_then(|o| o.get("count").and_then(Value::as_u64))
                .ok_or_else(|| WsClientError::UnexpectedMessage(text.to_string()))?;
            Ok(RelayMessage::Count {
                subscription_id: sub_id,
                count,
            })
        }
        other => Err(WsClientError::UnexpectedMessage(format!(
            "unknown message type: {other}"
        ))),
    }
}

/// Builds a NIP-42 AUTH event, optionally injecting a NIP-OA auth tag.
///
/// The `auth_tag` parameter allows callers to attach a workspace-scoped
/// authorization tag (e.g. `["auth", "<token>"]`) alongside the standard
/// relay and challenge tags required by NIP-42.
pub fn build_auth_event(
    challenge: &str,
    relay_url: &str,
    keys: &Keys,
    auth_tag: Option<&Tag>,
) -> Result<Event, WsClientError> {
    let url = RelayUrl::parse(relay_url).map_err(|e| WsClientError::Url(e.to_string()))?;
    let builder = EventBuilder::auth(challenge, url);
    let builder = if let Some(tag) = auth_tag {
        builder.tags([tag.clone()])
    } else {
        builder
    };
    builder
        .sign_with_keys(keys)
        .map_err(|e| WsClientError::EventBuilder(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_relay_message_direct_event_round_trips() {
        let keys = Keys::generate();
        let event = EventBuilder::text_note("hello \"world\"\nline2")
            .sign_with_keys(&keys)
            .unwrap();
        let frame = serde_json::to_string(&("EVENT", "sub-1", &event)).unwrap();
        match parse_relay_message(&frame).unwrap() {
            RelayMessage::Event {
                subscription_id,
                event: parsed,
            } => {
                assert_eq!(subscription_id, "sub-1");
                assert_eq!(parsed.id, event.id);
                assert_eq!(parsed.content, "hello \"world\"\nline2");
            }
            other => panic!("expected Event, got {other:?}"),
        }
    }

    #[test]
    fn parse_relay_message_handles_all_control_frames_and_errors() {
        match parse_relay_message(r#"["OK","deadbeef",true,"stored \"ok\""]"#).unwrap() {
            RelayMessage::Ok(ok) => {
                assert_eq!(ok.event_id, "deadbeef");
                assert!(ok.accepted);
                assert_eq!(ok.message, "stored \"ok\"");
            }
            other => panic!("expected Ok, got {other:?}"),
        }
        assert!(matches!(
            parse_relay_message(r#"["EOSE","s1"]"#).unwrap(),
            RelayMessage::Eose { ref subscription_id } if subscription_id == "s1"
        ));
        assert!(matches!(
            parse_relay_message(r#"["CLOSED","s1","rate-limited"]"#).unwrap(),
            RelayMessage::Closed { ref subscription_id, ref message }
                if subscription_id == "s1" && message == "rate-limited"
        ));
        assert!(matches!(
            parse_relay_message(r#"["NOTICE","hi"]"#).unwrap(),
            RelayMessage::Notice { ref message } if message == "hi"
        ));
        assert!(matches!(
            parse_relay_message(r#"["AUTH","chal-1"]"#).unwrap(),
            RelayMessage::Auth { ref challenge } if challenge == "chal-1"
        ));
        assert!(matches!(
            parse_relay_message(r#"["COUNT","s1",{"count":42}]"#).unwrap(),
            RelayMessage::Count { ref subscription_id, count: 42 } if subscription_id == "s1"
        ));
        assert!(matches!(
            parse_relay_message(r#"["EVENT","s1"]"#).unwrap_err(),
            WsClientError::UnexpectedMessage(_)
        ));
        assert!(matches!(
            parse_relay_message(r#"["BOGUS"]"#).unwrap_err(),
            WsClientError::UnexpectedMessage(ref m) if m.contains("BOGUS")
        ));
    }
}
