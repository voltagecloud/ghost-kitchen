//! The narrow owner-editable projection of a registered agent launch.
use serde::{Deserialize, Serialize};

/// Largest accepted instructions, in UTF-8 bytes.
pub const MAX_INSTRUCTIONS_BYTES: usize = 16_384;
/// Largest accepted instructions as a JSON string, quotes and escapes
/// included. A control character escapes to six bytes, so this bound, not
/// the byte count, keeps each request and reply inside one envelope.
pub const MAX_INSTRUCTIONS_WIRE_BYTES: usize = 32_768;

/// Settings accepted by the owner editor. No environment or identity fields.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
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

/// Runtime, model and effort values the editor can show and save.
fn fields_valid(runtime: &str, model: Option<&str>, effort: Option<&str>) -> bool {
    matches!(runtime, "codex" | "claude" | "gemini" | "buzz-agent")
        && model.is_none_or(|s| {
            !s.is_empty() && s.trim() == s && s.len() <= 256 && !s.chars().any(char::is_control)
        })
        && effort.is_none_or(|s| matches!(s, "low" | "medium" | "high" | "xhigh" | "max"))
}

/// The [`Recovery`] code: stored instructions that cannot travel.
pub const STORED_INSTRUCTIONS_UNAVAILABLE: &str = "stored_instructions_unavailable";

/// Settings as stored, as a read returns them. `instructions` is None only
/// with a [`Recovery`]: the stored text is kept but cannot be carried.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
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

/// Whether `instructions` can be saved and carried in one envelope.
pub fn instructions_fit(instructions: &str) -> bool {
    instructions.len() <= MAX_INSTRUCTIONS_BYTES
        && !instructions.contains('\0')
        && serde_json::to_string(instructions)
            .is_ok_and(|text| text.len() <= MAX_INSTRUCTIONS_WIRE_BYTES)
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
}
