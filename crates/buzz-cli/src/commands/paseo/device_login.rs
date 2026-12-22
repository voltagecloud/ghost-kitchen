//! Dedicated ChatGPT device sign-in through a release-verified native Codex helper.
use crate::error::CliError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, fmt, path::Path, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command};
use zeroize::{Zeroize, Zeroizing};

const LIMIT: usize = 16_384;

/// The only enrollment destination authorized for dedicated ChatGPT logins, as
/// compact JSON. A release build sets `GHOST_KITCHEN_CHATGPT_TARGET` from its
/// reviewed release manifest (`scripts/package-paseo-setup.py target`), and the
/// packager refuses a CLI that does not carry the manifest's target. Other builds
/// (including Docker) get the unreachable sample in
/// `voltage/paseo-setup/shared/chatgpt-target.json`.
const TARGET: &str = match option_env!("GHOST_KITCHEN_CHATGPT_TARGET") {
    Some(target) => target,
    None => {
        r#"{"relay":"wss://relay.example.invalid","manager":"5555555555555555555555555555555555555555555555555555555555555555"}"#
    }
};

/// Compiled enrollment target `{relay, manager}` for dedicated ChatGPT logins.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LoginTarget {
    relay: String,
    manager: String,
}

impl LoginTarget {
    /// Parse a compiled target. Anything but a `wss://` relay URL and a
    /// lowercase 64-char hex manager key fails closed: sign-in sends a ChatGPT
    /// credential to this relay, never over plain `ws://`.
    pub(super) fn parse(text: &str) -> Option<Self> {
        let parsed: Self = serde_json::from_str(text).ok()?;
        let relay_ok =
            parsed.relay.starts_with("wss://") && !parsed.relay.chars().any(char::is_whitespace);
        let manager_ok = parsed.manager.len() == 64
            && parsed
                .manager
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        (relay_ok && manager_ok).then(|| Self {
            relay: crate::client::normalize_relay_url(&parsed.relay),
            manager: parsed.manager,
        })
    }

    /// Whether `(relay, manager)` matches this authorized destination.
    pub(super) fn matches(&self, relay: &str, manager: &str) -> bool {
        crate::client::normalize_relay_url(relay) == self.relay && manager == self.manager
    }
}

/// Whether a relay and manager are this build's authorized enrollment destination.
pub(super) fn allowed_target(relay: &str, manager: &str) -> bool {
    LoginTarget::parse(TARGET).is_some_and(|target| target.matches(relay, manager))
}

/// Validated OAuth token bundle inside a Codex dedicated login cache.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct TokenSet {
    pub id_token: String,
    pub access_token: String,
    pub refresh_token: String,
    pub account_id: String,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

impl TokenSet {
    fn valid(&self) -> bool {
        [
            self.id_token.as_str(),
            self.access_token.as_str(),
            self.refresh_token.as_str(),
            self.account_id.as_str(),
        ]
        .iter()
        .all(|token| {
            !token.is_empty() && token.len() <= 8192 && !token.chars().any(char::is_whitespace)
        })
    }
}

impl fmt::Debug for TokenSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenSet")
            .field("id_token", &"<redacted>")
            .field("access_token", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("account_id", &"<redacted>")
            .finish()
    }
}

impl Drop for TokenSet {
    fn drop(&mut self) {
        self.id_token.zeroize();
        self.access_token.zeroize();
        self.refresh_token.zeroize();
        self.account_id.zeroize();
    }
}

/// Typed dedicated ChatGPT login cache (`auth.json`).
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct TokenCache {
    pub auth_mode: String,
    #[serde(
        default,
        rename = "OPENAI_API_KEY",
        skip_serializing_if = "Option::is_none"
    )]
    pub openai_api_key: Option<Value>,
    pub tokens: TokenSet,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

impl TokenCache {
    /// Parse and validate a dedicated ChatGPT cache without accepting API-key
    /// authentication or unbounded tokens.
    pub(super) fn parse(text: &str) -> Result<Self, CliError> {
        let invalid =
            || CliError::Usage("the dedicated ChatGPT login is invalid; sign in again".into());
        if text.len() > LIMIT {
            return Err(invalid());
        }
        let cache: Self = serde_json::from_str(text).map_err(|_| invalid())?;
        if cache.auth_mode != "chatgpt" || cache.openai_api_key.is_some() || !cache.tokens.valid() {
            return Err(invalid());
        }
        Ok(cache)
    }

    /// Serialize this validated cache for inclusion in an encrypted enroll request.
    pub(super) fn to_value(&self) -> Result<Value, CliError> {
        serde_json::to_value(self).map_err(|_| {
            CliError::Usage("the dedicated ChatGPT login is invalid; sign in again".into())
        })
    }
}

impl fmt::Debug for TokenCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenCache")
            .field("auth_mode", &self.auth_mode)
            .field("tokens", &self.tokens)
            .finish()
    }
}

/// Parse the dedicated cache without accepting API-key authentication or unbounded tokens.
pub(super) fn parse_cache(text: &str) -> Result<TokenCache, CliError> {
    TokenCache::parse(text)
}

fn device_code(bytes: &[u8]) -> Option<String> {
    let ansi = regex::Regex::new(r"\x1b\[[0-9;]*m").ok()?;
    let plain = String::from_utf8_lossy(bytes);
    let plain = ansi.replace_all(&plain, "");
    regex::Regex::new(r"\b[A-Z0-9]{4}-[A-Z0-9]{4,6}\b")
        .ok()?
        .find(&plain)
        .map(|code| code.as_str().to_owned())
}

/// Execute only the helper and isolated directory supplied by the trusted plugin.
/// The private result goes to the explicit credential-stdout caller, never a status RPC.
pub(super) async fn run(executable: &Path, home: &Path) -> Result<Zeroizing<String>, CliError> {
    let failed = || {
        CliError::Other(
            "ChatGPT sign-in did not complete. Check device sign-in availability and retry.".into(),
        )
    };
    if !executable.is_absolute() || !home.is_absolute() {
        return Err(failed());
    }
    if !home.is_dir()
        || std::fs::read_dir(home)
            .map_err(|_| failed())?
            .next()
            .is_some()
    {
        return Err(failed());
    }
    let mut child = Command::new(executable)
        .args([
            "-c",
            "cli_auth_credentials_store=\"file\"",
            "login",
            "--device-auth",
        ])
        .env_clear()
        .env("HOME", home)
        .env("CODEX_HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| failed())?;
    let mut stdout = child.stdout.take().ok_or_else(failed)?;
    let mut stderr = child.stderr.take().ok_or_else(failed)?;
    let mut out = [0u8; 1024];
    let mut err = [0u8; 1024];
    let mut captured = Zeroizing::new(Vec::new());
    let mut out_done = false;
    let mut err_done = false;
    let mut shown = None;
    let result = tokio::time::timeout(Duration::from_secs(16 * 60), async {
        while !out_done || !err_done {
            let bytes = tokio::select! {
                read = stdout.read(&mut out), if !out_done => {
                    let count = read.map_err(|_| failed())?;
                    if count == 0 { out_done = true; continue; }
                    &out[..count]
                }
                read = stderr.read(&mut err), if !err_done => {
                    let count = read.map_err(|_| failed())?;
                    if count == 0 { err_done = true; continue; }
                    &err[..count]
                }
            };
            if captured.len() + bytes.len() > LIMIT {
                return Err(failed());
            }
            captured.extend_from_slice(bytes);
            if let Some(code) = device_code(&captured) {
                if shown.as_ref() != Some(&code) {
                    // Only the supported URL and one-time code cross this output boundary.
                    eprintln!("Open https://auth.openai.com/codex/device and enter {code}.");
                    shown = Some(code);
                }
            }
        }
        if !child.wait().await.map_err(|_| failed())?.success() {
            return Err(failed());
        }
        let path = home.join("auth.json");
        if tokio::fs::metadata(&path)
            .await
            .map_err(|_| failed())?
            .len()
            > LIMIT as u64
        {
            return Err(failed());
        }
        let mut cache = Zeroizing::new(String::new());
        tokio::fs::File::open(path)
            .await
            .map_err(|_| failed())?
            .take((LIMIT + 1) as u64)
            .read_to_string(&mut cache)
            .await
            .map_err(|_| failed())?;
        parse_cache(&cache)?;
        Ok(cache)
    })
    .await;
    match result {
        Ok(Ok(cache)) => Ok(cache),
        _ => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            Err(failed())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_prompt_and_destination_are_narrow() {
        if option_env!("GHOST_KITCHEN_CHATGPT_TARGET").is_none() {
            // Without a release target, the CLI and the checkout's plugin share the sample.
            let target: Value = serde_json::from_str(include_str!(
                "../../../../../voltage/paseo-setup/shared/chatgpt-target.json"
            ))
            .unwrap();
            assert!(allowed_target(
                target["relay"].as_str().unwrap(),
                target["manager"].as_str().unwrap()
            ));
        }

        assert_eq!(
            device_code(b"Open page and enter \x1b[1mABCD-EFGH\x1b[0m"),
            Some("ABCD-EFGH".into())
        );
        assert_eq!(
            device_code(b"access_token=at-fixture-not-a-device-code"),
            None
        );
        let target = LoginTarget::parse(TARGET).unwrap();
        let relay = target.relay.replace("https://", "wss://");
        assert!(allowed_target(&relay, &target.manager));
        assert!(allowed_target(&format!("{relay}/"), &target.manager));
        assert!(!allowed_target("wss://other.invalid", &target.manager));
        assert!(!allowed_target(&relay, &"a".repeat(64)));
    }

    #[test]
    fn compiled_target_fails_closed_unless_exact() {
        let key = "1".repeat(64);
        assert_eq!(
            LoginTarget::parse(&format!(
                r#"{{"relay":"wss://relay.test/","manager":"{key}"}}"#
            )),
            Some(LoginTarget {
                relay: "https://relay.test".into(),
                manager: key.clone(),
            })
        );
        for text in [
            String::new(),
            "not json".into(),
            format!(r#"{{"relay":"https://relay.test","manager":"{key}"}}"#),
            format!(r#"{{"relay":"ws://relay.test","manager":"{key}"}}"#),
            format!(r#"{{"relay":"wss://relay .test","manager":"{key}"}}"#),
            format!(
                r#"{{"relay":"wss://relay.test","manager":"{}"}}"#,
                "A".repeat(64)
            ),
            format!(
                r#"{{"relay":"wss://relay.test","manager":"{}"}}"#,
                "1".repeat(63)
            ),
            format!(r#"{{"relay":"wss://relay.test","manager":"{key}","extra":1}}"#),
        ] {
            assert_eq!(LoginTarget::parse(&text), None, "{text}");
        }
    }

    #[test]
    fn token_cache_validates_fields_rejects_api_keys_and_redacts_debug() {
        let valid = r#"{"auth_mode":"chatgpt","OPENAI_API_KEY":null,"tokens":{"id_token":"SYNTHETIC_ID","access_token":"SYNTHETIC_ACCESS","refresh_token":"SYNTHETIC_REFRESH","account_id":"SYNTHETIC_ACCOUNT"}}"#;
        let parsed = TokenCache::parse(valid).unwrap();
        assert_eq!(parsed.tokens.refresh_token, "SYNTHETIC_REFRESH");
        let debug = format!("{parsed:?}");
        for secret in ["SYNTHETIC_ID", "SYNTHETIC_ACCESS", "SYNTHETIC_REFRESH"] {
            assert!(!debug.contains(secret), "{secret} leaked in {debug}");
        }
        for bad in [
            r#"{"auth_mode":"apikey","tokens":{"id_token":"a","access_token":"b","refresh_token":"c","account_id":"d"}}"#,
            r#"{"auth_mode":"chatgpt","OPENAI_API_KEY":"sk-live","tokens":{"id_token":"a","access_token":"b","refresh_token":"c","account_id":"d"}}"#,
            r#"{"auth_mode":"chatgpt","tokens":{"id_token":"a b","access_token":"b","refresh_token":"c","account_id":"d"}}"#,
            r#"{"auth_mode":"chatgpt","tokens":{"id_token":"a","access_token":"b","refresh_token":"c"}}"#,
        ] {
            assert!(TokenCache::parse(bad).is_err(), "{bad}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_device_flow_uses_a_dedicated_home_and_no_inherited_credentials() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let helper = directory.path().join("codex-fixture");
        let home = directory.path().join("login");
        std::fs::create_dir(&home).unwrap();
        let script = r#"#!/bin/sh
[ -z "$BUZZ_PRIVATE_KEY$OPENAI_API_KEY$GH_TOKEN$OP_SERVICE_ACCOUNT_TOKEN" ] || exit 7
[ "$HOME" = "$CODEX_HOME" ] || exit 8
printf 'Open page and enter ABCD-EFGH\n' >&2
printf '%s' '{"auth_mode":"chatgpt","tokens":{"id_token":"SYNTHETIC_ID","access_token":"SYNTHETIC_ACCESS","refresh_token":"SYNTHETIC_ONLY","account_id":"SYNTHETIC_ACCOUNT"}}' > "$CODEX_HOME/auth.json"
"#;
        std::fs::write(&helper, script).unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let result = run(&helper, &home).await.unwrap();
        let value: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(value["tokens"]["refresh_token"], "SYNTHETIC_ONLY");
        // A second attempt cannot clear an existing login directory.
        assert!(run(&helper, &home).await.is_err());
    }
}
