//! Exact secret values the harness knows, redacted from a transcript before
//! anything is recorded.
//!
//! The agent inherits the harness environment, and its tool shell gets the
//! agent key and any forwarded credentials, so a tool title, input, or output
//! can echo them. Redaction replaces only exact values of known secret
//! variables and the agent key's two encodings. It never guesses at content.

use nostr::ToBech32;
use serde_json::Value;

/// What a redacted secret becomes.
pub(crate) const REDACTED: &str = "[redacted]";
/// Shorter values are never treated as secrets, so a variable such as
/// `X_TOKEN=1` cannot mangle every `1` in a transcript.
const MIN_SECRET_BYTES: usize = 12;
/// Name suffixes of secret variables, for example `BUZZ_PRIVATE_KEY`,
/// `ANTHROPIC_API_KEY`, `GITHUB_TOKEN`, `GH_TOKEN`, or
/// `AWS_SECRET_ACCESS_KEY`.
const SECRET_SUFFIXES: [&str; 7] = [
    "_PRIVATE_KEY",
    "_API_KEY",
    "_TOKEN",
    "_SECRET",
    "_SECRET_KEY",
    "_SECRET_ACCESS_KEY",
    "_PASSWORD",
];

/// Claude subscription OAuth token prefixes (access and refresh). A hosted
/// Claude account runner keeps these in its account directory, where the
/// agent's own tools could read them, so they are redacted by pattern
/// wherever the harness records output.
const OAUTH_PREFIXES: [&str; 2] = ["sk-ant-oat", "sk-ant-ort"];
/// What a redacted OAuth token becomes. Token characters that directly
/// follow it are part of the same token, split across streamed chunks.
pub(crate) const REDACTED_TOKEN: &str = "[redacted-claude-token]";
/// How far back a streamed append is rescanned for a token pattern.
const PATTERN_WINDOW: usize = 32;

fn token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_'
}

/// `text` with every Claude OAuth token replaced, or `None` when it holds
/// none. Needs no secret value: the prefixes identify the tokens.
pub(crate) fn redact_oauth_tokens(text: &str) -> Option<String> {
    let starts = |at: &str| {
        OAUTH_PREFIXES
            .iter()
            .chain(std::iter::once(&REDACTED_TOKEN))
            .filter_map(|pattern| at.find(pattern).map(|index| (index, pattern.len())))
            .min()
    };
    let mut rest = text;
    let mut out = String::new();
    let mut changed = false;
    while let Some((index, len)) = starts(rest) {
        let after = &rest[index + len..];
        let token = after.len() - after.trim_start_matches(token_char).len();
        let marker = &rest[index..index + len] == REDACTED_TOKEN;
        if marker && token == 0 {
            out.push_str(&rest[..index + len]);
        } else {
            out.push_str(&rest[..index]);
            out.push_str(REDACTED_TOKEN);
            changed = true;
        }
        rest = &after[token..];
    }
    changed.then(|| {
        out.push_str(rest);
        out
    })
}

/// Replace every Claude OAuth token in every string leaf of `value`.
pub(crate) fn redact_oauth_value(value: &mut Value) {
    match value {
        Value::String(text) => {
            if let Some(redacted) = redact_oauth_tokens(text) {
                *text = redacted;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(redact_oauth_value),
        Value::Object(map) => map.values_mut().for_each(redact_oauth_value),
        _ => {}
    }
}

/// Whether `name` is a variable whose value is a secret.
fn is_secret_name(name: &str) -> bool {
    SECRET_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
}

/// The secret values one harness redacts from its transcripts.
#[derive(Debug, Default)]
pub(crate) struct Secrets {
    /// Distinct values, longest first, so a secret that contains another is
    /// replaced whole.
    values: Vec<String>,
}

impl Secrets {
    /// The agent key (hex and `nsec`) plus every value of a secret variable
    /// in `env`. Pass every environment the agent or its tools receive.
    pub(crate) fn collect(
        keys: Option<&nostr::Keys>,
        env: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        let mut values = Vec::new();
        for (name, value) in env {
            if is_secret_name(&name) {
                if matches!(
                    name.as_str(),
                    "GITHUB_READ_TOKEN" | "GITHUB_TOKEN" | "GH_TOKEN"
                ) {
                    if let Ok(tokens) =
                        serde_json::from_str::<std::collections::BTreeMap<String, String>>(&value)
                    {
                        values.extend(tokens.into_values());
                    }
                }
                values.push(value.trim().to_owned());
            }
        }
        if let Some(keys) = keys {
            values.push(keys.secret_key().to_secret_hex());
            // Bech32 encoding of a valid secret key cannot fail.
            let Ok(nsec) = keys.secret_key().to_bech32();
            values.push(nsec);
        }
        values.retain(|value| value.len() >= MIN_SECRET_BYTES);
        values.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        values.dedup();
        Self { values }
    }

    /// Longest secret, in bytes (0 when there is none).
    pub(crate) fn longest(&self) -> usize {
        self.values.first().map_or(0, String::len)
    }

    /// `text` with every secret replaced, or `None` when it holds none.
    pub(crate) fn redact_str(&self, text: &str) -> Option<String> {
        let mut found = self.values.iter().filter(|secret| text.contains(*secret));
        let exact = found.next().map(|first| {
            let mut redacted = text.replace(first.as_str(), REDACTED);
            for secret in found {
                redacted = redacted.replace(secret.as_str(), REDACTED);
            }
            redacted
        });
        match exact {
            Some(redacted) => Some(redact_oauth_tokens(&redacted).unwrap_or(redacted)),
            None => redact_oauth_tokens(text),
        }
    }

    /// Replace every secret in every string leaf of `value`.
    pub(crate) fn redact(&self, value: &mut Value) {
        match value {
            Value::String(text) => {
                if let Some(redacted) = self.redact_str(text) {
                    *text = redacted;
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| self.redact(item)),
            Value::Object(map) => map.values_mut().for_each(|item| self.redact(item)),
            _ => {}
        }
    }

    /// Redact what was appended to `buf` at byte `appended`, where
    /// `buf[..appended]` was already redacted. Only a secret that ends past
    /// `appended` can be new, so the scan starts one secret length before it,
    /// but never before `floor` (a char boundary the caller must not rewrite).
    pub(crate) fn redact_appended(&self, buf: &mut String, appended: usize, floor: usize) {
        let window = self.longest().saturating_sub(1).max(PATTERN_WINDOW);
        let start = crate::floor_char_boundary(buf, appended.saturating_sub(window)).max(floor);
        if let Some(redacted) = self.redact_str(&buf[start..]) {
            buf.truncate(start);
            buf.push_str(&redacted);
        }
    }
}

#[cfg(test)]
mod oauth_tests {
    #[test]
    fn redact_each_owner_and_default() {
        let raw = r#"{"":"default-fixture","example-org":"organization-fixture","example-user":"personal-fixture"}"#;
        let secrets = Secrets::collect(None, [("GITHUB_READ_TOKEN".into(), raw.into())]);
        assert_eq!(
            secrets
                .redact_str("default-fixture organization-fixture personal-fixture")
                .as_deref(),
            Some("[redacted] [redacted] [redacted]")
        );
    }

    use super::*;

    const ACCESS: &str = "sk-ant-oat01-AbCdEf0123456789_abcdefghijklmnopqrstuvwxyz-ABCDEFG";
    const REFRESH: &str = "sk-ant-ort01-ZyXwVu9876543210-zyxwvutsrqponmlkjihgfedcba_ZYX";

    /// Review S1: a Claude subscription token is redacted by its prefix,
    /// with no secret value known, in plain text, JSON leaves, and a token
    /// streamed across appends. Mutation: drop `redact_oauth_tokens` from
    /// `redact_str` → the tokens survive.
    #[test]
    fn claude_oauth_tokens_are_redacted_by_prefix() {
        let secrets = Secrets::default();
        let text = format!(
            "{{\"claudeAiOauth\":{{\"accessToken\":\"{ACCESS}\",\"refreshToken\":\"{REFRESH}\"}}}}"
        );
        let redacted = secrets.redact_str(&text).unwrap();
        assert!(!redacted.contains("sk-ant-o"), "{redacted}");
        assert_eq!(redacted.matches(REDACTED_TOKEN).count(), 2);
        assert!(redacted.contains("accessToken"));
        assert_eq!(secrets.redact_str("no tokens here"), None);
        // An API key prefix is not an OAuth token and is left to exact redaction.
        assert_eq!(redact_oauth_tokens("sk-ant-api03-x"), None);

        let mut value = serde_json::json!({"output": [format!("token {ACCESS} done")]});
        secrets.redact(&mut value);
        assert_eq!(value["output"][0], format!("token {REDACTED_TOKEN} done"));

        // Streamed in small chunks, including a prefix split across chunks.
        let mut buf = String::new();
        let streamed = format!("cat .credentials.json -> {REFRESH} end");
        for chunk in streamed.as_bytes().chunks(5) {
            let appended = buf.len();
            buf.push_str(std::str::from_utf8(chunk).unwrap());
            secrets.redact_appended(&mut buf, appended, 0);
        }
        assert!(!buf.contains("sk-ant-o"), "{buf}");
        assert!(!buf.contains("ZYX"), "a token tail survived: {buf}");
        assert!(buf.ends_with(&format!("-> {REDACTED_TOKEN} end")), "{buf}");
    }
}
