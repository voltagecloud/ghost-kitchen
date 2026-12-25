//! Real CLI boundary with a synthetic helper; no provider or relay traffic.

pub mod binaries;

#[cfg(unix)]
#[test]
fn approved_websocket_target_reaches_isolated_helper_after_cli_normalization() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let helper = directory.path().join("synthetic-helper");
    let home = directory.path().join("dedicated");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(&helper, r#"#!/bin/sh
printf '%s' '{"auth_mode":"chatgpt","tokens":{"id_token":"SYNTHETIC_ID","access_token":"SYNTHETIC_ACCESS","refresh_token":"SYNTHETIC_REFRESH","account_id":"SYNTHETIC_ACCOUNT"}}' > "$CODEX_HOME/auth.json"
"#).unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let output = std::process::Command::new(binaries::buzz())
        .env_clear()
        .env("BUZZ_PRIVATE_KEY", "01".repeat(32))
        .env("BUZZ_RELAY_URL", "wss://relay.example.invalid")
        .env("BUZZ_SETUP_CODEX_EXECUTABLE", &helper)
        .env("BUZZ_SETUP_CODEX_HOME", &home)
        .args([
            "paseo",
            "login",
            "--credential-stdout",
            "--manager",
            "5555555555555555555555555555555555555555555555555555555555555555",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["tokens"]["refresh_token"], "SYNTHETIC_REFRESH");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("SYNTHETIC_REFRESH"));
}

#[test]
fn structured_via_paths_wait_for_manager_preflight() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        file.path(),
        "[providers.fixture]\ntype=\"1password\"\n[services.fixture]\nprovider=\"fixture\"\n",
    )
    .unwrap();
    for inline in [false, true] {
        let mut command = Command::new(binaries::buzz());
        command
            .env_clear()
            .env("BUZZ_PRIVATE_KEY", "01".repeat(32))
            .env("BUZZ_RELAY_URL", "wss://relay.example.invalid")
            .args([
                "paseo",
                "setup",
                "--input-stdin",
                "--manager",
                "intentionally-invalid-manager",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if inline {
            command.arg("--inline-via");
        }
        let mut child = command.spawn().unwrap();
        let input = serde_json::json!({"via_profile":file.path().to_str().unwrap()}).to_string();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        let error = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(!output.status.success());
        assert!(
            error.contains("invalid manager public key"),
            "valid-shaped configuration must wait for manager preflight: {error}"
        );
    }
}
