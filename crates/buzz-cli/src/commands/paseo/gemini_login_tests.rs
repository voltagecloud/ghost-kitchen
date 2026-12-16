use super::*;
use std::os::unix::fs::PermissionsExt;

/// A stand-in `agy`: `login --no-browser` writes a sign-in file for `email`
/// (unless `file` is false), `login --status` answers as agy 1.5.29 does
/// (or fails when `verified` is false), and `logout` is recorded.
fn fake_agy(dir: &Path, email: &str, verified: bool, file: bool) -> std::path::PathBuf {
    let script = dir.join("agy");
    let save = if file {
        format!(
            r#"mkdir -p "$HOME/.gemini/antigravity-cli" && printf '%s' '{{"token":{{"refresh_token":"synthetic"}},"auth_method":"consumer","id_token_email":"{email}"}}' > "$HOME/.gemini/antigravity-cli/antigravity-oauth-token""#
        )
    } else {
        "true".into()
    };
    let status = if verified {
        format!("echo 'Signed in as {email} (Google OAuth).'")
    } else {
        "echo 'Error: not signed in' >&2; exit 1".into()
    };
    let body = format!(
        "#!/bin/sh\n\
         [ -z \"$GEMINI_API_KEY$AGY_ADC_AUTH\" ] || exit 9\n\
         case \"$1 $2\" in\n\
         'login --no-browser') {save} ;;\n\
         'login --status') {status} ;;\n\
         'logout ') touch \"{}/logged-out\" ;;\n\
         *) exit 2 ;;\n\
         esac\n",
        dir.display()
    );
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    script
}

#[test]
fn enrolls_the_sign_in_file_of_an_approved_workspace_account() {
    let dir = tempfile::tempdir().unwrap();
    let agy = fake_agy(dir.path(), "ada@voltage.cloud", true, true);
    let value = sign_in(&agy).unwrap();
    let raw = STANDARD.decode(value.as_str()).unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(saved["token"]["refresh_token"], "synthetic");
    assert_eq!(saved["id_token_email"], "ada@voltage.cloud");
    assert!(!dir.path().join("logged-out").exists());
}

#[test]
fn refuses_and_signs_out_an_account_outside_the_workspace_domains() {
    let dir = tempfile::tempdir().unwrap();
    for email in ["ada@gmail.com", "ada@voltage.cloud.example.com"] {
        let agy = fake_agy(dir.path(), email, true, true);
        let error = sign_in(&agy).unwrap_err().to_string();
        assert!(error.contains("work account in voltage.cloud"), "{error}");
        assert!(dir.path().join("logged-out").exists(), "{email}");
        std::fs::remove_file(dir.path().join("logged-out")).unwrap();
    }
}

#[test]
fn refuses_a_sign_in_agy_cannot_verify_or_did_not_save_to_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let unverified = fake_agy(dir.path(), "ada@voltage.cloud", false, true);
    assert!(sign_in(&unverified)
        .unwrap_err()
        .to_string()
        .contains("could not be verified"));
    assert!(dir.path().join("logged-out").exists());
    std::fs::remove_file(dir.path().join("logged-out")).unwrap();
    let keychain = fake_agy(dir.path(), "ada@voltage.cloud", true, false);
    assert!(sign_in(&keychain)
        .unwrap_err()
        .to_string()
        .contains("outside agy's file store"));
    assert!(dir.path().join("logged-out").exists());
}

#[test]
fn reads_only_the_documented_status_line() {
    assert_eq!(
        signed_in_domain("Signed in as ada@voltage.cloud (Google OAuth).\n").as_deref(),
        Some("voltage.cloud")
    );
    for output in [
        "Signed in as ada@voltage.cloud.",
        "Signed in as ada@Voltage.Cloud (Google OAuth).",
        "Signed in as ada@voltage.cloud (Google OAuth).\nSigned in as eve@gmail.com (Google OAuth).",
        "Error: not signed in; run 'agy login' to sign in",
    ] {
        assert_eq!(signed_in_domain(output), None, "{output}");
    }
}

#[test]
fn accepts_only_a_sign_in_file_holding_a_token_object() {
    assert!(is_sign_in_file(br#"{"token":{},"auth_method":"consumer"}"#));
    for raw in [&b"[]"[..], br#"{"token":"x"}"#, b"not json"] {
        assert!(!is_sign_in_file(raw));
    }
}
