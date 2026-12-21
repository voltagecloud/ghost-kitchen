//! Typed HTTP `/events` write acknowledgement contract.
//!
//! Shared between `buzz-relay` (which produces `POST /events` responses) and
//! Buzz clients (`buzz-cli`) so callers decode `event_id`, `accepted`,
//! `duplicate:...`, and `response:{...}` messages cleanly without probing raw
//! `serde_json::Value` trees.

use serde::{de::DeserializeOwned, Deserialize, Serialize};

/// HTTP write acknowledgement returned by `POST /events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayWriteAck {
    /// Hex-encoded event ID acknowledged by the relay.
    #[serde(default)]
    pub event_id: String,
    /// Whether the relay accepted the event.
    #[serde(default)]
    pub accepted: bool,
    /// Status or structured result message (`""`, `"duplicate:..."`,
    /// `"response:{...}"`, or plain text).
    #[serde(default)]
    pub message: String,
}

/// Deserialization view that requires an explicit `accepted: bool` field.
#[derive(Deserialize)]
struct StrictRelayWriteAck {
    #[serde(default)]
    event_id: String,
    accepted: bool,
    #[serde(default)]
    message: String,
}

/// Deserialization view that detects whether either `event_id` or `accepted`
/// was actually present in the JSON object.
#[derive(Deserialize)]
struct OptionalRelayWriteAck {
    #[serde(default)]
    event_id: Option<String>,
    #[serde(default)]
    accepted: Option<bool>,
    #[serde(default)]
    message: Option<String>,
}

/// A `duplicate` or `duplicate:<detail>` acknowledgement message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateAck {
    detail: Option<String>,
}

impl DuplicateAck {
    /// Prefix emitted by relays for duplicate or dominated writes.
    pub const PREFIX: &'static str = "duplicate:";

    /// Parse `raw` as a duplicate marker (`"duplicate"` or `"duplicate:..."`).
    pub fn parse(raw: &str) -> Option<Self> {
        if raw == "duplicate" {
            Some(Self { detail: None })
        } else {
            raw.strip_prefix(Self::PREFIX).map(|rest| {
                let trimmed = rest.trim();
                Self {
                    detail: (!trimmed.is_empty()).then(|| trimmed.to_owned()),
                }
            })
        }
    }

    /// Optional detail string following `duplicate:`.
    pub fn detail(&self) -> Option<&str> {
        self.detail.as_deref()
    }
}

/// A structured `response:{...}` JSON object carried in [`RelayWriteAck::message`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteAckResponse {
    payload: serde_json::Map<String, serde_json::Value>,
}

impl WriteAckResponse {
    /// Prefix used by relay command executors for structured JSON payloads.
    pub const PREFIX: &'static str = "response:";

    /// Parse `raw` if it starts with `response:` followed by a JSON object.
    pub fn parse(raw: &str) -> Option<Self> {
        let json_part = raw.strip_prefix(Self::PREFIX)?;
        let serde_json::Value::Object(payload) = serde_json::from_str(json_part).ok()? else {
            return None;
        };
        Some(Self { payload })
    }

    /// Format a serializable payload into the wire `response:{...}` string.
    pub fn encode<T: Serialize>(value: &T) -> Result<String, serde_json::Error> {
        let json = serde_json::to_string(value)?;
        Ok(format!("{}{json}", Self::PREFIX))
    }

    /// Return a string field from the JSON response object.
    pub fn get_str(&self, field: &str) -> Option<&str> {
        self.payload.get(field).and_then(serde_json::Value::as_str)
    }

    /// Return a boolean field from the JSON response object.
    pub fn get_bool(&self, field: &str) -> Option<bool> {
        self.payload.get(field).and_then(serde_json::Value::as_bool)
    }

    /// Deserialize the response object into a caller-defined type.
    pub fn deserialize<T: DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
        serde_json::from_value(serde_json::Value::Object(self.payload.clone()))
    }

    /// Borrow the underlying JSON object map.
    pub fn as_map(&self) -> &serde_json::Map<String, serde_json::Value> {
        &self.payload
    }
}

/// Semantic classification of [`RelayWriteAck::message`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteAckMessage {
    /// Empty status message.
    Empty,
    /// Relay reported the event as a duplicate or dominated replaceable head.
    Duplicate(DuplicateAck),
    /// Relay returned a structured `response:{...}` command payload.
    Response(WriteAckResponse),
    /// Unstructured protocol or human-readable message (e.g. rejection reason).
    Text(String),
}

impl WriteAckMessage {
    /// Classify a raw acknowledgement message string.
    pub fn parse(raw: &str) -> Self {
        if raw.is_empty() {
            return Self::Empty;
        }
        if let Some(dup) = DuplicateAck::parse(raw) {
            return Self::Duplicate(dup);
        }
        if let Some(response) = WriteAckResponse::parse(raw) {
            return Self::Response(response);
        }
        Self::Text(raw.to_owned())
    }

    /// Return `true` if this message indicates a duplicate or dominated write.
    pub fn is_duplicate(&self) -> bool {
        matches!(self, Self::Duplicate(_))
    }

    /// Return the parsed [`WriteAckResponse`] if this is a `response:{...}` message.
    pub fn as_response(&self) -> Option<&WriteAckResponse> {
        match self {
            Self::Response(response) => Some(response),
            _ => None,
        }
    }
}

impl RelayWriteAck {
    /// Construct a write acknowledgement from its three wire fields.
    pub fn new(event_id: impl Into<String>, accepted: bool, message: impl Into<String>) -> Self {
        Self {
            event_id: event_id.into(),
            accepted,
            message: message.into(),
        }
    }

    /// Parse a JSON write acknowledgement, defaulting omitted fields.
    pub fn parse(raw: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(raw)
    }

    /// Parse a JSON write acknowledgement that explicitly contains `accepted`.
    ///
    /// Use this when missing `accepted` must be treated as an ambiguous outcome
    /// rather than an explicit relay rejection.
    pub fn parse_strict(raw: &str) -> Result<Self, serde_json::Error> {
        let strict: StrictRelayWriteAck = serde_json::from_str(raw)?;
        Ok(Self {
            event_id: strict.event_id,
            accepted: strict.accepted,
            message: strict.message,
        })
    }

    /// Parse a JSON write acknowledgement only if at least one of `event_id` or
    /// `accepted` is present in the object.
    pub fn parse_if_present(raw: &str) -> Option<Self> {
        let raw_ack: OptionalRelayWriteAck = serde_json::from_str(raw).ok()?;
        if raw_ack.event_id.is_some() || raw_ack.accepted.is_some() {
            Some(Self {
                event_id: raw_ack.event_id.unwrap_or_default(),
                accepted: raw_ack.accepted.unwrap_or(false),
                message: raw_ack.message.unwrap_or_default(),
            })
        } else {
            None
        }
    }

    /// Parse [`Self::message`] into a typed [`WriteAckMessage`].
    pub fn parsed_message(&self) -> WriteAckMessage {
        WriteAckMessage::parse(&self.message)
    }

    /// Return `true` when [`Self::message`] reports a duplicate/dominated write.
    pub fn is_duplicate(&self) -> bool {
        self.parsed_message().is_duplicate()
    }

    /// Extract a string field from a `response:{...}` message, if present.
    pub fn response_field(&self, field: &str) -> Option<String> {
        self.parsed_message()
            .as_response()?
            .get_str(field)
            .map(str::to_owned)
    }

    /// Deserialize a `response:{...}` message into a caller-defined type.
    ///
    /// Returns `None` if `message` is not a `response:{...}` JSON object.
    pub fn response_as<T: DeserializeOwned>(&self) -> Option<Result<T, serde_json::Error>> {
        self.parsed_message()
            .as_response()
            .map(WriteAckResponse::deserialize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ack_round_trips_and_classifies_empty_message() {
        let ack = RelayWriteAck::new("abc123", true, "");
        let json = serde_json::to_string(&ack).expect("serialize");
        let parsed = RelayWriteAck::parse(&json).expect("parse");
        assert_eq!(parsed, ack);
        assert_eq!(parsed.parsed_message(), WriteAckMessage::Empty);
        assert!(!parsed.is_duplicate());
    }

    #[test]
    fn duplicate_messages_parse_with_and_without_detail() {
        let bare =
            RelayWriteAck::parse(r#"{"event_id":"e1","accepted":true,"message":"duplicate"}"#)
                .expect("parse");
        assert!(bare.is_duplicate());
        assert_eq!(
            bare.parsed_message(),
            WriteAckMessage::Duplicate(DuplicateAck { detail: None })
        );

        let colon =
            RelayWriteAck::parse(r#"{"event_id":"e1","accepted":true,"message":"duplicate:"}"#)
                .expect("parse");
        assert!(colon.is_duplicate());
        assert_eq!(
            colon.parsed_message(),
            WriteAckMessage::Duplicate(DuplicateAck { detail: None })
        );

        let detailed = RelayWriteAck::parse(
            r#"{"event_id":"e1","accepted":true,"message":"duplicate: channel already exists"}"#,
        )
        .expect("parse");
        assert!(detailed.is_duplicate());
        match detailed.parsed_message() {
            WriteAckMessage::Duplicate(dup) => {
                assert_eq!(dup.detail(), Some("channel already exists"));
            }
            other => panic!("expected Duplicate, got {other:?}"),
        }
    }

    #[test]
    fn response_prefix_parses_fields_and_typed_structs() {
        #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
        struct DmOpenAck {
            channel_id: String,
            created: bool,
        }

        let encoded = WriteAckResponse::encode(&DmOpenAck {
            channel_id: "ch-42".into(),
            created: true,
        })
        .expect("encode");
        let ack = RelayWriteAck::new("e1", true, encoded);

        assert_eq!(ack.response_field("channel_id").as_deref(), Some("ch-42"));
        assert_eq!(ack.response_field("missing"), None);
        let typed = ack
            .response_as::<DmOpenAck>()
            .expect("response payload")
            .expect("deserialize DmOpenAck");
        assert_eq!(
            typed,
            DmOpenAck {
                channel_id: "ch-42".into(),
                created: true,
            }
        );
    }

    #[test]
    fn malformed_response_prefix_falls_back_to_text() {
        let ack = RelayWriteAck::new("e1", true, "response:not-json");
        assert_eq!(
            ack.parsed_message(),
            WriteAckMessage::Text("response:not-json".into())
        );

        let array_resp = RelayWriteAck::new("e1", true, "response:[1,2,3]");
        assert_eq!(
            array_resp.parsed_message(),
            WriteAckMessage::Text("response:[1,2,3]".into())
        );
    }

    #[test]
    fn parse_strict_distinguishes_missing_accepted_from_explicit_false() {
        assert!(RelayWriteAck::parse_strict("{}").is_err());
        assert!(RelayWriteAck::parse_strict(r#"{"event_id":"abc"}"#).is_err());

        let rejected =
            RelayWriteAck::parse_strict(r#"{"accepted":false,"message":"blocked: test"}"#)
                .expect("explicit false parses");
        assert!(!rejected.accepted);
        assert_eq!(rejected.message, "blocked: test");
    }

    #[test]
    fn parse_if_present_requires_event_id_or_accepted() {
        assert_eq!(RelayWriteAck::parse_if_present("{}"), None);
        assert_eq!(RelayWriteAck::parse_if_present("not json"), None);
        assert_eq!(
            RelayWriteAck::parse_if_present(r#"{"accepted":true}"#),
            Some(RelayWriteAck::new("", true, ""))
        );
        assert_eq!(
            RelayWriteAck::parse_if_present(r#"{"event_id":"abc"}"#),
            Some(RelayWriteAck::new("abc", false, ""))
        );
    }
}
