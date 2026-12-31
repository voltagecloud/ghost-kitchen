//! Bounded ACP image input and reusable uploaded attachment metadata.

use base64::{engine::general_purpose::STANDARD, Engine};
use nostr::{Event, EventId};
use serde_json::Value;
use std::collections::VecDeque;

pub(super) const MAX_IMAGE_BYTES: usize = 1024 * 1024;
pub(super) const MAX_IMAGES: usize = 2;

#[derive(Clone, Default)]
pub(super) struct Prompt {
    pub text: String,
    pub images: Vec<Image>,
    pub media: Vec<Vec<String>>,
    pub context: String,
    pub context_channel: Option<uuid::Uuid>,
}

#[derive(Clone)]
pub(super) struct Image {
    pub bytes: Vec<u8>,
    pub mime: String,
}

impl Prompt {
    /// Clone every field except `images` (which can hold up to 2 MiB of raw bytes
    /// and are never kept for `/recover` or `/fresh` replay).
    pub fn clone_without_images(&self) -> Self {
        Self {
            text: self.text.clone(),
            images: Vec::new(),
            media: self.media.clone(),
            context: self.context.clone(),
            context_channel: self.context_channel,
        }
    }

    pub fn from_event(event: &Event) -> Self {
        Self {
            text: event.content.clone(),
            images: Vec::new(),
            context: String::new(),
            context_channel: None,
            media: event
                .tags
                .iter()
                .filter(|tag| tag.as_slice().first().map(String::as_str) == Some("imeta"))
                .map(|tag| tag.as_slice().to_vec())
                .collect(),
        }
    }
}

pub(super) const ATTACH_AGAIN: &str =
    "Buzz channel changed; attach the files again to send them to the new channel";

/// Keep recent unresolved submissions for a late acknowledgement or relay echo.
#[derive(Default)]
pub(super) struct RecoveryPrompts {
    submitted: VecDeque<(u64, EventId, Prompt)>,
    confirmed: Option<Prompt>,
}

impl RecoveryPrompts {
    pub fn track(&mut self, generation: u64, event: EventId, body: Prompt) {
        const MAX_SUBMITTED: usize = 4;
        if self.submitted.len() == MAX_SUBMITTED {
            self.submitted.pop_front();
        }
        self.submitted.push_back((generation, event, body));
    }

    pub fn confirm(&mut self, matches: impl Fn(u64, EventId) -> bool) {
        let Some(index) = self
            .submitted
            .iter()
            .position(|(generation, event, _)| matches(*generation, *event))
        else {
            return;
        };
        if let Some((generation, _, prompt)) = self.submitted.remove(index) {
            self.submitted.retain(|(older, _, _)| *older > generation);
            self.confirmed = Some(prompt);
        }
    }

    pub fn reject(&mut self, generation: u64) {
        self.submitted
            .retain(|(candidate, _, _)| *candidate != generation);
    }

    pub fn clear_submissions(&mut self) {
        self.submitted.clear();
    }

    pub fn latest(&self) -> Option<Prompt> {
        self.confirmed.clone()
    }
}

/// The local inbox command's summary, only when `/sync` is a complete token.
pub(super) fn sync_summary(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("/sync")?;
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        Some(rest.trim())
    } else {
        None
    }
}

pub(super) fn parse(prompt: Option<&Value>) -> Result<Prompt, String> {
    let blocks = prompt
        .and_then(Value::as_array)
        .ok_or_else(|| "prompt must be an array of content blocks".to_owned())?;
    let mut result = Prompt::default();
    let mut parts = Vec::new();
    let mut text_bytes = 0usize;
    let mut resources = 0;
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    text_bytes = text_bytes
                        .saturating_add(text.len())
                        .saturating_add(if parts.is_empty() { 0 } else { 2 });
                    if text_bytes > buzz_sdk::MAX_MESSAGE_CONTENT_BYTES {
                        return Err("prompt text exceeds 256 KiB".into());
                    }
                    parts.push(text.to_owned());
                }
            }
            Some("resource_link") => {
                let uri = block.get("uri").and_then(Value::as_str).unwrap_or_default();
                let name = block.get("name").and_then(Value::as_str).unwrap_or(uri);
                let link = format!("[{name}]({uri})");
                text_bytes = text_bytes
                    .saturating_add(link.len())
                    .saturating_add(if parts.is_empty() { 0 } else { 2 });
                if text_bytes > buzz_sdk::MAX_MESSAGE_CONTENT_BYTES {
                    return Err("prompt text exceeds 256 KiB".into());
                }
                parts.push(link);
            }
            Some("resource") => {
                resources += 1;
                if resources > 8 {
                    return Err("at most eight file attachments are allowed".into());
                }
                let resource = block.get("resource").ok_or("resource content is missing")?;
                let uri = resource
                    .get("uri")
                    .and_then(Value::as_str)
                    .ok_or("resource URI is missing")?;
                let text = resource
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or("only text resources can be attached to a Buzz prompt")?;
                if text.contains('\0') {
                    return Err("text attachment contains binary data".into());
                }
                if text.len() > buzz_sdk::MAX_MESSAGE_CONTENT_BYTES {
                    return Err("Buzz prompts and attachments must fit in 256 KiB".into());
                }
                let name = resource_name(uri)?;
                result
                    .context
                    .push_str(&format!("\n\nAttachment: {}\n\n", markdown_label(&name)));
                // An indented Markdown block keeps even embedded fences and HTML literal.
                let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
                for line in normalized.split('\n') {
                    result.context.push_str("    ");
                    result.context.push_str(line);
                    result.context.push('\n');
                }
                if result.context.len() > buzz_sdk::MAX_MESSAGE_CONTENT_BYTES {
                    return Err("Buzz prompts and attachments must fit in 256 KiB".into());
                }
            }
            Some("image") => {
                if result.images.len() >= MAX_IMAGES {
                    return Err(format!(
                        "at most {MAX_IMAGES} images are allowed per prompt"
                    ));
                }
                let mime = block
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !["image/png", "image/jpeg", "image/gif", "image/webp"].contains(&mime) {
                    return Err("image type must be PNG, JPEG, GIF, or WebP".into());
                }
                let data = block
                    .get("data")
                    .and_then(Value::as_str)
                    .ok_or("image requires base64 data")?;
                if data.len() > MAX_IMAGE_BYTES.div_ceil(3) * 4 {
                    return Err("image exceeds 1 MiB".into());
                }
                let bytes = STANDARD
                    .decode(data)
                    .map_err(|_| "invalid image base64 data")?;
                if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
                    return Err("image must contain 1 byte to 1 MiB".into());
                }
                if infer::get(&bytes).map(|kind| kind.mime_type()) != Some(mime) {
                    return Err("image MIME type does not match its bytes".into());
                }
                result.images.push(Image {
                    bytes,
                    mime: mime.to_owned(),
                });
            }
            other => {
                return Err(format!(
                    "unsupported prompt content type: {}",
                    other.unwrap_or("missing")
                ))
            }
        }
    }
    if text_bytes + result.context.len() > buzz_sdk::MAX_MESSAGE_CONTENT_BYTES {
        return Err("Buzz prompts and attachments must fit in 256 KiB".into());
    }
    result.text = parts.join("\n\n");
    if result.text.trim().is_empty() && result.images.is_empty() && result.context.is_empty() {
        return Err("prompt has no text or images".into());
    }
    Ok(result)
}

/// The URI labels embedded bytes. It never opens a file or makes a request.
fn resource_name(uri: &str) -> Result<String, String> {
    let url = url::Url::parse(uri).map_err(|_| "invalid resource URI")?;
    let segment = url.path().rsplit('/').next().unwrap_or_default();
    // Encode form separators before percent-decoding the path segment.
    let encoded = segment.replace('&', "%26").replace('+', "%2B");
    let name = url::form_urlencoded::parse(format!("name={encoded}").as_bytes())
        .next()
        .map(|(_, name)| name.into_owned())
        .unwrap_or_default();
    if name.is_empty()
        || name.len() > 255
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\'))
    {
        return Ok("attachment.txt".into());
    }
    Ok(name)
}

/// Escape a display label while preserving every filename character.
fn markdown_label(name: &str) -> String {
    let mut escaped = String::new();
    for ch in name.chars() {
        if ch.is_ascii_punctuation() {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

/// Add root routing identity once, including when a prepared root is re-signed.
pub(super) fn session_identity(
    event: Event,
    session: &str,
    workspace: Option<&str>,
    project: Option<&str>,
    signer: &nostr::Keys,
) -> Result<Event, crate::error::CliError> {
    let identity = format!("buzz-acp:{session}");
    if event.tags.iter().any(|tag| {
        tag.as_slice().first().map(String::as_str) == Some("d")
            && tag.as_slice().get(1) == Some(&identity)
    }) {
        return Ok(event);
    }
    let mut added = vec![["d".to_owned(), identity]];
    if let Some(workspace) = workspace {
        added.push([
            super::workspaces::WORKSPACE_TAG.to_owned(),
            workspace.to_owned(),
        ]);
    } else if let Some(project) = project {
        added.push([super::projects::PROJECT_TAG.to_owned(), project.to_owned()]);
    }
    let mut tags = event.tags.to_vec();
    for tag in added {
        tags.push(
            nostr::Tag::parse(tag)
                .map_err(|error| crate::error::CliError::Other(error.to_string()))?,
        );
    }
    nostr::EventBuilder::new(event.kind, event.content)
        .tags(tags)
        .custom_created_at(event.created_at)
        .sign_with_keys(signer)
        .map_err(|error| crate::error::CliError::Other(error.to_string()))
}

/// Give a duplicate prepared event a fresh identity without parsing its text.
pub(super) fn resign_prepared(
    event: Event,
    signer: &nostr::Keys,
) -> Result<Event, crate::error::CliError> {
    let timestamp = nostr::Timestamp::from(
        nostr::Timestamp::now()
            .as_secs()
            .max(event.created_at.as_secs().saturating_add(1)),
    );
    nostr::EventBuilder::new(event.kind, event.content)
        .tags(event.tags.to_vec())
        .custom_created_at(timestamp)
        .sign_with_keys(signer)
        .map_err(|error| crate::error::CliError::Other(error.to_string()))
}

#[cfg(test)]
mod file_tests {
    use super::*;

    #[test]
    fn text_budget_counts_joined_blocks_and_resource_links() {
        use serde_json::json;
        assert!(parse(Some(&json!([{"type":"text", "text":"a".repeat(262_144)}]))).is_ok());
        assert!(parse(Some(&json!([{"type":"text", "text":"a".repeat(262_145)}]))).is_err());
        assert!(parse(Some(&json!([
            {"type":"text", "text":"a".repeat(131_072)},
            {"type":"text", "text":"b".repeat(131_072)}
        ])))
        .is_err());
        assert!(parse(Some(
            &json!([{"type":"resource_link", "uri":"a".repeat(262_144)}])
        ))
        .is_err());
    }

    #[test]
    fn duplicate_file_event_keeps_content_and_signed_mentions() {
        let signer = nostr::Keys::generate();
        let agent = nostr::Keys::generate();
        let event = nostr::EventBuilder::new(
            nostr::Kind::Custom(9),
            "Read [@Alex.md](https://relay.invalid/media/hash)",
        )
        .tags([
            nostr::Tag::public_key(agent.public_key()),
            nostr::Tag::parse(["h", "selected-channel"]).unwrap(),
            nostr::Tag::parse([
                "imeta",
                "url https://relay.invalid/media/hash",
                "alt @Alex.md",
            ])
            .unwrap(),
        ])
        .sign_with_keys(&signer)
        .unwrap();
        let event = session_identity(
            event,
            "selected-session",
            Some("selected-workspace"),
            None,
            &signer,
        )
        .unwrap();
        let original = event.clone();
        let retried = resign_prepared(event, &signer).unwrap();
        let retried = session_identity(
            retried,
            "selected-session",
            Some("selected-workspace"),
            None,
            &signer,
        )
        .unwrap();
        retried.verify().unwrap();
        assert_ne!(retried.id, original.id);
        assert_eq!(retried.content, original.content);
        assert_eq!(retried.tags, original.tags);
        assert_eq!(
            retried
                .tags
                .iter()
                .filter(|tag| tag.as_slice()[0] == "d")
                .count(),
            1
        );
        assert!(retried.created_at > original.created_at);
    }
}
