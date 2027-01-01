//! The narrow owner-editable projection of a registered agent launch.
use nostr::PublicKey;
use serde::{Deserialize, Serialize};

/// Largest accepted instructions, in UTF-8 bytes.
pub const MAX_INSTRUCTIONS_BYTES: usize = 16_384;
/// Largest accepted instructions as a JSON string, quotes and escapes
/// included. A control character escapes to six bytes, so this bound, not
/// the byte count, keeps each request and reply inside one envelope.
pub const MAX_INSTRUCTIONS_WIRE_BYTES: usize = 32_768;
/// Most registrations returned by one `list` reply.
pub const MAX_AGENTS: usize = 64;
/// Longest Kubernetes resource version accepted as a revision.
pub const MAX_REVISION_BYTES: usize = 256;

/// Settings accepted by the owner editor. No environment or identity fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Supported stock harness.
    pub runtime: String,
    /// None clears the model override. The field is required: an omitted
    /// field is refused rather than read as a clear.
    #[serde(deserialize_with = "Option::deserialize")]
    pub model: Option<String>,
    /// None clears the effort override. Required, like `model`.
    #[serde(deserialize_with = "Option::deserialize")]
    pub effort: Option<String>,
    /// Agent instructions, independent of team instructions.
    pub instructions: String,
}
impl Settings {
    /// Reject unsupported values before any write. Never echo entered values.
    /// A buzz-agent launch must name its model.
    pub fn valid(&self) -> bool {
        fields_valid(&self.runtime, self.model.as_deref(), self.effort.as_deref())
            && (self.runtime != "buzz-agent" || self.model.is_some())
            && instructions_fit(&self.instructions)
    }
}

/// Whether `revision` is a non-empty bounded Kubernetes resource version.
pub fn is_revision(revision: &str) -> bool {
    !revision.is_empty() && revision.len() <= MAX_REVISION_BYTES
}

/// Runtime, model and effort values the editor can show and save.
pub fn fields_valid(runtime: &str, model: Option<&str>, effort: Option<&str>) -> bool {
    matches!(
        runtime,
        "codex" | "claude" | "gemini" | "grok" | "buzz-agent"
    ) && model.is_none_or(|s| {
        !s.is_empty() && s.trim() == s && s.len() <= 256 && !s.chars().any(char::is_control)
    }) && effort.is_none_or(|s| matches!(s, "low" | "medium" | "high" | "xhigh" | "max"))
}

/// The [`Recovery`] code: stored instructions that cannot travel.
pub const STORED_INSTRUCTIONS_UNAVAILABLE: &str = "stored_instructions_unavailable";

/// Settings as stored, as a read returns them. `instructions` is None only
/// with a [`Recovery`]: the stored text is kept but cannot be carried.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stored {
    /// Supported stock harness.
    pub runtime: String,
    /// The model override, if any.
    #[serde(deserialize_with = "Option::deserialize")]
    pub model: Option<String>,
    /// The effort override, if any.
    #[serde(deserialize_with = "Option::deserialize")]
    pub effort: Option<String>,
    /// The stored instructions, or None when they cannot travel.
    #[serde(deserialize_with = "Option::deserialize")]
    pub instructions: Option<String>,
}

/// Why a read omits the stored instructions. They stay unchanged until the
/// owner replaces or clears them with an apply; a read never truncates them
/// or reports them as empty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recovery {
    /// Always [`STORED_INSTRUCTIONS_UNAVAILABLE`].
    pub code: String,
    /// The stored instructions' length in UTF-8 bytes.
    pub stored_bytes: u64,
}

impl Stored {
    /// What a read returns for these stored values. Instructions that do
    /// not fit [`instructions_fit`] are withheld with a [`Recovery`].
    pub fn new(
        runtime: String,
        model: Option<String>,
        effort: Option<String>,
        instructions: String,
    ) -> (Self, Option<Recovery>) {
        let recovery = (!instructions_fit(&instructions)).then(|| Recovery {
            code: STORED_INSTRUCTIONS_UNAVAILABLE.into(),
            stored_bytes: instructions.len() as u64,
        });
        let instructions = recovery.is_none().then_some(instructions);
        let stored = Self {
            runtime,
            model,
            effort,
            instructions,
        };
        (stored, recovery)
    }

    /// The apply that leaves these settings unchanged. None while the
    /// stored instructions cannot travel: only a replace or clear can follow.
    pub fn settings(&self) -> Option<Settings> {
        Some(Settings {
            runtime: self.runtime.clone(),
            model: self.model.clone(),
            effort: self.effort.clone(),
            instructions: self.instructions.clone()?,
        })
    }

    /// Valid stored values, with `recovery` present exactly when the
    /// instructions are withheld. A buzz-agent launch without a model still
    /// reads, so its owner can add one; only an apply requires it.
    pub fn valid(&self, recovery: Option<&Recovery>) -> bool {
        fields_valid(&self.runtime, self.model.as_deref(), self.effort.as_deref())
            && match (&self.instructions, recovery) {
                (Some(text), None) => instructions_fit(text),
                (None, Some(recovery)) => {
                    recovery.code == STORED_INSTRUCTIONS_UNAVAILABLE && recovery.stored_bytes > 0
                }
                _ => false,
            }
    }
}

struct ByteCounter(usize);

impl std::io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Whether `instructions` can be saved and carried in one envelope.
pub fn instructions_fit(instructions: &str) -> bool {
    if instructions.len() > MAX_INSTRUCTIONS_BYTES || instructions.contains('\0') {
        return false;
    }
    let mut counter = ByteCounter(0);
    serde_json::to_writer(&mut counter, instructions).is_ok()
        && counter.0 <= MAX_INSTRUCTIONS_WIRE_BYTES
}

/// Payload for [`AgentConfigRequest::List`]: list this owner's registrations
/// on `relay`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListRequest {
    /// Relay WebSocket endpoint.
    pub relay: String,
}

impl ListRequest {
    /// Whether the request carries a non-empty relay endpoint.
    pub fn valid(&self) -> bool {
        !self.relay.is_empty()
    }
}

/// Payload for [`AgentConfigRequest::Read`]: read one registered agent's
/// narrow owner-editable settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadRequest {
    /// Registered agent public key.
    pub agent: PublicKey,
    /// Relay WebSocket endpoint.
    pub relay: String,
}

impl ReadRequest {
    /// Whether the request carries a non-empty relay endpoint.
    pub fn valid(&self) -> bool {
        !self.relay.is_empty()
    }
}

/// Payload for [`AgentConfigRequest::Apply`]: conditionally edit one
/// registered agent's settings if its registration is still at `revision`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplyRequest {
    /// Registered agent public key.
    pub agent: PublicKey,
    /// Relay WebSocket endpoint.
    pub relay: String,
    /// Expected Kubernetes resource version.
    pub revision: String,
    /// Complete replacement settings.
    pub settings: Settings,
}

impl ApplyRequest {
    /// Whether the revision and settings satisfy all wire constraints.
    pub fn valid(&self) -> bool {
        !self.relay.is_empty() && is_revision(&self.revision) && self.settings.valid()
    }
}

/// Direct-owner [`crate::Op::AgentConfig`] request payload.
///
/// Each variant wraps a concrete struct with strict `deny_unknown_fields`
/// deserialization while preserving the exact wire JSON `{"action": "...", ...}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
#[allow(clippy::large_enum_variant)]
pub enum AgentConfigRequest {
    /// List this owner's registrations on `relay`.
    List(ListRequest),
    /// Read one registration's settings.
    Read(ReadRequest),
    /// Conditionally apply settings to one registration.
    Apply(ApplyRequest),
}

impl AgentConfigRequest {
    /// Validate the wrapped request payload.
    pub fn valid(&self) -> bool {
        match self {
            Self::List(req) => req.valid(),
            Self::Read(req) => req.valid(),
            Self::Apply(req) => req.valid(),
        }
    }

    /// The relay targeted by this request.
    pub fn relay(&self) -> &str {
        match self {
            Self::List(req) => &req.relay,
            Self::Read(req) => &req.relay,
            Self::Apply(req) => &req.relay,
        }
    }
}

/// One registered agent entry returned by [`AgentConfigRequest::List`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListedAgent {
    /// Registered agent public key.
    pub agent: PublicKey,
    /// Display name reported by the manager.
    pub name: String,
}

/// Manager success response for [`AgentConfigRequest::List`].
///
/// Ignores forward-compatible extra fields so clients project only the known
/// wire surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentListResponse {
    /// Registered agents on the requested relay, bounded by [`MAX_AGENTS`].
    pub agents: Vec<ListedAgent>,
    /// Whether more registrations exist beyond `agents`.
    pub truncated: bool,
}

impl AgentListResponse {
    /// Whether the agent list fits [`MAX_AGENTS`].
    pub fn valid(&self) -> bool {
        self.agents.len() <= MAX_AGENTS
    }
}

/// Manager success response for [`AgentConfigRequest::Read`] and
/// [`AgentConfigRequest::Apply`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSummaryResponse {
    /// Registered agent public key.
    pub agent: PublicKey,
    /// Current Kubernetes resource version.
    pub revision: String,
    /// Stored settings as returned by the manager.
    pub settings: Stored,
    /// Present iff stored instructions could not travel.
    #[serde(default)]
    pub recovery: Option<Recovery>,
}

impl AgentSummaryResponse {
    /// Validate that this summary belongs to `expected_agent` and carries a
    /// valid revision and settings/recovery pair.
    pub fn valid_for(&self, expected_agent: PublicKey) -> bool {
        self.agent == expected_agent
            && is_revision(&self.revision)
            && self.settings.valid(self.recovery.as_ref())
    }
}

/// Typed success response for [`crate::Op::AgentConfig`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AgentConfigResponse {
    /// Result of [`AgentConfigRequest::List`].
    List(AgentListResponse),
    /// Result of [`AgentConfigRequest::Read`] or [`AgentConfigRequest::Apply`].
    Summary(AgentSummaryResponse),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{build_reply, build_request, Op, Reply, Request};
    use nostr::{Keys, Timestamp};
    use serde_json::json;

    fn settings(instructions: String) -> Settings {
        Settings {
            runtime: "claude".into(),
            model: Some("m".repeat(256)),
            effort: Some("xhigh".into()),
            instructions,
        }
    }

    #[test]
    fn stored_instructions_that_cannot_travel_are_withheld_never_emptied() {
        let runtime = || "codex".to_owned();
        let (shown, none) = Stored::new(runtime(), None, None, "Keep".into());
        assert!(none.is_none() && shown.valid(None));
        assert_eq!(shown.settings().unwrap().instructions, "Keep");
        for oversized in [
            "a".repeat(MAX_INSTRUCTIONS_BYTES + 1),
            "\u{1}".repeat(6_000),
        ] {
            let (stored, recovery) = Stored::new(runtime(), None, None, oversized.clone());
            let recovery = recovery.unwrap();
            assert_eq!(stored.instructions, None);
            assert_eq!(recovery.stored_bytes, oversized.len() as u64);
            assert!(stored.valid(Some(&recovery)));
            assert!(!stored.valid(None));
            // No apply can restate them: the owner must replace or clear.
            assert!(stored.settings().is_none());
            let wire = serde_json::to_value(&stored).unwrap();
            assert_eq!(wire["instructions"], serde_json::Value::Null);
        }
        assert!(!shown.valid(Some(&Recovery {
            code: STORED_INSTRUCTIONS_UNAVAILABLE.into(),
            stored_bytes: 1
        })));
        let omitted = json!({"runtime":"codex","model":null,"effort":null});
        assert!(serde_json::from_value::<Stored>(omitted).is_err());
    }

    #[test]
    fn a_buzz_agent_without_a_model_reads_but_an_apply_must_name_one() {
        let (stored, recovery) = Stored::new("buzz-agent".into(), None, None, String::new());
        assert!(recovery.is_none() && stored.valid(None));
        assert!(!stored.settings().unwrap().valid());
        let mut named = stored.settings().unwrap();
        named.model = Some("qwen/qwen3-coder".into());
        assert!(named.valid());
    }

    #[test]
    fn model_and_effort_are_required_even_to_clear_them() {
        let clear = json!({"runtime":"codex","model":null,"effort":null,"instructions":""});
        assert!(serde_json::from_value::<Settings>(clear.clone()).is_ok());
        for field in ["model", "effort"] {
            let mut omitted = clear.clone();
            omitted.as_object_mut().unwrap().remove(field);
            assert!(
                serde_json::from_value::<Settings>(omitted).is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn the_wire_bound_counts_escapes_and_keeps_the_largest_apply_in_one_envelope() {
        // Plain text is bounded by bytes; escaped text by its JSON length.
        assert!(settings("a".repeat(MAX_INSTRUCTIONS_BYTES)).valid());
        assert!(!settings("a".repeat(MAX_INSTRUCTIONS_BYTES + 1)).valid());
        assert!(!settings("\u{1}".repeat(MAX_INSTRUCTIONS_BYTES)).valid());
        // Each U+0001 escapes to six bytes: 5461 of them, quoted, fill the bound.
        let largest = "\u{1}".repeat((MAX_INSTRUCTIONS_WIRE_BYTES - 2) / 6);
        assert_eq!(
            serde_json::to_string(&largest).unwrap().len(),
            MAX_INSTRUCTIONS_WIRE_BYTES
        );
        assert!(settings(largest.clone()).valid());
        assert!(!settings(format!("{largest}\u{1}")).valid());
        // The largest request and reply still fit one encrypted envelope.
        let summary = json!({"agent": "a".repeat(64), "revision": "r".repeat(256),
            "settings": settings(largest)});
        let mut payload = summary.clone();
        payload["action"] = "apply".into();
        payload["relay"] = "wss://relay.example.invalid".into();
        let (owner, manager) = (Keys::generate(), Keys::generate());
        let request = Request::new(Op::AgentConfig, "r".repeat(128), payload);
        let event = build_request(
            &owner,
            &manager.public_key(),
            None,
            &request,
            Timestamp::now(),
        )
        .unwrap();
        let mut reply = summary;
        reply["ok"] = true.into();
        reply["recovery"] = json!({"code": "instructions_too_large", "stored_bytes": u64::MAX});
        assert!(build_reply(
            &manager,
            &owner.public_key(),
            &event.id,
            &Reply::done("r".repeat(128), reply),
            Timestamp::now(),
        )
        .is_ok());
    }

    #[test]
    fn instructions_fit_byte_counter_matches_serde_json_len() {
        for sample in [
            "",
            "plain ascii",
            "quotes \" and backslashes \\ and newlines\n\t",
            "unicode: 日本語 🚀",
            "\0nul",
        ] {
            let expected = sample.len() <= MAX_INSTRUCTIONS_BYTES
                && !sample.contains('\0')
                && serde_json::to_string(sample).unwrap().len() <= MAX_INSTRUCTIONS_WIRE_BYTES;
            assert_eq!(instructions_fit(sample), expected, "sample={sample:?}");
        }
    }
}
