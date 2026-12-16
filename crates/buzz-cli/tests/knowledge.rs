//! The executable routes knowledge operations through the enrolled provider.
#![cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

#[test]
fn knowledge_uses_provider_without_relay_credentials_and_preserves_arguments() {
    let directory = tempfile::tempdir().unwrap();
    let provider = directory.path().join("via");
    std::fs::write(&provider, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
    std::fs::set_permissions(&provider, std::fs::Permissions::from_mode(0o700)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_buzz"))
        .env_clear()
        .env("PATH", directory.path())
        .args([
            "knowledge",
            "read",
            "--space",
            "team",
            "--page",
            "Notes/$(literal).md",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "silverbullet\npilot\nread\n--space\nteam\n--page\nNotes/$(literal).md\n"
    );
    std::fs::write(&provider, "#!/bin/sh\nexit 1\n").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_buzz"))
        .env_clear()
        .env("PATH", directory.path())
        .args(["knowledge", "list", "--space", "team"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("capability refused"));
}
