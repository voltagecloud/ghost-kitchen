//! Dedicated ChatGPT device sign-in through a release-verified native Codex helper.
use crate::error::CliError;
use serde_json::Value;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command};
use zeroize::Zeroizing;

const LIMIT: usize = 16_384;

/// The only enrollment destination authorized for dedicated ChatGPT logins.
pub(super) fn allowed_target(relay: &str, manager: &str) -> bool {
    // Keep the native plugin's release source in sync in the fixture below.
    // Production builds (including Docker) need only the CLI crate inputs.
    crate::client::normalize_relay_url(relay) == "https://relay.example.invalid"
        && manager == "5555555555555555555555555555555555555555555555555555555555555555"
}

/// Parse the dedicated cache without accepting API-key authentication or unbounded tokens.
pub(super) fn parse_cache(text: &str) -> Result<Value, CliError> {
    let invalid =
        || CliError::Usage("the dedicated ChatGPT login is invalid; sign in again".into());
    if text.len() > LIMIT {
        return Err(invalid());
    }
    let value: Value = serde_json::from_str(text).map_err(|_| invalid())?;
    let tokens_ok = ["id_token", "access_token", "refresh_token", "account_id"]
        .iter()
        .all(|key| {
            value["tokens"][*key].as_str().is_some_and(|token| {
                !token.is_empty() && token.len() <= 8192 && !token.chars().any(char::is_whitespace)
            })
        });
    if value["auth_mode"] != "chatgpt" || !value["OPENAI_API_KEY"].is_null() || !tokens_ok {
        return Err(invalid());
    }
    Ok(value)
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
        let target: Value = serde_json::from_str(include_str!(
            "../../../../../voltage/paseo-setup/shared/chatgpt-target.json"
        ))
        .unwrap();
        assert!(allowed_target(
            target["relay"].as_str().unwrap(),
            target["manager"].as_str().unwrap()
        ));

        assert_eq!(
            device_code(b"Open page and enter \x1b[1mABCD-EFGH\x1b[0m"),
            Some("ABCD-EFGH".into())
        );
        assert_eq!(
            device_code(b"access_token=at-fixture-not-a-device-code"),
            None
        );
        assert!(allowed_target(
            "wss://relay.example.invalid",
            "5555555555555555555555555555555555555555555555555555555555555555"
        ));
        assert!(!allowed_target(
            "wss://other.invalid",
            "5555555555555555555555555555555555555555555555555555555555555555"
        ));
        assert!(!allowed_target(
            "wss://relay.example.invalid",
            &"a".repeat(64)
        ));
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
