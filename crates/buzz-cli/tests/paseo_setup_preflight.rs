//! The actual executable must reject malformed structured input locally.
//! Valid-shaped semantic input is covered at the command's consumed prepare()
//! boundary using the synthetic manager transport; production still requires WSS.

pub mod binaries;

use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

#[tokio::test]
async fn malformed_structured_setup_never_contacts_the_manager() {
    let manager = nostr::Keys::generate();
    let owner = nostr::Keys::generate();
    let connections = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = {
        let connections = connections.clone();
        tokio::spawn(async move {
            while let Ok((_stream, _)) = listener.accept().await {
                connections.fetch_add(1, Ordering::SeqCst);
            }
        })
    };
    for input in [r#"{"codex_login":1}"#, "malformed-json"] {
        let mut child = tokio::process::Command::new(binaries::buzz())
            .env_clear()
            .env("BUZZ_PRIVATE_KEY", owner.secret_key().to_secret_hex())
            .env("BUZZ_RELAY_URL", format!("https://{address}"))
            .args([
                "paseo",
                "setup",
                "--input-stdin",
                "--inline-via",
                "--manager",
                &manager.public_key().to_hex(),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .await
            .unwrap();
        let output =
            tokio::time::timeout(std::time::Duration::from_secs(10), child.wait_with_output())
                .await
                .unwrap()
                .unwrap();
        assert!(!output.status.success());
        let error = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(error.contains("JSON object of string values"), "{error}");
        assert_eq!(
            connections.load(Ordering::SeqCst),
            0,
            "syntax/shape errors must make no manager connection"
        );
    }
    server.abort();
}
