//! Exercise the actual CLI over HTTP. A second POST always gets a refusal,
//! even if the first POST committed and only its response was lost.
pub mod binaries;

use std::time::Duration;

use nostr::Keys;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const ID: &str = "11111111-1111-4111-8111-111111111111";
const FORBIDDEN: &str = "HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";

async fn respond(mut stream: TcpStream, relay: &str, posts: &mut usize, first: &str) {
    let mut input = BufReader::new((&mut stream).take(65536));
    let mut line = String::new();
    input.read_line(&mut line).await.unwrap();
    let request = line.clone();
    let mut length = 0;
    let mut signed = false;
    loop {
        line.clear();
        assert!(input.read_line(&mut line).await.unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.split_once(':').unwrap();
        if name.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse::<usize>().unwrap();
        }
        if name.eq_ignore_ascii_case("authorization") {
            signed = value.trim().starts_with("Nostr ");
        }
    }
    assert!(length < 65536);
    let mut body = vec![0; length];
    input.read_exact(&mut body).await.unwrap();
    let response = match request.trim() {
        "GET / HTTP/1.1" => json!({"self":relay}).to_string(),
        "POST /query HTTP/1.1" => "[]".to_owned(),
        "POST /events HTTP/1.1" => {
            assert!(signed);
            let event: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(event["kind"], buzz_core::kind::KIND_NIP29_CREATE_GROUP);
            assert!(event["tags"]
                .as_array()
                .unwrap()
                .contains(&json!(["h", ID])));
            *posts += 1;
            let reply = if *posts == 1 { first } else { FORBIDDEN };
            stream.write_all(reply.as_bytes()).await.unwrap();
            return;
        }
        path => panic!("unexpected request {path}"),
    };
    let reply = format!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{response}",
        response.len()
    );
    stream.write_all(reply.as_bytes()).await.unwrap();
}

async fn create(first: &str) -> Value {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = Keys::generate().public_key().to_hex();
    let home = tempfile::tempdir().unwrap();
    let mut command = tokio::process::Command::new(binaries::buzz());
    command
        .env_clear()
        .env("HOME", home.path())
        .env(
            "BUZZ_PRIVATE_KEY",
            Keys::generate().secret_key().to_secret_hex(),
        )
        .env(
            "BUZZ_RELAY_URL",
            format!("http://{}", listener.local_addr().unwrap()),
        )
        .args([
            "--format",
            "json",
            "paseo",
            "channel",
            "create",
            "--id",
            ID,
            "--name",
            "Payments",
            "--visibility",
            "private",
        ])
        .kill_on_drop(true);
    let mut posts = 0;
    let output = tokio::time::timeout(Duration::from_secs(15), async {
        let result = command.output();
        tokio::pin!(result);
        loop {
            tokio::select! {
                output = &mut result => break output.unwrap(),
                connection = listener.accept() => respond(connection.unwrap().0, &relay, &mut posts, first).await,
            }
        }
    }).await.unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    let error: Value = serde_json::from_str(stderr.lines().last().unwrap()).unwrap();
    assert_eq!(
        posts, 1,
        "expected one channel POST, got {posts}, final outcome {}",
        error["channel_create"]
    );
    assert_eq!(error["retryable"], false);
    error["channel_create"].clone()
}

#[tokio::test]
async fn truncated_success_must_not_replay_into_a_refusal() {
    let partial =
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 100\r\n\r\n{\"accepted\":true,";
    assert_eq!(create(partial).await, json!({"outcome":"unconfirmed"}));
}

#[tokio::test]
async fn channel_create_stops_on_gateway_failure_or_redirect() {
    for reply in [
        "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n",
        "HTTP/1.1 307 Temporary Redirect\r\nLocation: /events\r\nContent-Length: 0\r\n\r\n",
    ] {
        assert_eq!(create(reply).await, json!({"outcome":"unconfirmed"}));
    }
}

#[tokio::test]
async fn first_post_can_definitively_refuse_a_channel() {
    assert_eq!(
        create(FORBIDDEN).await,
        json!({"outcome":"refused","code":"not_allowed"})
    );
}
