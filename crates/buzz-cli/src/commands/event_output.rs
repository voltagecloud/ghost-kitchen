use buzz_core::nip10::ThreadMarkers;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::OutputFormat;

fn deserialize_tags_tolerant<'de, D>(deserializer: D) -> Result<Vec<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(value.as_array().cloned().unwrap_or_default())
}

/// Typed wire shape of a normalized Nostr event projected by [`format_events`].
#[derive(Debug, Clone, Default, Deserialize)]
struct NormalizedEvent {
    #[serde(default)]
    id: Value,
    #[serde(default)]
    pubkey: Value,
    #[serde(default)]
    kind: Value,
    #[serde(default)]
    created_at: Value,
    #[serde(default)]
    content: Value,
    #[serde(default, deserialize_with = "deserialize_tags_tolerant")]
    tags: Vec<Value>,
}

/// Minimal three-field input for `--format compact` (independent of `tags`).
#[derive(Debug, Default, Deserialize)]
struct CompactInput {
    #[serde(default)]
    content: Value,
    #[serde(default)]
    created_at: Value,
    #[serde(default)]
    id: Value,
}

/// Typed classification of a Nostr event tag for agent-mode projection.
enum ProjectedTag {
    Auth { owner: Value },
    FoldedThreadMarker,
    Verbatim(Value),
}

impl ProjectedTag {
    fn classify(tag: &Value, has_resolved_thread: bool) -> Self {
        let Some(row) = tag.as_array() else {
            return Self::Verbatim(tag.clone());
        };
        let name = row.first().and_then(Value::as_str);
        let marker = row.get(3).and_then(Value::as_str);
        match (name, marker) {
            (Some("auth"), _) => Self::Auth {
                owner: row.get(1).cloned().unwrap_or_default(),
            },
            (Some("e"), Some("root" | "reply")) if has_resolved_thread => Self::FoldedThreadMarker,
            _ => Self::Verbatim(tag.clone()),
        }
    }

    fn into_wire(self) -> Option<Value> {
        match self {
            Self::Auth { owner } => Some(Value::Array(vec![Value::String("auth".into()), owner])),
            Self::FoldedThreadMarker => None,
            Self::Verbatim(tag) => Some(tag),
        }
    }
}

/// Compact three-field event projection (`--format compact`).
/// Fields are ordered alphabetically to match `serde_json::Map` (`BTreeMap`) byte output.
#[derive(Debug, Serialize)]
struct CompactEvent {
    content: Value,
    created_at: Value,
    id: Value,
}

/// Agent-mode event projection (`--format agent`): drops signature material
/// and folds NIP-10 thread markers into `reply_to` / `thread_root`.
/// Fields are ordered alphabetically to match `serde_json::Map` (`BTreeMap`) byte output.
#[derive(Debug, Serialize)]
struct AgentEvent {
    content: Value,
    created_at: Value,
    id: Value,
    kind: Value,
    pubkey: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to: Option<String>,
    tags: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_root: Option<String>,
}

/// Parse NIP-10 `root`/`reply` markers from a JSON tag array via
/// [`buzz_core::nip10`], the rule shared with relay ingest and ACP.
#[cfg(test)]
pub(crate) fn thread_markers(tags: &Value) -> ThreadMarkers {
    let parts: Vec<Vec<&str>> = tags
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tag| {
            tag.as_array()
                .map(|a| a.iter().map(|v| v.as_str().unwrap_or("")).collect())
        })
        .collect();
    buzz_core::nip10::parse_thread_markers_from_parts(parts.iter().map(Vec::as_slice))
}

/// Parse NIP-10 `root`/`reply` markers from typed tag rows.
pub(crate) fn thread_markers_from_rows(tags: &[Vec<Value>]) -> ThreadMarkers {
    let parts: Vec<Vec<&str>> = tags
        .iter()
        .map(|row| row.iter().map(|v| v.as_str().unwrap_or("")).collect())
        .collect();
    buzz_core::nip10::parse_thread_markers_from_parts(parts.iter().map(Vec::as_slice))
}

/// Render normalized event JSON (from `normalize_events`) in the requested format.
pub(crate) fn format_events(normalized: &str, format: &OutputFormat) -> String {
    match format {
        OutputFormat::Json => normalized.to_string(),
        OutputFormat::Compact => {
            let raw_events: Vec<Value> = serde_json::from_str(normalized).unwrap_or_default();
            let projected: Vec<CompactEvent> = raw_events
                .into_iter()
                .map(|value| {
                    let event: CompactInput = serde_json::from_value(value).unwrap_or_default();
                    CompactEvent {
                        content: event.content,
                        created_at: event.created_at,
                        id: event.id,
                    }
                })
                .collect();
            serde_json::to_string(&projected).unwrap_or_default()
        }
        OutputFormat::Agent => {
            let raw_events: Vec<Value> = serde_json::from_str(normalized).unwrap_or_default();
            let projected: Vec<AgentEvent> = raw_events
                .into_iter()
                .map(|value| {
                    let event: NormalizedEvent = serde_json::from_value(value).unwrap_or_default();
                    agent_event(event)
                })
                .collect();
            serde_json::to_string(&projected).unwrap_or_default()
        }
    }
}

/// Drops signature material (`sig`, and the NIP-OA `auth` conditions and
/// signature while keeping its owner pubkey) and folds the NIP-10 thread
/// markers into `reply_to`, plus `thread_root` for nested replies; every other
/// tag (channel, mentions, edit targets, diff provenance, ...) is kept verbatim.
fn agent_event(event: NormalizedEvent) -> AgentEvent {
    let tag_rows: Vec<Vec<Value>> = event
        .tags
        .iter()
        .filter_map(|tag| tag.as_array().cloned())
        .collect();
    let thread = thread_markers_from_rows(&tag_rows).resolve();
    let kept: Vec<Value> = event
        .tags
        .iter()
        .filter_map(|tag| ProjectedTag::classify(tag, thread.is_some()).into_wire())
        .collect();
    let (thread_root, reply_to) = match thread {
        Some((root, parent)) => ((root != parent).then_some(root), Some(parent)),
        None => (None, None),
    };
    AgentEvent {
        content: event.content,
        created_at: event.created_at,
        id: event.id,
        kind: event.kind,
        pubkey: event.pubkey,
        reply_to,
        tags: kept,
        thread_root,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CHANNEL: &str = "6f1c7c1e-1d5b-4c55-9d43-0c1f0b6a2f10";

    fn auth_tag() -> Value {
        json!(["auth", "9".repeat(64), "kind=9", "8".repeat(128)])
    }

    fn signed_reply() -> Value {
        json!({
            "id": "a".repeat(64),
            "pubkey": "b".repeat(64),
            "kind": 9,
            "content": "reply content",
            "created_at": 1_787_754_972_u64,
            "tags": [
                ["h", CHANNEL],
                ["e", "c".repeat(64), "", "root"],
                ["e", "d".repeat(64), "", "reply"],
                ["p", "e".repeat(64)],
                auth_tag(),
            ],
            "sig": "f".repeat(128),
        })
    }

    fn render(events: Value, format: &OutputFormat) -> Vec<Value> {
        serde_json::from_str(&format_events(&events.to_string(), format)).unwrap()
    }

    #[test]
    fn compact_event_format_remains_the_three_key_contract() {
        assert_eq!(
            render(json!([signed_reply()]), &OutputFormat::Compact)[0],
            json!({
                "id": "a".repeat(64),
                "content": "reply content",
                "created_at": 1_787_754_972_u64,
            })
        );
    }

    #[test]
    fn agent_format_drops_signature_material_but_keeps_the_owner_and_thread() {
        assert_eq!(
            render(json!([signed_reply()]), &OutputFormat::Agent)[0],
            json!({
                "id": "a".repeat(64),
                "pubkey": "b".repeat(64),
                "kind": 9,
                "created_at": 1_787_754_972_u64,
                "content": "reply content",
                "thread_root": "c".repeat(64),
                "reply_to": "d".repeat(64),
                "tags": [["h", CHANNEL], ["p", "e".repeat(64)], ["auth", "9".repeat(64)]],
            })
        );
    }

    #[test]
    fn agent_format_omits_thread_root_for_a_direct_reply() {
        let mut direct = signed_reply();
        direct["tags"] = json!([["h", CHANNEL], ["e", "c".repeat(64), "", "reply"]]);
        let output = &render(json!([direct]), &OutputFormat::Agent)[0];
        assert_eq!(output["reply_to"], "c".repeat(64));
        assert!(output.get("thread_root").is_none());
        assert_eq!(output["tags"], json!([["h", CHANNEL]]));
    }

    #[test]
    fn agent_format_keeps_semantic_tags_such_as_edit_targets_and_diff_provenance() {
        let edit = json!({
            "id": "a".repeat(64),
            "pubkey": "b".repeat(64),
            "kind": 40003,
            "content": "edited",
            "created_at": 1_787_754_972_u64,
            "tags": [["h", CHANNEL], ["e", "c".repeat(64)], auth_tag()],
            "sig": "f".repeat(128),
        });
        let diff = json!({
            "id": "d".repeat(64),
            "pubkey": "b".repeat(64),
            "kind": 40008,
            "content": "diff --git a/x b/x",
            "created_at": 1_787_754_972_u64,
            "tags": [["h", CHANNEL], ["repo", "https://example.com/r.git"], ["commit", "abc123"]],
            "sig": "f".repeat(128),
        });

        let output = render(json!([edit, diff]), &OutputFormat::Agent);

        assert_eq!(
            output[0]["tags"],
            json!([
                ["h", CHANNEL],
                ["e", "c".repeat(64)],
                ["auth", "9".repeat(64)]
            ])
        );
        assert!(output[0].get("reply_to").is_none());
        assert_eq!(
            output[1]["tags"],
            json!([
                ["h", CHANNEL],
                ["repo", "https://example.com/r.git"],
                ["commit", "abc123"]
            ])
        );
    }

    #[test]
    fn json_format_is_passthrough() {
        let normalized = json!([signed_reply()]).to_string();
        assert_eq!(format_events(&normalized, &OutputFormat::Json), normalized);
    }

    #[test]
    fn mixed_batch_with_null_tags_preserves_all_events_in_compact_and_agent_formats() {
        let null_tags = json!({
            "id": "1".repeat(64),
            "pubkey": "2".repeat(64),
            "kind": 9,
            "content": "legacy event",
            "created_at": 1_787_754_000_u64,
            "tags": null,
        });
        let batch = json!([null_tags, signed_reply()]);

        let compact = render(batch.clone(), &OutputFormat::Compact);
        assert_eq!(compact.len(), 2);
        assert_eq!(compact[0]["id"], "1".repeat(64));
        assert_eq!(compact[1]["id"], "a".repeat(64));

        let agent = render(batch, &OutputFormat::Agent);
        assert_eq!(agent.len(), 2);
        assert_eq!(agent[0]["id"], "1".repeat(64));
        assert_eq!(agent[0]["tags"], json!([]));
        assert_eq!(agent[1]["id"], "a".repeat(64));
        assert_eq!(agent[1]["reply_to"], "d".repeat(64));
        assert_eq!(agent[1]["thread_root"], "c".repeat(64));
    }

    #[test]
    fn compact_and_agent_formats_preserve_exact_alphabetical_json_key_order() {
        let input = json!([signed_reply()]).to_string();

        let compact = format_events(&input, &OutputFormat::Compact);
        let expected_compact = format!(
            r#"[{{"content":"reply content","created_at":1787754972,"id":"{}"}}]"#,
            "a".repeat(64)
        );
        assert_eq!(compact, expected_compact);

        let agent = format_events(&input, &OutputFormat::Agent);
        let expected_agent = format!(
            r#"[{{"content":"reply content","created_at":1787754972,"id":"{}","kind":9,"pubkey":"{}","reply_to":"{}","tags":[["h","{CHANNEL}"],["p","{}"],["auth","{}"]],"thread_root":"{}"}}]"#,
            "a".repeat(64),
            "b".repeat(64),
            "d".repeat(64),
            "e".repeat(64),
            "9".repeat(64),
            "c".repeat(64),
        );
        assert_eq!(agent, expected_agent);
    }

    #[test]
    fn agent_format_preserves_non_array_tag_entries_in_order() {
        let legacy = json!({
            "id": "1".repeat(64),
            "pubkey": "2".repeat(64),
            "kind": 9,
            "content": "legacy tags",
            "created_at": 1_787_754_000_u64,
            "tags": ["legacy", ["p", "abc"]],
        });
        let output = render(json!([legacy]), &OutputFormat::Agent);
        assert_eq!(output[0]["tags"], json!(["legacy", ["p", "abc"]]));
    }
}
