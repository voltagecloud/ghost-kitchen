//! NIP-98 signed HTTP bridge operations. Every query requests writer consistency.

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use nostr::{Event, EventBuilder, JsonUtil, Keys, Kind, Tag};
use serde::de::{
    Deserialize, DeserializeOwned, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor,
};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// Parsed `/events` acknowledgement supporting both `{event_id|id, accepted, message}`
/// objects and NIP-01 `["OK", id, accepted, message]` arrays without building an
/// intermediate `serde_json::Value` DOM.
#[derive(Debug, PartialEq, Eq)]
struct SubmitAck {
    accepted: Option<bool>,
    event_id: Option<String>,
    message: String,
}

impl<'de> Deserialize<'de> for SubmitAck {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct SubmitAckVisitor;

        impl<'de> Visitor<'de> for SubmitAckVisitor {
            type Value = SubmitAck;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a relay event acknowledgement object or NIP-01 OK array")
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut accepted: Option<bool> = None;
                let mut event_id: Option<String> = None;
                let mut id: Option<String> = None;
                let mut message: Option<String> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "accepted" => {
                            if let Some(v) = map.next_value::<Option<bool>>()? {
                                accepted = Some(v);
                            }
                        }
                        "event_id" => {
                            if let Some(v) = map.next_value::<Option<String>>()? {
                                event_id = Some(v);
                            }
                        }
                        "id" => {
                            if let Some(v) = map.next_value::<Option<String>>()? {
                                id = Some(v);
                            }
                        }
                        "message" => {
                            if let Some(v) = map.next_value::<Option<String>>()? {
                                message = Some(v);
                            }
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(SubmitAck {
                    accepted,
                    event_id: event_id.or(id),
                    message: message.unwrap_or_default(),
                })
            }

            fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let verb: Option<String> = seq.next_element()?;
                if verb.as_deref() != Some("OK") {
                    while seq.next_element::<IgnoredAny>()?.is_some() {}
                    return Err(serde::de::Error::custom("expected NIP-01 OK array"));
                }
                let event_id: Option<String> = seq.next_element::<Option<String>>()?.flatten();
                let accepted: Option<bool> = seq.next_element::<Option<bool>>()?.flatten();
                let message: String = seq
                    .next_element::<Option<String>>()?
                    .flatten()
                    .unwrap_or_default();
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(SubmitAck {
                    accepted,
                    event_id,
                    message,
                })
            }
        }

        deserializer.deserialize_any(SubmitAckVisitor)
    }
}

pub(crate) struct Relay {
    pub keys: Keys,
    base: String,
    client: reqwest::Client,
}

impl Relay {
    pub fn new(base: &str, keys: Keys) -> Result<Self> {
        super::config::secure_url(base)?;
        Ok(Self {
            keys,
            base: base.trim_end_matches('/').to_owned(),
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(2))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
        })
    }

    async fn post<Req, Resp>(&self, path: &str, payload: &Req) -> Result<Resp>
    where
        Req: Serialize + ?Sized,
        Resp: DeserializeOwned,
    {
        let url = format!("{}{path}", self.base);
        let body = serde_json::to_vec(payload)?;
        let payload_hash = hex::encode(Sha256::digest(&body));
        let nonce = uuid::Uuid::new_v4().to_string();
        let tags = [
            ("u", url.as_str()),
            ("method", "POST"),
            ("payload", payload_hash.as_str()),
            ("nonce", nonce.as_str()),
        ]
        .into_iter()
        .map(|(name, value)| Tag::parse([name, value]))
        .collect::<std::result::Result<Vec<_>, _>>()?;
        let auth = EventBuilder::new(Kind::Custom(27235), "")
            .tags(tags)
            .sign_with_keys(&self.keys)?;
        let response = self
            .client
            .post(&url)
            .header(
                "Authorization",
                format!("Nostr {}", STANDARD.encode(auth.as_json())),
            )
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await?;
        if !response.status().is_success() {
            bail!("relay request refused");
        }
        // Bound even a chunked response before parsing it.
        let mut response = response;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if bytes.len().saturating_add(chunk.len()) > 128 * 1024 {
                bail!("relay response exceeded bound");
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).context("invalid relay response")
    }

    pub async fn query(&self, mut filter: Value) -> Result<Vec<Event>> {
        filter["consistency"] = json!("strong");
        let events: Vec<Event> = self
            .post("/query", &[&filter])
            .await
            .context("invalid relay event array")?;
        if events.len() > 2 {
            bail!("relay exceeded exact-query event bound");
        }
        Ok(events)
    }

    /// Submit one signed event. Returns `false` when the relay reports a
    /// duplicate: it already held the event, or it kept a newer addressable
    /// head for the same coordinate and did not store this write.
    pub async fn submit(&self, event: &Event) -> Result<bool> {
        let response: SubmitAck = self.post("/events", event).await?;
        if response.accepted != Some(true)
            || response.event_id.as_deref() != Some(event.id.to_hex().as_str())
        {
            bail!("relay did not accept event");
        }
        Ok(!response.message.starts_with("duplicate:"))
    }

    pub async fn ready(&self) -> Result<()> {
        self.query(json!({"kinds":[buzz_core::kind::KIND_INTEGRATION_RECORD],"authors":[self.keys.public_key().to_hex()],"limit":1})).await.map(drop)
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn submit_ack_parses_object_and_nip01_array_shapes() {
        let obj: SubmitAck = serde_json::from_str(
            r#"{"event_id":"abc","accepted":true,"message":"duplicate: seen","extra":123}"#,
        )
        .unwrap();
        assert_eq!(
            obj,
            SubmitAck {
                accepted: Some(true),
                event_id: Some("abc".into()),
                message: "duplicate: seen".into(),
            }
        );

        let fallback_id: SubmitAck =
            serde_json::from_str(r#"{"id":"def","accepted":true}"#).unwrap();
        assert_eq!(
            fallback_id,
            SubmitAck {
                accepted: Some(true),
                event_id: Some("def".into()),
                message: String::new(),
            }
        );

        let nip01_four: SubmitAck =
            serde_json::from_str(r#"["OK","ghi",false,"timestamp"]"#).unwrap();
        assert_eq!(
            nip01_four,
            SubmitAck {
                accepted: Some(false),
                event_id: Some("ghi".into()),
                message: "timestamp".into(),
            }
        );

        let nip01_three: SubmitAck = serde_json::from_str(r#"["OK","jkl",true]"#).unwrap();
        assert_eq!(
            nip01_three,
            SubmitAck {
                accepted: Some(true),
                event_id: Some("jkl".into()),
                message: String::new(),
            }
        );

        assert!(
            serde_json::from_str::<SubmitAck>(r#"["NOTICE","jkl",true,""]"#).is_err(),
            "array responses with non-OK verbs must be rejected"
        );
    }
}
