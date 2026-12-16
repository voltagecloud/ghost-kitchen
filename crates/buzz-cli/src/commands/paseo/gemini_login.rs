//! Enroll a Gemini sign-in. The unmodified Antigravity CLI signs in with its
//! own Google flow in a private temporary home; setup checks the account and
//! returns agy's sign-in file, base64-encoded, for the encrypted profile. The
//! Sandbox image restores the file and checks the account again before the
//! harness starts.

use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD, Engine};
use regex::Regex;
use zeroize::Zeroizing;

use crate::error::CliError;

/// Where agy keeps its sign-in on Linux without a D-Bus keyring.
const SIGN_IN_FILE: &str = ".gemini/antigravity-cli/antigravity-oauth-token";
/// Largest sign-in file: its base64 must fit the profile's 8,192-character
/// credential limit.
const MAX_SIGN_IN_BYTES: u64 = 6_144;
/// The developer opens a URL and pastes a code back; give them ten minutes.
const SIGN_IN_WAIT: Duration = Duration::from_secs(600);
/// `agy login --status` refreshes the token once.
const STATUS_WAIT: Duration = Duration::from_secs(60);
/// Largest status output read.
const MAX_STATUS_BYTES: u64 = 4_096;
/// Google Workspace domains whose accounts may be enrolled. The Sandbox
/// image fixes the same list in its profile bootstrap.
pub(super) const WORKSPACE_DOMAINS: &[&str] = &["voltage.cloud"];

/// Sign in with `agy` and return the enrolled value.
pub(super) fn sign_in(agy: &Path) -> Result<Zeroizing<String>, CliError> {
    let home = tempfile::Builder::new()
        .prefix("buzz-gemini-")
        .tempdir()
        .map_err(|error| CliError::Other(format!("could not create a private home: {error}")))?;
    let result = sign_in_at(agy, home.path());
    if result.is_err() {
        // agy may have saved the sign-in in the system keychain instead of
        // the private home; leave nothing behind.
        let _ = wait(
            agy_command(agy, home.path(), &["logout"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn(),
            STATUS_WAIT,
        );
    }
    result
}

fn agy_command(agy: &Path, home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(agy);
    command
        .args(args)
        .env("HOME", home)
        // A subscription sign-in only: never an API key or ADC.
        .env_remove("GEMINI_API_KEY")
        .env_remove("GOOGLE_API_KEY")
        .env_remove("AGY_ADC_AUTH");
    command
}

fn sign_in_at(agy: &Path, home: &Path) -> Result<Zeroizing<String>, CliError> {
    let failed = |what: &str| CliError::Other(format!("Gemini sign-in {what}"));
    // agy prints the sign-in URL and reads the pasted code on the terminal.
    let login = agy_command(agy, home, &["login", "--no-browser"])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn();
    if !wait(login, SIGN_IN_WAIT)?.0.success() {
        return Err(failed("did not finish"));
    }
    let (status, output) = wait(
        agy_command(agy, home, &["login", "--status"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn(),
        STATUS_WAIT,
    )?;
    let domain = status
        .success()
        .then(|| signed_in_domain(&output))
        .flatten()
        .ok_or_else(|| failed("could not be verified with `agy login --status`"))?;
    if !WORKSPACE_DOMAINS.contains(&domain.as_str()) {
        return Err(CliError::Usage(format!(
            "Gemini sign-in uses {domain}; sign in with a work account in {}",
            WORKSPACE_DOMAINS.join(", ")
        )));
    }
    let file = std::fs::File::open(home.join(SIGN_IN_FILE)).map_err(|_| {
        failed(
            "was saved outside agy's file store (macOS keeps it in the Keychain); \
             run setup on Linux, such as in your Paseo daemon's terminal",
        )
    })?;
    let mut raw = Zeroizing::new(Vec::new());
    file.take(MAX_SIGN_IN_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|_| failed("file could not be read"))?;
    if raw.len() as u64 > MAX_SIGN_IN_BYTES || !is_sign_in_file(&raw) {
        return Err(failed("file has an unexpected shape"));
    }
    Ok(Zeroizing::new(STANDARD.encode(&*raw)))
}

/// Run `child` to completion within `limit`, killing it at the deadline.
/// Returns its status and up to [`MAX_STATUS_BYTES`] of piped stdout.
fn wait(child: std::io::Result<Child>, limit: Duration) -> Result<(ExitStatus, String), CliError> {
    let mut child = child.map_err(|error| {
        CliError::Other(format!(
            "could not run the Antigravity CLI (`agy`): {error}. Install it from https://antigravity.google/docs/getting-started"
        ))
    })?;
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child
            .try_wait()
            .map_err(|error| CliError::Other(format!("agy did not report its status: {error}")))?
        {
            let mut output = String::new();
            if let Some(stdout) = child.stdout.take() {
                let _ = stdout.take(MAX_STATUS_BYTES).read_to_string(&mut output);
            }
            return Ok((status, output));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(CliError::Other("agy did not finish in time".into()));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The domain in `agy login --status` output: `Signed in as <email> (<method>).`
/// The email is the one agy cached when it signed in.
fn signed_in_domain(output: &str) -> Option<String> {
    let pattern = Regex::new(
        r"^Signed in as [A-Za-z0-9._%+-]{1,64}@([a-z0-9-]{1,63}(?:\.[a-z0-9-]{1,63})+) \([^()\n]{1,64}\)\.$",
    )
    .ok()?;
    pattern
        .captures(output.trim())
        .and_then(|captures| captures.get(1))
        .map(|domain| domain.as_str().to_owned())
}

/// agy's sign-in file: a JSON object whose `token` is an object, the same
/// shape the manager and the image accept.
fn is_sign_in_file(raw: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(raw)
        .ok()
        .is_some_and(|saved| saved.get("token").is_some_and(serde_json::Value::is_object))
}

#[cfg(test)]
#[path = "gemini_login_tests.rs"]
mod tests;
