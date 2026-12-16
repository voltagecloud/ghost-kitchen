//! The harness's private MCP environment.
//!
//! `buzz-acp` keeps credentials such as `BUZZ_PRIVATE_KEY`, `BUZZ_AUTH_TAG`,
//! and forwarded model tokens out of `session/new`, because adapters can put
//! that request on a runtime's command line. It writes them to a 0600 file
//! and names the file in [`ENV_FILE_VAR`]. The server loads the file before it
//! starts any thread, so the shell tool, `buzz`, and Git inherit the values.

use std::io::Read;
use std::path::Path;

/// Names the file. `buzz-acp` sets the same name.
pub(crate) const ENV_FILE_VAR: &str = "BUZZ_ACP_MCP_ENV_FILE";

/// The harness writes a few kilobytes; refuse anything far larger.
const MAX_ENV_FILE_BYTES: u64 = 1 << 20;

#[derive(serde::Deserialize)]
struct EnvVar {
    name: String,
    value: String,
}

/// Read the file's variables. Errors never quote file content, which holds
/// secrets.
pub(crate) fn read(path: &Path) -> Result<Vec<(String, String)>, String> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_ENV_FILE_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|error| format!("cannot read {ENV_FILE_VAR} {}: {error}", path.display()))?;
    if bytes.len() as u64 > MAX_ENV_FILE_BYTES {
        return Err(format!("{ENV_FILE_VAR} exceeds {MAX_ENV_FILE_BYTES} bytes"));
    }
    let vars: Vec<EnvVar> = serde_json::from_slice(&bytes)
        .map_err(|_| format!("{ENV_FILE_VAR} is not a JSON array of name/value pairs"))?;
    vars.into_iter()
        .map(|var| {
            // `set_var` panics on these.
            let valid_name =
                !var.name.is_empty() && !var.name.contains('=') && !var.name.contains('\0');
            if !valid_name || var.value.contains('\0') {
                return Err(format!("{ENV_FILE_VAR} has an invalid variable"));
            }
            Ok((var.name, var.value))
        })
        .collect()
}

/// Read the file named by [`ENV_FILE_VAR`] without touching this process's
/// environment. Empty when the variable is unset.
pub(crate) fn read_from_env() -> Result<Vec<(String, String)>, String> {
    match std::env::var_os(ENV_FILE_VAR) {
        Some(path) => read(Path::new(&path)),
        None => Ok(Vec::new()),
    }
}

/// Load the file named by [`ENV_FILE_VAR`], if set, into this process's
/// environment. Call only while the process is single-threaded.
///
/// The variable is then removed, so a nested `buzz-dev-mcp` that the shell
/// starts cannot load this server's file over its own environment.
pub(crate) fn load() -> Result<(), String> {
    let Some(path) = std::env::var_os(ENV_FILE_VAR) else {
        return Ok(());
    };
    for (name, value) in read(Path::new(&path))? {
        std::env::set_var(name, value);
    }
    std::env::remove_var(ENV_FILE_VAR);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(content: &[u8]) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut file, content).unwrap();
        file
    }

    #[test]
    fn reads_every_variable_in_order() {
        let f = file(
            br#"[{"name":"BUZZ_PRIVATE_KEY","value":"synthetic-key"},{"name":"GIT_CONFIG_VALUE_0","value":"a=b"}]"#,
        );
        assert_eq!(
            read(f.path()).unwrap(),
            [
                ("BUZZ_PRIVATE_KEY".into(), "synthetic-key".into()),
                ("GIT_CONFIG_VALUE_0".into(), "a=b".into()),
            ]
        );
    }

    #[test]
    fn errors_never_quote_secret_content() {
        for content in [
            &br#"{"name":"X","value":"synthetic-secret"}"#[..],
            br#"[{"name":"X=Y","value":"synthetic-secret"}]"#,
            br#"[{"name":"","value":"synthetic-secret"}]"#,
            b"[{\"name\":\"X\",\"value\":\"synthetic-secret\\u0000\"}]",
            b"synthetic-secret",
        ] {
            let error = read(file(content).path()).unwrap_err();
            assert!(!error.contains("synthetic-secret"), "{error}");
        }
    }

    #[test]
    fn oversized_and_missing_files_fail_closed() {
        let big = vec![b' '; MAX_ENV_FILE_BYTES as usize + 1];
        assert!(read(file(&big).path()).unwrap_err().contains("exceeds"));
        let missing = tempfile::tempdir().unwrap().path().join("gone.json");
        assert!(read(&missing).is_err());
    }
}
