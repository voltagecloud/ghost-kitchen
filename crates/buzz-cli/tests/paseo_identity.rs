//! `buzz paseo identity` derives the owner public key locally, without a relay.

pub mod binaries;

fn identity_with(key: &str, auth_tag: Option<&str>) -> std::process::Output {
    let mut command = std::process::Command::new(binaries::buzz());
    command
        .args(["paseo", "identity"])
        // Nothing listens here: the command must not need the relay.
        .env("BUZZ_RELAY_URL", "wss://127.0.0.1:9")
        .env("BUZZ_PRIVATE_KEY", key)
        .env_remove("BUZZ_AUTH_TAG")
        .env_remove("BUZZ_OUTPUT_FORMAT");
    if let Some(tag) = auth_tag {
        command.env("BUZZ_AUTH_TAG", tag);
    }
    command.output().unwrap()
}

fn identity(key: &str) -> std::process::Output {
    identity_with(key, None)
}

#[test]
fn identity_prints_only_the_public_key_of_hex_and_nsec_keys() {
    // NIP-19's example key pair.
    let hex = "67dea2ed018072d675f5415ecfaed7d2597555e202d85b3d65ea4e58d2d92ffa";
    let nsec = "nsec1vl029mgpspedva04g90vltkh6fvh240zqtv9k0t9af8935ke9laqsnlfe5";
    let expected = "7e7e9c42a91bfef19fa929e5fda1b72e0ebc1a4c1141673e2794234d86addf4e";
    for key in [hex, nsec] {
        let output = identity(key);
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let value: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(value, serde_json::json!({ "pubkey": expected }));
        assert!(!stdout.contains(hex) && !stdout.contains(nsec));
    }
}

#[test]
fn identity_refuses_keys_outside_the_curve_order_without_echoing_them() {
    let order = "fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141";
    for key in ["0".repeat(64).as_str(), order, "not-a-key"] {
        let output = identity(key);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains(key));
        // Ghost Kitchen Setup maps this text to its invalid_key code.
        assert!(stderr.contains("invalid BUZZ_PRIVATE_KEY"), "{stderr}");
    }
}

#[test]
fn identity_ignores_relay_settings_such_as_a_malformed_auth_tag() {
    let hex = "67dea2ed018072d675f5415ecfaed7d2597555e202d85b3d65ea4e58d2d92ffa";
    let output = identity_with(hex, Some("[auth,not-a-key,,not-a-signature]"));
    assert!(output.status.success(), "{output:?}");
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        value["pubkey"],
        "7e7e9c42a91bfef19fa929e5fda1b72e0ebc1a4c1141673e2794234d86addf4e"
    );
}
