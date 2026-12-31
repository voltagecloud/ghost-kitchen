//! Newline-delimited JSON-RPC 2.0 framing for the ACP stdio transport.
//!
//! This follows `crates/buzz-agent/src/wire.rs`: bounded line reads, one
//! writer task that owns stdout, and small response builders. That module is
//! private to the buzz-agent crate, which also brings its LLM and MCP stack,
//! so the bridge keeps this small copy instead of depending on it.

use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

pub(crate) const PARSE_ERROR: i32 = -32700;
pub(crate) const INVALID_REQUEST: i32 = -32600;
pub(crate) const METHOD_NOT_FOUND: i32 = -32601;
pub(crate) const INVALID_PARAMS: i32 = -32602;
pub(crate) const INTERNAL_ERROR: i32 = -32603;

/// Largest inbound JSON-RPC line: a 320 KiB signed message budget, up to two base64
/// images, and the prompt envelope fit within 4 MiB. Longer lines are
/// discarded up to their newline and answered with a parse error.
pub(crate) const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

/// One frame read from the ACP client.
#[derive(Debug)]
pub(crate) enum Inbound {
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
    /// A response to a request. The bridge never sends client requests, so
    /// these are ignored.
    Response,
    Invalid {
        id: Value,
        code: i32,
        message: String,
    },
}

/// Messages from the stdin reader task to the bridge loop.
#[derive(Debug)]
pub(crate) enum StdinMsg {
    Frame(Inbound),
    Eof,
    Failed(String),
}

enum Line {
    Text(String),
    TooLong,
    Eof,
}

/// Read one line of at most `max` bytes. An oversized line is consumed up to
/// and including its newline and reported as [`Line::TooLong`], so the stream
/// stays in sync and the next frame parses normally.
async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    input: &mut R,
    max: usize,
) -> std::io::Result<Line> {
    let mut buf: Vec<u8> = Vec::new();
    let mut discarding = false;
    loop {
        let chunk = input.fill_buf().await?;
        if chunk.is_empty() {
            if discarding || !buf.is_empty() {
                eprintln!("acp-bridge: dropped an unterminated frame at end of input");
            }
            return Ok(Line::Eof);
        }
        let newline = chunk.iter().position(|b| *b == b'\n');
        let take = newline.map_or(chunk.len(), |i| i + 1);
        if !discarding && buf.len().saturating_add(take) > max {
            discarding = true;
            buf = Vec::new();
        }
        if !discarding {
            buf.extend_from_slice(&chunk[..take]);
        }
        input.consume(take);
        if newline.is_none() {
            continue;
        }
        if discarding {
            return Ok(Line::TooLong);
        }
        buf.pop();
        if buf.ends_with(b"\r") {
            buf.pop();
        }
        return String::from_utf8(buf).map(Line::Text).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "frame contains invalid UTF-8",
            )
        });
    }
}

/// Classify one JSON-RPC text frame.
pub(crate) fn classify(text: &str) -> Inbound {
    let mut obj = match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => {
            return Inbound::Invalid {
                id: Value::Null,
                code: INVALID_REQUEST,
                message: "jsonrpc: missing or invalid version".into(),
            };
        }
        Err(e) => {
            return Inbound::Invalid {
                id: Value::Null,
                code: PARSE_ERROR,
                message: format!("parse error: {e}"),
            };
        }
    };
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Inbound::Invalid {
            id: obj.remove("id").unwrap_or(Value::Null),
            code: INVALID_REQUEST,
            message: "jsonrpc: missing or invalid version".into(),
        };
    }
    let id = obj.remove("id");
    let method = match obj.remove("method") {
        Some(Value::String(method)) => Some(method),
        _ => None,
    };
    let params = obj.remove("params").unwrap_or(Value::Null);
    match (method, id) {
        (Some(method), Some(id)) => Inbound::Request { id, method, params },
        (Some(method), None) => Inbound::Notification { method, params },
        (None, Some(_)) => Inbound::Response,
        (None, None) => Inbound::Invalid {
            id: Value::Null,
            code: INVALID_REQUEST,
            message: "jsonrpc: missing method and id".into(),
        },
    }
}

/// Read frames from `input` until end of input or a read failure.
pub(crate) async fn read_frames<R: AsyncBufRead + Unpin>(mut input: R, tx: mpsc::Sender<StdinMsg>) {
    loop {
        let msg = match read_bounded_line(&mut input, MAX_LINE_BYTES).await {
            Ok(Line::Text(text)) if text.trim().is_empty() => continue,
            Ok(Line::Text(text)) => StdinMsg::Frame(classify(&text)),
            Ok(Line::TooLong) => StdinMsg::Frame(Inbound::Invalid {
                id: Value::Null,
                code: PARSE_ERROR,
                message: format!("frame exceeds {MAX_LINE_BYTES} bytes"),
            }),
            Ok(Line::Eof) => StdinMsg::Eof,
            Err(e) => StdinMsg::Failed(e.to_string()),
        };
        let last = matches!(msg, StdinMsg::Eof | StdinMsg::Failed(_));
        if tx.send(msg).await.is_err() || last {
            return;
        }
    }
}

/// Write each queued frame to `out` as one JSON line. Returns on the first
/// write or flush failure; dropping `rx` then makes every later send fail, so
/// the bridge loop stops instead of writing into a dead pipe.
pub(crate) async fn write_frames<W: AsyncWrite + Unpin>(mut rx: mpsc::Receiver<Value>, mut out: W) {
    while let Some(frame) = rx.recv().await {
        let mut line = match serde_json::to_string(&frame) {
            Ok(line) => line,
            Err(e) => {
                eprintln!("acp-bridge: could not serialize an outbound frame: {e}");
                continue;
            }
        };
        line.push('\n');
        if let Err(e) = out.write_all(line.as_bytes()).await {
            eprintln!("acp-bridge: stdout write failed: {e}");
            return;
        }
        if let Err(e) = out.flush().await {
            eprintln!("acp-bridge: stdout flush failed: {e}");
            return;
        }
    }
}

pub(crate) fn ok(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

pub(crate) fn err(id: Value, code: i32, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

pub(crate) fn session_update(session_id: &str, update: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": { "sessionId": session_id, "update": update },
    })
}

/// An `agent_message_chunk` update carrying `text`.
pub(crate) fn agent_text_chunk(text: &str) -> Value {
    json!({
        "sessionUpdate": "agent_message_chunk",
        "content": { "type": "text", "text": text },
    })
}

/// The prefix of the message ID that marks an agent text chunk as one Buzz
/// thread message. The Buzz threads plugin renders such a message with the
/// event's verified author instead of its `[Name]` text label.
pub(crate) const EVENT_MESSAGE_PREFIX: &str = "buzz-event:";

/// The agent text chunk that shows another participant's Buzz event `id`.
/// In thread mode it carries the event's message ID: Paseo keeps each message
/// ID as its own message, and the plugin's speaker row looks the event up.
/// Agent-mode sessions keep plain chunks; the plugin labels only threads.
pub(crate) fn peer_text_chunk(
    scope: &super::frames::Scope,
    text: &str,
    id: &nostr::EventId,
) -> Value {
    let mut update = agent_text_chunk(text);
    if scope.agent.is_none() {
        update["messageId"] = json!(format!("{EVENT_MESSAGE_PREFIX}{}", id.to_hex()));
    }
    update
}

/// An `available_commands_update` advertising `(name, description)` slash
/// commands. An empty list withdraws earlier commands.
pub(crate) fn available_commands(commands: &[(&str, &str)]) -> Value {
    let commands: Vec<Value> = commands
        .iter()
        .map(|(name, description)| json!({ "name": name, "description": description }))
        .collect();
    json!({
        "sessionUpdate": "available_commands_update",
        "availableCommands": commands,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn oversized_line_is_skipped_and_the_next_frame_still_parses() {
        let mut input = "x".repeat(32);
        input.push('\n');
        input.push_str("{\"jsonrpc\":\"2.0\",\"method\":\"m\"}\n");
        let mut reader = tokio::io::BufReader::with_capacity(8, input.as_bytes());
        assert!(matches!(
            read_bounded_line(&mut reader, 16).await.unwrap(),
            Line::TooLong
        ));
        let Line::Text(text) = read_bounded_line(&mut reader, 16 * 4).await.unwrap() else {
            panic!("expected the following frame");
        };
        assert!(matches!(classify(&text), Inbound::Notification { .. }));
        assert!(matches!(
            read_bounded_line(&mut reader, 16).await.unwrap(),
            Line::Eof
        ));
    }

    #[tokio::test]
    async fn escaped_text_uploads_and_images_fit_the_framed_reader() {
        let text = "\u{1}".repeat(30_000);
        let image = "a".repeat((1024_usize * 1024).div_ceil(3) * 4);
        let frame = json!({ "jsonrpc": "2.0", "id": 1, "method": "session/prompt", "params": {
            "sessionId": "test", "prompt": [
                {"type":"text","text":"a".repeat(4096)},
                {"type":"resource","resource":{"uri":"buzz-upload:a.md","text":text}},
                {"type":"resource","resource":{"uri":"buzz-upload:b.md","text":text}},
                {"type":"image","data":image,"mimeType":"image/png"},
                {"type":"image","data":image,"mimeType":"image/png"}
            ]
        }})
        .to_string()
            + "\n";
        assert!(frame.len() <= MAX_LINE_BYTES);
        let mut reader = tokio::io::BufReader::new(frame.as_bytes());
        let Line::Text(line) = read_bounded_line(&mut reader, MAX_LINE_BYTES)
            .await
            .unwrap()
        else {
            panic!("valid attachment envelope rejected")
        };
        assert!(matches!(classify(&line), Inbound::Request { .. }));
    }

    #[test]
    fn classify_rejects_non_jsonrpc_frames() {
        assert!(matches!(
            classify("not json"),
            Inbound::Invalid {
                code: PARSE_ERROR,
                ..
            }
        ));
        assert!(matches!(
            classify("{\"id\":1,\"method\":\"initialize\"}"),
            Inbound::Invalid {
                code: INVALID_REQUEST,
                ..
            }
        ));
        assert!(matches!(
            classify("[1,2,3]"),
            Inbound::Invalid {
                id: Value::Null,
                code: INVALID_REQUEST,
                ..
            }
        ));
    }

    #[test]
    fn classify_moves_request_notification_and_response_fields() {
        match classify(r#"{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"k":"v"}}"#) {
            Inbound::Request { id, method, params } => {
                assert_eq!(id, json!(7));
                assert_eq!(method, "session/prompt");
                assert_eq!(params, json!({"k": "v"}));
            }
            other => panic!("expected Request, got {other:?}"),
        }
        match classify(r#"{"jsonrpc":"2.0","method":"session/cancel"}"#) {
            Inbound::Notification { method, params } => {
                assert_eq!(method, "session/cancel");
                assert_eq!(params, Value::Null);
            }
            other => panic!("expected Notification, got {other:?}"),
        }
        assert!(matches!(
            classify(r#"{"jsonrpc":"2.0","id":7,"result":{}}"#),
            Inbound::Response
        ));
        assert!(matches!(
            classify(r#"{"jsonrpc":"2.0","method":123}"#),
            Inbound::Invalid {
                id: Value::Null,
                code: INVALID_REQUEST,
                ..
            }
        ));
    }
}
