pub mod binaries;

use std::path::Path;
use std::process::Command;

fn invoke(binary: &Path, args: &[&str]) -> String {
    let result = Command::new(binary)
        .args(args)
        .env_remove("BUZZ_PRIVATE_KEY")
        .env_remove("BUZZ_AUTH_TAG")
        .output()
        .unwrap();
    assert!(result.status.success(), "{binary:?} {args:?}: {result:?}");
    String::from_utf8(result.stdout).unwrap()
}

#[test]
fn both_commands_offer_the_same_cli_without_a_relay() {
    for (name, path) in [
        ("ghost-kitchen", binaries::ghost_kitchen()),
        ("buzz", binaries::buzz()),
    ] {
        let help = invoke(&path, &["--help"]);
        assert!(help.contains("Ghost Kitchen CLI"));
        assert!(help.contains(&format!("Usage: {name} ")));
        let version = invoke(&path, &["--version"]);
        assert!(version.trim_end().ends_with(env!("CARGO_PKG_VERSION")));
        assert!(
            invoke(&path, &["paseo", "setup", "--help"]).contains(&format!("{name} paseo setup"))
        );
    }
}
