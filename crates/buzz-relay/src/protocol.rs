//! NIP-01 client/relay message parsing and formatting.

use nostr::{Event, Filter};
use serde::Serialize;
use serde_json::Value;

use crate::error::{RelayError, Result};

/// NIP-11 advertised limit: subscription IDs longer than this are rejected.
const MAX_SUB_ID_LENGTH: usize = 256;

/// NIP-11 advertised limit: REQ messages with more filters than this are rejected.
const MAX_FILTERS_PER_REQ: usize = 10;

/// Maximum number of entries in a single filter's `kinds` array to bound
/// subscription index fan-out (`channel_kind_index` / `global_kind_index`).
const MAX_KINDS_PER_FILTER: usize = 64;

/// Reject filters whose raw JSON `kinds` array exceeds [`MAX_KINDS_PER_FILTER`]
/// before deserialization or subscription registration.
fn enforce_filter_kinds_bound(filters: &[serde_json::Value]) -> Result<()> {
    for filter in filters {
        if let Some(kinds) = filter.get("kinds").and_then(Value::as_array) {
            if kinds.len() > MAX_KINDS_PER_FILTER {
                return Err(RelayError::InvalidMessage(format!(
                    "filter contains {} kinds, maximum is {MAX_KINDS_PER_FILTER}",
                    kinds.len()
                )));
            }
        }
    }
    Ok(())
}

/// A message sent by a NIP-01 client to the relay.
#[derive(Debug, Clone)]
pub enum ClientMessage {
    /// An EVENT message submitting a signed Nostr event.
    Event(Event),
    /// Replace an enabled gateway delegation only at the named canonical revision.
    GatewayRenew {
        /// Signed replacement delegation.
        event: Event,
        /// Exact revision the owner retained.
        expected: nostr::EventId,
    },
    /// A REQ message opening a subscription with one or more filters.
    Req {
        /// The client-assigned subscription identifier.
        sub_id: String,
        /// The filters that determine which events are delivered.
        filters: Vec<Filter>,
        /// Optional per-filter composite cursor tiebreaks from raw extension fields.
        before_ids: Vec<Option<Vec<u8>>>,
        /// Per-filter authority reads pinned to the writer by `consistency:strong`.
        writer_reads: Vec<bool>,
    },
    /// A REQ whose single filter is a NIP-AR sync (`"artifact":"current"`).
    /// An invalid sync filter is answered with `CLOSED`, so the parse error
    /// travels to the handler.
    ArtifactSync {
        /// The client-assigned subscription identifier.
        sub_id: String,
        /// The parsed sync filter, or the reason it is invalid.
        filter: std::result::Result<buzz_core::artifact_sync::ArtifactSyncFilter, &'static str>,
    },
    /// A CLOSE message cancelling an active subscription.
    Close(String),
    /// A COUNT message requesting aggregate counts (NIP-45).
    Count {
        /// The client-assigned subscription identifier.
        sub_id: String,
        /// The filters to count against.
        filters: Vec<Filter>,
    },
    /// An AUTH message responding to a NIP-42 challenge.
    Auth(Event),
}

/// Artifact views other than `current` (a sync on `REQ`) are HTTP-only;
/// reject rather than silently drop their predicates on the generic path.
fn reject_artifact_query_filters(filters: &[serde_json::Value]) -> Result<()> {
    use buzz_core::artifact::{route_filter, FilterRoute};
    for filter in filters {
        match route_filter(filter) {
            FilterRoute::Generic => {}
            FilterRoute::Artifact => {
                return Err(RelayError::InvalidMessage(
                    "only artifact \"current\" has a REQ form; other views require HTTP /query or /count".into(),
                ))
            }
            FilterRoute::Rejected(reason) => return Err(RelayError::InvalidMessage(reason.into())),
        }
    }
    Ok(())
}

impl ClientMessage {
    /// Parse a raw JSON WebSocket frame into a [`ClientMessage`].
    pub fn parse(raw: &str) -> Result<Self> {
        let value: Value = serde_json::from_str(raw)
            .map_err(|e| RelayError::InvalidMessage(format!("JSON parse error: {e}")))?;

        let arr = match value {
            Value::Array(arr) => arr,
            _ => {
                return Err(RelayError::InvalidMessage(
                    "expected JSON array".to_string(),
                ));
            }
        };

        let mut iter = arr.into_iter();
        let Some(first) = iter.next() else {
            return Err(RelayError::InvalidMessage("empty array".to_string()));
        };

        let Value::String(msg_type) = first else {
            return Err(RelayError::InvalidMessage(
                "first element must be a string".to_string(),
            ));
        };

        match msg_type.as_str() {
            "EVENT" => {
                let Some(event_val) = iter.next() else {
                    return Err(RelayError::InvalidMessage(
                        "EVENT requires event object".to_string(),
                    ));
                };
                let event: Event = serde_json::from_value(event_val)
                    .map_err(|e| RelayError::InvalidMessage(format!("invalid event: {e}")))?;
                Ok(ClientMessage::Event(event))
            }
            "GATEWAY_RENEW" => {
                let (Some(expected_val), Some(event_val), None) =
                    (iter.next(), iter.next(), iter.next())
                else {
                    return Err(RelayError::InvalidMessage(
                        "GATEWAY_RENEW requires an expected revision and signed event".into(),
                    ));
                };
                let expected = expected_val
                    .as_str()
                    .and_then(|id| nostr::EventId::from_hex(id).ok())
                    .ok_or_else(|| RelayError::InvalidMessage("invalid gateway revision".into()))?;
                let event = serde_json::from_value(event_val)
                    .map_err(|e| RelayError::InvalidMessage(format!("invalid event: {e}")))?;
                Ok(ClientMessage::GatewayRenew { event, expected })
            }
            "REQ" => {
                let Some(sub_val) = iter.next() else {
                    return Err(RelayError::InvalidMessage(
                        "REQ requires sub_id".to_string(),
                    ));
                };
                let Value::String(sub_id) = sub_val else {
                    return Err(RelayError::InvalidMessage(
                        "REQ sub_id must be a string".to_string(),
                    ));
                };
                if sub_id.is_empty() {
                    return Err(RelayError::InvalidMessage(
                        "REQ sub_id must not be empty".to_string(),
                    ));
                }
                // Enforce NIP-11 advertised max_subid_length: 256
                if sub_id.len() > MAX_SUB_ID_LENGTH {
                    return Err(RelayError::InvalidMessage(format!(
                        "REQ sub_id exceeds maximum length of {MAX_SUB_ID_LENGTH} bytes"
                    )));
                }
                let filter_values: Vec<Value> = iter.collect();
                if filter_values
                    .iter()
                    .any(buzz_core::artifact_sync::is_sync_filter)
                {
                    let filter = match filter_values.as_slice() {
                        [filter] => buzz_core::artifact_sync::parse_sync(filter),
                        _ => Err("sync requires exactly one filter"),
                    };
                    return Ok(ClientMessage::ArtifactSync { sub_id, filter });
                }
                reject_artifact_query_filters(&filter_values)?;

                // Enforce NIP-11 advertised max_filters: 10
                if filter_values.len() > MAX_FILTERS_PER_REQ {
                    return Err(RelayError::InvalidMessage(format!(
                        "REQ contains {} filters, maximum is {MAX_FILTERS_PER_REQ}",
                        filter_values.len()
                    )));
                }
                enforce_filter_kinds_bound(&filter_values)?;
                // Inspect extension fields before moving each Value into Filter
                // deserialization, then report Filter errors first so error
                // precedence stays identical to deserializing filters first.
                let before_id_results: Vec<Result<Option<Vec<u8>>>> = filter_values
                    .iter()
                    .map(|value| {
                        let Some(raw) = value.get("before_id") else {
                            return Ok(None);
                        };
                        if value.get("until").is_none() {
                            return Err(RelayError::InvalidMessage(
                                "before_id requires until to be set".to_string(),
                            ));
                        }
                        let Some(hex) = raw.as_str() else {
                            return Err(RelayError::InvalidMessage(
                                "before_id must be a 64-char hex event id".to_string(),
                            ));
                        };
                        let bytes = hex::decode(hex).map_err(|_| {
                            RelayError::InvalidMessage(
                                "before_id must be a 64-char hex event id".to_string(),
                            )
                        })?;
                        if bytes.len() != 32 {
                            return Err(RelayError::InvalidMessage(
                                "before_id must be a 64-char hex event id".to_string(),
                            ));
                        }
                        Ok(Some(bytes))
                    })
                    .collect();
                let writer_read_results: Vec<Result<bool>> = filter_values
                    .iter()
                    .map(|filter| match filter.get("consistency") {
                        None => Ok(false),
                        Some(Value::String(value)) if value == "strong" => Ok(true),
                        Some(_) => Err(RelayError::InvalidMessage(
                            "consistency must be \"strong\" when present".into(),
                        )),
                    })
                    .collect();
                let filters: Vec<Filter> = filter_values
                    .into_iter()
                    .map(|v| {
                        serde_json::from_value(v)
                            .map_err(|e| RelayError::InvalidMessage(format!("invalid filter: {e}")))
                    })
                    .collect::<Result<Vec<_>>>()?;
                let before_ids = before_id_results.into_iter().collect::<Result<Vec<_>>>()?;
                let writer_reads = writer_read_results
                    .into_iter()
                    .collect::<Result<Vec<_>>>()?;
                Ok(ClientMessage::Req {
                    sub_id,
                    filters,
                    before_ids,
                    writer_reads,
                })
            }
            "COUNT" => {
                let Some(sub_val) = iter.next() else {
                    return Err(RelayError::InvalidMessage(
                        "COUNT requires sub_id".to_string(),
                    ));
                };
                let Value::String(sub_id) = sub_val else {
                    return Err(RelayError::InvalidMessage(
                        "COUNT sub_id must be a string".to_string(),
                    ));
                };
                if sub_id.is_empty() {
                    return Err(RelayError::InvalidMessage(
                        "COUNT sub_id must not be empty".to_string(),
                    ));
                }
                if sub_id.len() > MAX_SUB_ID_LENGTH {
                    return Err(RelayError::InvalidMessage(format!(
                        "COUNT sub_id exceeds maximum length of {MAX_SUB_ID_LENGTH} bytes"
                    )));
                }
                let filter_values: Vec<Value> = iter.collect();
                reject_artifact_query_filters(&filter_values)?;

                if filter_values.len() > MAX_FILTERS_PER_REQ {
                    return Err(RelayError::InvalidMessage(format!(
                        "COUNT contains {} filters, maximum is {MAX_FILTERS_PER_REQ}",
                        filter_values.len()
                    )));
                }
                enforce_filter_kinds_bound(&filter_values)?;
                let filters: Vec<Filter> = filter_values
                    .into_iter()
                    .map(|v| {
                        serde_json::from_value(v)
                            .map_err(|e| RelayError::InvalidMessage(format!("invalid filter: {e}")))
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(ClientMessage::Count { sub_id, filters })
            }
            "CLOSE" => {
                let Some(sub_val) = iter.next() else {
                    return Err(RelayError::InvalidMessage(
                        "CLOSE requires sub_id".to_string(),
                    ));
                };
                let Value::String(sub_id) = sub_val else {
                    return Err(RelayError::InvalidMessage(
                        "CLOSE sub_id must be a string".to_string(),
                    ));
                };
                Ok(ClientMessage::Close(sub_id))
            }
            "AUTH" => {
                let Some(event_val) = iter.next() else {
                    return Err(RelayError::InvalidMessage(
                        "AUTH requires event object".to_string(),
                    ));
                };
                let event: Event = serde_json::from_value(event_val)
                    .map_err(|e| RelayError::InvalidMessage(format!("invalid auth event: {e}")))?;
                Ok(ClientMessage::Auth(event))
            }
            other => Err(RelayError::InvalidMessage(format!(
                "unknown message type: {other}"
            ))),
        }
    }
}

#[derive(Serialize)]
struct CountPayload {
    count: u64,
}

/// Helpers for formatting NIP-01 relay-to-client messages as JSON strings.
pub struct RelayMessage;

impl RelayMessage {
    /// Format an AUTH challenge message.
    pub fn auth_challenge(challenge: &str) -> String {
        serde_json::to_string(&("AUTH", challenge))
            .expect("SAFETY: tuple serialization of &str is infallible")
    }

    /// Format an EVENT message delivering an event to a subscriber.
    pub fn event(sub_id: &str, event: &Event) -> String {
        serde_json::to_string(&("EVENT", sub_id, event))
            .expect("SAFETY: nostr::Event serialization is infallible for well-formed events")
    }

    /// Format a NOTICE message with a human-readable string.
    pub fn notice(message: &str) -> String {
        serde_json::to_string(&("NOTICE", message))
            .expect("SAFETY: tuple serialization of &str is infallible")
    }

    /// Format an EOSE (End of Stored Events) message for a subscription.
    pub fn eose(sub_id: &str) -> String {
        serde_json::to_string(&("EOSE", sub_id))
            .expect("SAFETY: tuple serialization of &str is infallible")
    }

    /// Format an OK message acknowledging an EVENT submission.
    pub fn ok(event_id: &str, accepted: bool, message: &str) -> String {
        serde_json::to_string(&("OK", event_id, accepted, message))
            .expect("SAFETY: tuple serialization of primitives is infallible")
    }

    /// Format a CLOSED message indicating a subscription was terminated by the relay.
    pub fn closed(sub_id: &str, message: &str) -> String {
        serde_json::to_string(&("CLOSED", sub_id, message))
            .expect("SAFETY: tuple serialization of &str is infallible")
    }

    /// Format a COUNT response (NIP-45).
    pub fn count(sub_id: &str, count: u64) -> String {
        serde_json::to_string(&("COUNT", sub_id, CountPayload { count }))
            .expect("SAFETY: COUNT payload serialization is infallible")
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn non_artifact_extensions_keep_existing_ws_behavior() {
        for command in ["REQ", "COUNT"] {
            let request = serde_json::json!([command, "projects", {"kinds":[30621],"#buzz-channel":["channel"]}]);
            assert!(super::ClientMessage::parse(&request.to_string()).is_ok());
        }
    }

    #[test]
    fn artifact_live_filters_preserved_extensions_rejected() {
        let id = "f".repeat(64);
        for request in [
            r##"["REQ","ar",{"kinds":[45010,45011],"#h":["channel"]}]"##.to_owned(),
            format!(r##"["REQ","ar",{{"ids":["{id}"],"#h":["channel"]}}]"##),
        ] {
            assert!(super::ClientMessage::parse(&request).is_ok(), "{request}");
        }
        for request in [
            r##"["REQ","ar",{"artifact":"history","#d":["artifact"]}]"##.to_owned(),
            r##"["REQ","ar",{"kinds":[45010],"#project":["project"]}]"##.to_owned(),
            r##"["COUNT","ar",{"artifact":"current"}]"##.to_owned(),
            // No `kinds` may match artifacts, so the predicate cannot be dropped.
            format!(r##"["REQ","ar",{{"ids":["{id}"],"#project":["P"]}}]"##),
            format!(r##"["COUNT","ar",{{"ids":["{id}"],"#project":["P"]}}]"##),
        ] {
            assert!(super::ClientMessage::parse(&request).is_err(), "{request}");
        }
    }

    /// A sync filter becomes its own message, even when invalid, so the
    /// handler can answer with `CLOSED`. COUNT has no sync mode.
    #[test]
    fn sync_filters_route_to_artifact_sync() {
        let h = uuid::Uuid::new_v4();
        let sync = format!(r##"{{"artifact":"current","#h":["{h}"]}}"##);
        let parsed = super::ClientMessage::parse(&format!(r#"["REQ","s",{sync}]"#)).unwrap();
        assert!(matches!(
            parsed,
            super::ClientMessage::ArtifactSync { ref sub_id, filter: Ok(ref f) } if sub_id == "s" && f.channels == [h]
        ));
        for request in [
            format!(r#"["REQ","s",{sync},{{"kinds":[1]}}]"#),
            r#"["REQ","s",{"artifact":"current"}]"#.to_owned(),
        ] {
            assert!(
                matches!(
                    super::ClientMessage::parse(&request).unwrap(),
                    super::ClientMessage::ArtifactSync { filter: Err(_), .. }
                ),
                "{request}"
            );
        }
        assert!(super::ClientMessage::parse(&format!(r#"["COUNT","c",{sync}]"#)).is_err());
    }

    use super::*;
    use buzz_core::test_helpers::make_event;
    use nostr::{EventBuilder, Keys, Kind};

    fn make_auth_event(keys: &Keys, challenge: &str, relay: &str) -> Event {
        let url: nostr::RelayUrl = relay.parse().expect("url");
        EventBuilder::auth(challenge, url)
            .sign_with_keys(keys)
            .expect("sign")
    }

    // Type alias to avoid clippy::type_complexity warning on the test case table.
    // The tuple holds: raw JSON string + a boxed checker closure.
    type ParseCase<'a> = (&'a str, Box<dyn Fn(ClientMessage)>);

    #[test]
    fn parse_valid_messages() {
        let keys = Keys::generate();
        let event = make_event(Kind::TextNote);
        let auth_event = make_auth_event(&keys, "challenge", "wss://relay.example.com");
        let filter = Filter::new().kind(Kind::TextNote);

        let cases: &[ParseCase<'_>] = &[
            (
                &serde_json::json!(["EVENT", serde_json::to_value(&event).unwrap()]).to_string(),
                Box::new(move |m| match m {
                    ClientMessage::Event(e) => assert_eq!(e.id, event.id),
                    _ => panic!("expected Event"),
                }),
            ),
            (
                &serde_json::json!(["REQ", "sub1", serde_json::to_value(&filter).unwrap()])
                    .to_string(),
                Box::new(|m| match m {
                    ClientMessage::Req {
                        sub_id, filters, ..
                    } => {
                        assert_eq!(sub_id, "sub1");
                        assert_eq!(filters.len(), 1);
                    }
                    _ => panic!("expected Req"),
                }),
            ),
            (
                r#"["CLOSE", "sub1"]"#,
                Box::new(|m| match m {
                    ClientMessage::Close(id) => assert_eq!(id, "sub1"),
                    _ => panic!("expected Close"),
                }),
            ),
            (
                &serde_json::json!(["AUTH", serde_json::to_value(&auth_event).unwrap()])
                    .to_string(),
                Box::new(move |m| match m {
                    ClientMessage::Auth(e) => assert_eq!(e.id, auth_event.id),
                    _ => panic!("expected Auth"),
                }),
            ),
        ];

        for (raw, check) in cases {
            let msg = ClientMessage::parse(raw).expect("parse");
            check(msg);
        }
    }

    #[test]
    fn parse_req_multiple_filters() {
        let f1 = Filter::new().kind(Kind::TextNote);
        let f2 = Filter::new().kind(Kind::Metadata);
        let raw = serde_json::json!([
            "REQ",
            "sub2",
            serde_json::to_value(&f1).unwrap(),
            serde_json::to_value(&f2).unwrap()
        ])
        .to_string();
        match ClientMessage::parse(&raw).unwrap() {
            ClientMessage::Req {
                sub_id, filters, ..
            } => {
                assert_eq!(sub_id, "sub2");
                assert_eq!(filters.len(), 2);
            }
            _ => panic!("expected Req"),
        }
    }

    #[test]
    fn req_consistency_preserves_filter_alignment_and_rejects_unknown_modes() {
        let value = serde_json::json!(["REQ", "authority", {"kinds":[9]},
            {"kinds":[30181], "consistency":"strong"}, {"kinds":[0]}]);
        let ClientMessage::Req { writer_reads, .. } =
            ClientMessage::parse(&value.to_string()).unwrap()
        else {
            panic!("expected REQ");
        };
        assert_eq!(writer_reads, vec![false, true, false]);
        for bad in [
            serde_json::json!("eventual"),
            serde_json::json!(true),
            serde_json::json!(null),
        ] {
            let value =
                serde_json::json!(["REQ", "authority", {"kinds":[30181], "consistency":bad}]);
            assert!(ClientMessage::parse(&value.to_string()).is_err());
        }
    }

    #[test]
    fn parse_req_composite_cursor_preserves_filter_alignment() {
        let raw = serde_json::json!([
            "REQ",
            "sub-cursor",
            { "kinds": [9] },
            {
                "kinds": [48100],
                "until": 1_000,
                "before_id": "ab".repeat(32),
            }
        ])
        .to_string();

        match ClientMessage::parse(&raw).unwrap() {
            ClientMessage::Req {
                filters,
                before_ids,
                ..
            } => {
                assert_eq!(filters.len(), 2);
                assert_eq!(before_ids, vec![None, Some(vec![0xab; 32])]);
            }
            _ => panic!("expected Req"),
        }
    }

    #[test]
    fn parse_req_composite_cursor_rejects_invalid_pairs() {
        for raw in [
            serde_json::json!(["REQ", "sub", { "before_id": "ab".repeat(32) }]),
            serde_json::json!(["REQ", "sub", {
                "until": 1_000,
                "before_id": "short",
            }]),
        ] {
            assert!(matches!(
                ClientMessage::parse(&raw.to_string()),
                Err(RelayError::InvalidMessage(_))
            ));
        }
    }

    #[test]
    fn parse_invalid_messages() {
        let cases = [
            ("not json", "JSON"),
            ("[]", "empty"),
            (r#"["UNKNOWN", "data"]"#, "unknown"),
            (r#"["EVENT"]"#, "EVENT requires"),
            (r#"["REQ"]"#, "REQ requires"),
            (r#"["REQ", ""]"#, "must not be empty"),
        ];

        for (raw, hint) in cases {
            let err = ClientMessage::parse(raw).unwrap_err();
            assert!(
                matches!(err, RelayError::InvalidMessage(_)),
                "expected InvalidMessage for {raw:?}, got {err:?}"
            );
            let _ = hint; // used for readability only
        }
    }

    #[test]
    fn parse_req_sub_id_too_long_is_rejected() {
        let long_id = "x".repeat(MAX_SUB_ID_LENGTH + 1);
        let raw = serde_json::json!(["REQ", long_id]).to_string();
        let err = ClientMessage::parse(&raw).unwrap_err();
        assert!(
            matches!(err, RelayError::InvalidMessage(_)),
            "expected InvalidMessage for oversized sub_id, got {err:?}"
        );
    }

    #[test]
    fn parse_req_too_many_filters_is_rejected() {
        let filter = Filter::new().kind(Kind::TextNote);
        let filter_val = serde_json::to_value(&filter).unwrap();
        let mut arr: Vec<serde_json::Value> = vec![
            serde_json::Value::String("REQ".to_string()),
            serde_json::Value::String("sub3".to_string()),
        ];
        for _ in 0..=MAX_FILTERS_PER_REQ {
            arr.push(filter_val.clone());
        }
        let raw = serde_json::Value::Array(arr).to_string();
        let err = ClientMessage::parse(&raw).unwrap_err();
        assert!(
            matches!(err, RelayError::InvalidMessage(_)),
            "expected InvalidMessage for too many filters, got {err:?}"
        );
    }

    #[test]
    fn parse_req_exactly_max_filters_is_accepted() {
        let filter = Filter::new().kind(Kind::TextNote);
        let filter_val = serde_json::to_value(&filter).unwrap();
        let mut arr: Vec<serde_json::Value> = vec![
            serde_json::Value::String("REQ".to_string()),
            serde_json::Value::String("sub4".to_string()),
        ];
        for _ in 0..MAX_FILTERS_PER_REQ {
            arr.push(filter_val.clone());
        }
        let raw = serde_json::Value::Array(arr).to_string();
        assert!(
            ClientMessage::parse(&raw).is_ok(),
            "exactly {MAX_FILTERS_PER_REQ} filters should be accepted"
        );
    }

    // Type alias to avoid clippy::type_complexity warning on the format test table.
    type FormatCase<'a> = (&'a str, Box<dyn Fn()>);

    #[test]
    fn format_relay_messages() {
        let event = make_event(Kind::TextNote);

        let cases: &[FormatCase<'_>] = &[
            (
                "auth_challenge",
                Box::new(|| {
                    let msg = RelayMessage::auth_challenge("abc123");
                    let v: Value = serde_json::from_str(&msg).unwrap();
                    assert_eq!(v[0], "AUTH");
                    assert_eq!(v[1], "abc123");
                }),
            ),
            (
                "event",
                Box::new({
                    let event = event.clone();
                    move || {
                        let msg = RelayMessage::event("sub1", &event);
                        let v: Value = serde_json::from_str(&msg).unwrap();
                        assert_eq!(v[0], "EVENT");
                        assert_eq!(v[1], "sub1");
                        assert_eq!(v[2]["id"], event.id.to_hex());
                    }
                }),
            ),
            (
                "notice",
                Box::new(|| {
                    let msg = RelayMessage::notice("hello");
                    let v: Value = serde_json::from_str(&msg).unwrap();
                    assert_eq!(v[0], "NOTICE");
                    assert_eq!(v[1], "hello");
                }),
            ),
            (
                "eose",
                Box::new(|| {
                    let msg = RelayMessage::eose("sub1");
                    let v: Value = serde_json::from_str(&msg).unwrap();
                    assert_eq!(v[0], "EOSE");
                    assert_eq!(v[1], "sub1");
                }),
            ),
            (
                "ok_accepted",
                Box::new(|| {
                    let msg = RelayMessage::ok("eid", true, "");
                    let v: Value = serde_json::from_str(&msg).unwrap();
                    assert_eq!(v[0], "OK");
                    assert_eq!(v[2], true);
                    assert_eq!(v[3], "");
                }),
            ),
            (
                "ok_rejected",
                Box::new(|| {
                    let msg = RelayMessage::ok("eid", false, "auth-required");
                    let v: Value = serde_json::from_str(&msg).unwrap();
                    assert_eq!(v[2], false);
                    assert_eq!(v[3], "auth-required");
                }),
            ),
            (
                "closed",
                Box::new(|| {
                    let msg = RelayMessage::closed("sub1", "auth-required: not authenticated");
                    let v: Value = serde_json::from_str(&msg).unwrap();
                    assert_eq!(v[0], "CLOSED");
                    assert_eq!(v[1], "sub1");
                    assert_eq!(v[2], "auth-required: not authenticated");
                }),
            ),
        ];

        for (name, check) in cases {
            let _ = name;
            check();
        }
    }

    #[test]
    fn req_and_count_reject_oversized_kinds_arrays() {
        let too_many: Vec<u16> = (0..=(MAX_KINDS_PER_FILTER as u16)).collect();
        let req_msg = serde_json::json!(["REQ", "sub1", {"kinds": too_many}]).to_string();
        assert!(
            ClientMessage::parse(&req_msg).is_err(),
            "REQ with >{MAX_KINDS_PER_FILTER} kinds must be rejected"
        );
        let count_msg = serde_json::json!(["COUNT", "c1", {"kinds": too_many}]).to_string();
        assert!(
            ClientMessage::parse(&count_msg).is_err(),
            "COUNT with >{MAX_KINDS_PER_FILTER} kinds must be rejected"
        );

        let allowed: Vec<u16> = (0..(MAX_KINDS_PER_FILTER as u16)).collect();
        let ok_req = serde_json::json!(["REQ", "sub1", {"kinds": allowed}]).to_string();
        assert!(ClientMessage::parse(&ok_req).is_ok());
    }

    #[test]
    fn parse_direct_preserves_error_parity_and_round_trip() {
        // Non-array JSON values must produce exact "expected JSON array" errors.
        for non_array in ["{}", "123", "\"hello\"", "true", "null", "1.5"] {
            let err = ClientMessage::parse(non_array).unwrap_err();
            assert_eq!(
                err.to_string(),
                "Invalid message format: expected JSON array",
                "unexpected error for {non_array}"
            );
        }

        // Non-string first element and non-string sub_id rejections.
        assert!(ClientMessage::parse("[123]")
            .unwrap_err()
            .to_string()
            .contains("first element must be a string"));
        assert!(ClientMessage::parse(r#"["REQ", 42]"#)
            .unwrap_err()
            .to_string()
            .contains("REQ sub_id must be a string"));
        assert!(ClientMessage::parse(r#"["COUNT", null]"#)
            .unwrap_err()
            .to_string()
            .contains("COUNT sub_id must be a string"));
        assert!(ClientMessage::parse(r#"["CLOSE", {}]"#)
            .unwrap_err()
            .to_string()
            .contains("CLOSE sub_id must be a string"));
        assert!(ClientMessage::parse(r#"["AUTH"]"#)
            .unwrap_err()
            .to_string()
            .contains("AUTH requires event object"));
        assert!(ClientMessage::parse(r#"["GATEWAY_RENEW", "only-one"]"#)
            .unwrap_err()
            .to_string()
            .contains("GATEWAY_RENEW requires an expected revision and signed event"));

        // Escaped command names and GATEWAY_RENEW round-trip cleanly.
        let event = make_event(Kind::TextNote);
        let expected_id = event.id;
        let escaped_close = r#"["\u0043LOSE", "sub-escaped"]"#;
        assert!(matches!(
            ClientMessage::parse(escaped_close).unwrap(),
            ClientMessage::Close(id) if id == "sub-escaped"
        ));
        let renew_raw = serde_json::to_string(&("GATEWAY_RENEW", expected_id.to_hex(), &event))
            .expect("serialize gateway renew");
        assert!(matches!(
            ClientMessage::parse(&renew_raw).unwrap(),
            ClientMessage::GatewayRenew { event: parsed, expected }
                if parsed.id == event.id && expected == expected_id
        ));

        // RelayMessage::count direct serialization parity.
        let count_msg = RelayMessage::count("c1", 42);
        let v: Value = serde_json::from_str(&count_msg).unwrap();
        assert_eq!(v, serde_json::json!(["COUNT", "c1", {"count": 42}]));

        // Duplicate-field normalization in REQ and COUNT keeps the last value.
        match ClientMessage::parse(r#"["REQ","s",{"limit":1,"limit":2}]"#).unwrap() {
            ClientMessage::Req { filters, .. } => assert_eq!(filters[0].limit, Some(2)),
            other => panic!("expected Req, got {other:?}"),
        }
        match ClientMessage::parse(r#"["COUNT","s",{"limit":1,"limit":2}]"#).unwrap() {
            ClientMessage::Count { filters, .. } => assert_eq!(filters[0].limit, Some(2)),
            other => panic!("expected Count, got {other:?}"),
        }

        // Duplicate fields in EVENT normalize via Value (last wins).
        let event_json = serde_json::to_string(&event).unwrap();
        let dup_event_json = event_json.replacen(
            &format!("\"id\":\"{}\"", event.id.to_hex()),
            &format!(
                "\"id\":\"{}\",\"id\":\"{}\"",
                "0".repeat(64),
                event.id.to_hex()
            ),
            1,
        );
        match ClientMessage::parse(&format!(r#"["EVENT",{dup_event_json}]"#)).unwrap() {
            ClientMessage::Event(parsed) => assert_eq!(parsed.id, event.id),
            other => panic!("expected Event, got {other:?}"),
        }

        // Event deserialization errors preserve from_value formatting without line/column suffix.
        let empty_event_err = ClientMessage::parse(r#"["EVENT",{}]"#)
            .unwrap_err()
            .to_string();
        assert!(
            empty_event_err.starts_with("Invalid message format: invalid event: missing field"),
            "unexpected error: {empty_event_err}"
        );
        assert!(
            !empty_event_err.contains("at line"),
            "error must not contain line/column info: {empty_event_err}"
        );

        // Trailing extra elements: valid JSON still allowed, malformed escapes rejected.
        assert!(matches!(
            ClientMessage::parse(r#"["CLOSE","s","extra-ok"]"#).unwrap(),
            ClientMessage::Close(id) if id == "s"
        ));
        let trailing_surrogate = ClientMessage::parse(r#"["CLOSE","s","\uD800"]"#)
            .unwrap_err()
            .to_string();
        assert!(
            trailing_surrogate.contains("JSON parse error:"),
            "unpaired surrogate in trailing element must fail JSON parsing: {trailing_surrogate}"
        );
    }
}
