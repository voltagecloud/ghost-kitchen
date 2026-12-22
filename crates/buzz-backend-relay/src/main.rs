//! Relay provider for Buzz remote agents (`docs/remote-agents.md` §Relay
//! transport). One process per operation: one JSON request on stdin, one
//! JSON response on stdout. The exit code is 1 only when no request could
//! be read; every outcome, refusals included, is inside the response.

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
    // rustls needs a process-level provider before the first TLS connection;
    // the release build unifies ring and aws-lc-rs, so it cannot auto-select.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let input = match read_request(std::io::stdin()) {
        Ok(input) => input,
        Err(_) => {
            eprintln!("could not read the request from stdin");
            std::process::exit(1);
        }
    };
    let response = if std::env::args().len() > 1 {
        serde_json::json!({"ok": false, "error": "unsupported provider arguments"})
    } else {
        match input {
            Err(msg) => serde_json::json!({"ok": false, "error": msg}),
            Ok(input) => buzz_backend_relay::respond(&input),
        }
    };
    println!("{response}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_multibyte_utf8_request_returns_size_refusal_instead_of_utf8_error() {
        let mut payload = vec![b' '; MAX_REQUEST_BYTES];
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
