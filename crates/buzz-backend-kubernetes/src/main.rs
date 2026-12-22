//! Kubernetes backend provider for Buzz remote agents
//! (spec `docs/remote-agents.md`).
//!
//! One process per operation: read exactly one JSON request from stdin, write
//! exactly one JSON response to stdout, exit. The exit code carries exactly
//! one bit — 0 for a response that was produced, 1 for a failure to produce
//! one. Everything a caller needs to distinguish is *inside* the response's
//! `ok` field, because a provider that encoded outcomes in exit codes would
//! have a second, redundant error channel to keep in sync (§Provider Protocol).

use buzz_backend_kubernetes::provider::{check_identity, respond};
use buzz_backend_kubernetes::wire::Response;
use std::io::Read;

const MAX_REQUEST_BYTES: usize = 4 * 1024 * 1024;

fn read_request(reader: impl Read) -> std::io::Result<Result<String, &'static str>> {
    let mut bytes = Vec::new();
    reader
        .take((MAX_REQUEST_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_REQUEST_BYTES {
        return Ok(Err("request exceeds maximum size"));
    }
    String::from_utf8(bytes)
        .map(Ok)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

fn main() {
    // rustls needs a process-level provider before the first TLS connection.
    // The release build compiles every sidecar in one cargo invocation, which
    // unifies the `ring` and `aws-lc-rs` features and leaves rustls unable to
    // auto-select — so this is an explicit install, not a default.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let input = match read_request(std::io::stdin()) {
        Ok(input) => input,
        Err(e) => {
            // No request means no request_id and no response contract to honor.
            // This is the one path that exits nonzero.
            eprintln!("could not read the request from stdin: {e}");
            std::process::exit(1);
        }
    };

    let response = match input {
        Err(msg) => Response::error(msg),
        Ok(input) => match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
            [] => respond(&input),
            [flag] if flag == "--check-identity" => check_identity(&input),
            _ => Response::error("unsupported provider arguments"),
        },
    };
    println!(
        "{}",
        serde_json::to_string(&response).unwrap_or_else(|e| {
            // The response types are plain data; this cannot fail in practice,
            // and a hand-built object is still a conforming response.
            format!(r#"{{"ok":false,"error":"could not serialize a response: {e}"}}"#)
        })
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_multibyte_utf8_request_returns_size_refusal_instead_of_utf8_error() {
        let mut payload = vec![b' '; MAX_REQUEST_BYTES];
        // Four-byte UTF-8 sequence starting at MAX_REQUEST_BYTES so byte
        // MAX_REQUEST_BYTES + 1 splits the code point mid-character.
        payload.extend_from_slice("🦀".as_bytes());
        assert_eq!(
            read_request(payload.as_slice()).unwrap(),
            Err("request exceeds maximum size")
        );
    }

    #[test]
    fn in_limit_invalid_utf8_returns_io_error() {
        let bad = [0xff_u8, 0xfe_u8];
        let err = read_request(bad.as_slice()).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }
}
