use std::collections::VecDeque;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use nostr::{Event, Keys, Tag};
use serde_json::Value;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderMap;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{
    client_async_with_config, connect_async_with_config, tungstenite::Message, MaybeTlsStream,
    WebSocketStream,
};
use tracing::debug;

use crate::error::WsClientError;
use crate::message::{build_auth_event, parse_relay_message, OkResponse, RelayMessage};

type WsStream = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// Seconds to wait for the relay to send the NIP-42 AUTH challenge after connecting.
pub const AUTH_CHALLENGE_TIMEOUT_SECS: u64 = 20;

/// Seconds to wait for the relay's OK response to the AUTH event.
pub const AUTH_OK_TIMEOUT_SECS: u64 = 20;

/// Seconds to wait for the relay's OK response to a published event.
pub const PUBLISH_OK_TIMEOUT_SECS: u64 = 30;

/// Maximum incoming WebSocket message size accepted from a relay (16 MiB).
pub const MAX_WS_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// Maximum incoming WebSocket frame payload size accepted from a relay (4 MiB).
pub const MAX_WS_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Maximum number of unread relay messages buffered while waiting for AUTH or OK.
/// Sized to comfortably hold multi-REQ initial sync bursts while still bounding
/// memory alongside [`MAX_BUFFERED_BYTES`].
pub const MAX_BUFFERED_MESSAGES: usize = 16_384;

/// Maximum total wire bytes of unread relay messages buffered while waiting for AUTH or OK.
pub const MAX_BUFFERED_BYTES: usize = 16 * 1024 * 1024;

fn ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_WS_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_WS_FRAME_BYTES))
        .max_write_buffer_size(MAX_WS_MESSAGE_BYTES)
}

/// A NIP-42-capable WebSocket connection to a Nostr relay.
pub struct NostrWsConnection {
    ws: WsStream,
    /// Messages read while waiting for something else, each with when it
    /// was read and its wire byte length.
    buffer: VecDeque<(Instant, RelayMessage, usize)>,
    buffered_bytes: usize,
    last_read: Instant,
    pending_challenge: Option<String>,
    relay_url: String,
}

impl NostrWsConnection {
    /// Connects to the relay at `url` and performs NIP-42 authentication with `keys`.
    ///
    /// Pass `auth_tag` to include a NIP-OA authorization tag in the AUTH event.
    pub async fn connect_authenticated(
        url: &str,
        keys: &Keys,
        auth_tag: Option<&Tag>,
    ) -> Result<Self, WsClientError> {
        Self::connect_authenticated_with_headers(url, keys, auth_tag, HeaderMap::new()).await
    }

    /// [`Self::connect_authenticated`], sending `headers` on the WebSocket upgrade request.
    ///
    /// Use this for credentials the relay checks at upgrade time, such as a NIP-FI
    /// `Nostr-Federated-Identity` assertion that must pair with the NIP-42 AUTH key.
    pub async fn connect_authenticated_with_headers(
        url: &str,
        keys: &Keys,
        auth_tag: Option<&Tag>,
        headers: HeaderMap,
    ) -> Result<Self, WsClientError> {
        let mut conn = Self::connect_with_headers(url, headers).await?;
        conn.authenticate(keys, auth_tag).await?;
        Ok(conn)
    }

    /// Connects to the relay at `url` without performing authentication.
    pub async fn connect(url: &str) -> Result<Self, WsClientError> {
        Self::connect_with_headers(url, HeaderMap::new()).await
    }

    /// [`Self::connect`], sending `headers` on the WebSocket upgrade request.
    ///
    /// The headers are added after the handshake headers, so supplying a handshake
    /// header such as `Sec-WebSocket-Key` replaces it and breaks the upgrade.
    pub async fn connect_with_headers(
        url: &str,
        headers: HeaderMap,
    ) -> Result<Self, WsClientError> {
        let parsed = url
            .parse::<url::Url>()
            .map_err(|e| WsClientError::Url(e.to_string()))?;

        let mut request = parsed.as_str().into_client_request()?;
        request.headers_mut().extend(headers);

        let (ws, _response) = connect_async_with_config(request, Some(ws_config()), false)
            .await
            .map_err(WsClientError::WebSocket)?;

        debug!("connected to relay at {url}");

        Ok(Self::from_stream(ws, url))
    }

    /// [`Self::connect`], but opens a plaintext TCP connection to `addr`
    /// (`host:port`) instead of resolving the URL's host.
    ///
    /// The URL still supplies the `Host` header and NIP-42 relay tag, even when
    /// it is `wss://`, so a client inside the relay's cluster can reach a
    /// community through the relay's plaintext service address and still
    /// authenticate for the community's public URL.
    pub async fn connect_to_addr(url: &str, addr: &str) -> Result<Self, WsClientError> {
        let parsed = url
            .parse::<url::Url>()
            .map_err(|e| WsClientError::Url(e.to_string()))?;
        let request = parsed.as_str().into_client_request()?;
        let tcp = tokio::net::TcpStream::connect(addr)
            .await
            .map_err(|e| WsClientError::WebSocket(e.into()))?;
        let (ws, _response) =
            client_async_with_config(request, MaybeTlsStream::Plain(tcp), Some(ws_config()))
                .await
                .map_err(WsClientError::WebSocket)?;

        debug!("connected to relay at {url} via {addr}");

        Ok(Self::from_stream(ws, url))
    }

    fn from_stream(ws: WsStream, url: &str) -> Self {
        Self {
            ws,
            buffer: VecDeque::new(),
            buffered_bytes: 0,
            last_read: Instant::now(),
            pending_challenge: None,
            relay_url: url.to_string(),
        }
    }

    fn push_buffered(&mut self, msg: RelayMessage, bytes: usize) -> Result<(), WsClientError> {
        if self.buffer.len() >= MAX_BUFFERED_MESSAGES
            || self.buffered_bytes.saturating_add(bytes) > MAX_BUFFERED_BYTES
        {
            return Err(WsClientError::UnexpectedMessage(format!(
                "relay receive buffer exceeded limit ({} messages, {} bytes)",
                self.buffer.len(),
                self.buffered_bytes,
            )));
        }
        self.buffered_bytes = self.buffered_bytes.saturating_add(bytes);
        self.buffer.push_back((Instant::now(), msg, bytes));
        Ok(())
    }

    fn pop_buffered(&mut self) -> Option<(Instant, RelayMessage)> {
        self.buffer.pop_front().map(|(at, msg, bytes)| {
            self.buffered_bytes = self.buffered_bytes.saturating_sub(bytes);
            (at, msg)
        })
    }

    fn remove_buffered(&mut self, idx: usize) -> Option<(Instant, RelayMessage)> {
        self.buffer.remove(idx).map(|(at, msg, bytes)| {
            self.buffered_bytes = self.buffered_bytes.saturating_sub(bytes);
            (at, msg)
        })
    }

    /// Performs NIP-42 authentication using `keys` against the connected relay.
    ///
    /// Pass `auth_tag` to include a NIP-OA authorization tag in the AUTH event.
    pub async fn authenticate(
        &mut self,
        keys: &Keys,
        auth_tag: Option<&Tag>,
    ) -> Result<(), WsClientError> {
        let challenge = self
            .wait_for_auth_challenge(Duration::from_secs(AUTH_CHALLENGE_TIMEOUT_SECS))
            .await?;

        let auth_event = build_auth_event(&challenge, &self.relay_url, keys, auth_tag)?;
        let event_id = auth_event.id.to_hex();

        let frame = serde_json::to_string(&("AUTH", &auth_event))?;
        self.send_text(frame).await?;

        let ok = self
            .wait_for_ok(&event_id, Duration::from_secs(AUTH_OK_TIMEOUT_SECS))
            .await?;
        if !ok.accepted {
            return Err(WsClientError::AuthFailed(ok.message));
        }

        debug!("NIP-42 authentication successful");
        Ok(())
    }

    /// Sends a signed event to the relay and waits for the OK response.
    pub async fn send_event(&mut self, event: Event) -> Result<OkResponse, WsClientError> {
        let event_id = event.id.to_hex();
        let frame = serde_json::to_string(&("EVENT", &event))?;
        self.send_text(frame).await?;
        self.wait_for_ok(&event_id, Duration::from_secs(PUBLISH_OK_TIMEOUT_SECS))
            .await
    }

    /// Receives the next relay message, waiting up to `timeout_dur`.
    pub async fn next_event(
        &mut self,
        timeout_dur: Duration,
    ) -> Result<RelayMessage, WsClientError> {
        Ok(self.next_event_received(timeout_dur).await?.1)
    }

    /// [`Self::next_event`], with when the message was read off the socket.
    ///
    /// A message that arrived while another call, such as
    /// [`Self::send_event`], waited for something else is returned later,
    /// with the instant it arrived rather than the instant it is returned.
    pub async fn next_event_received(
        &mut self,
        timeout_dur: Duration,
    ) -> Result<(Instant, RelayMessage), WsClientError> {
        if let Some(entry) = self.pop_buffered() {
            return Ok(entry);
        }
        let msg = self.recv_one(timeout_dur).await?;
        Ok((Instant::now(), msg))
    }

    /// Returns the last socket read time, including control messages, or the
    /// connection time before the first read.
    pub fn last_read(&self) -> Instant {
        self.last_read
    }

    /// Closes the WebSocket connection gracefully.
    pub async fn disconnect(mut self) -> Result<(), WsClientError> {
        self.ws.close(None).await?;
        Ok(())
    }

    /// Sends a pre-serialized JSON string as a WebSocket text frame.
    pub async fn send_text(&mut self, text: String) -> Result<(), WsClientError> {
        // Even encrypted events can carry signed grants and private routing tags.
        debug!(frame_bytes = text.len(), "sending frame to relay");
        self.ws.send(Message::Text(text.into())).await?;
        Ok(())
    }

    /// Sends a raw JSON value as a WebSocket text frame.
    pub async fn send_raw(&mut self, value: &Value) -> Result<(), WsClientError> {
        let text = serde_json::to_string(value)?;
        self.send_text(text).await
    }

    async fn recv_one(&mut self, timeout_dur: Duration) -> Result<RelayMessage, WsClientError> {
        loop {
            let raw = timeout(timeout_dur, self.ws.next())
                .await
                .map_err(|_| WsClientError::Timeout)?
                .ok_or(WsClientError::ConnectionClosed)?
                .map_err(WsClientError::WebSocket)?;
            self.last_read = Instant::now();

            match raw {
                Message::Text(text) => {
                    let msg = parse_relay_message(&text)?;
                    if let RelayMessage::Auth { ref challenge } = msg {
                        self.pending_challenge = Some(challenge.clone());
                    }
                    return Ok(msg);
                }
                Message::Ping(data) => {
                    self.ws.send(Message::Pong(data)).await?;
                }
                Message::Close(_) => return Err(WsClientError::ConnectionClosed),
                _ => {}
            }
        }
    }

    async fn wait_for_auth_challenge(
        &mut self,
        timeout_dur: Duration,
    ) -> Result<String, WsClientError> {
        if let Some(challenge) = self.pending_challenge.take() {
            return Ok(challenge);
        }

        if let Some(idx) = self
            .buffer
            .iter()
            .position(|(_, m, _)| matches!(m, RelayMessage::Auth { .. }))
        {
            match self.remove_buffered(idx).unwrap().1 {
                RelayMessage::Auth { challenge } => return Ok(challenge),
                _ => unreachable!(),
            }
        }

        let deadline = tokio::time::Instant::now() + timeout_dur;

        loop {
            let remaining = deadline
                .checked_duration_since(tokio::time::Instant::now())
                .unwrap_or(Duration::ZERO);

            if remaining.is_zero() {
                return Err(WsClientError::NoAuthChallenge);
            }

            let raw = timeout(remaining, self.ws.next())
                .await
                .map_err(|_| WsClientError::NoAuthChallenge)?
                .ok_or(WsClientError::ConnectionClosed)?
                .map_err(WsClientError::WebSocket)?;
            self.last_read = Instant::now();

            match raw {
                Message::Text(text) => {
                    let frame_bytes = text.len();
                    let msg = parse_relay_message(&text)?;
                    match msg {
                        RelayMessage::Auth { challenge } => {
                            if challenge.len() > 1024 {
                                return Err(WsClientError::AuthFailed(
                                    "challenge exceeds 1024 bytes".into(),
                                ));
                            }
                            return Ok(challenge);
                        }
                        other => self.push_buffered(other, frame_bytes)?,
                    }
                }
                Message::Ping(data) => {
                    self.ws.send(Message::Pong(data)).await?;
                }
                Message::Close(_) => return Err(WsClientError::ConnectionClosed),
                _ => {}
            }
        }
    }

    async fn wait_for_ok(
        &mut self,
        event_id: &str,
        timeout_dur: Duration,
    ) -> Result<OkResponse, WsClientError> {
        let deadline = tokio::time::Instant::now() + timeout_dur;

        if let Some(idx) = self
            .buffer
            .iter()
            .position(|(_, m, _)| matches!(m, RelayMessage::Ok(ok) if ok.event_id == event_id))
        {
            match self.remove_buffered(idx).unwrap().1 {
                RelayMessage::Ok(ok) => return Ok(ok),
                _ => unreachable!(),
            }
        }

        loop {
            let remaining = deadline
                .checked_duration_since(tokio::time::Instant::now())
                .unwrap_or(Duration::ZERO);

            if remaining.is_zero() {
                return Err(WsClientError::Timeout);
            }

            let raw = timeout(remaining, self.ws.next())
                .await
                .map_err(|_| WsClientError::Timeout)?
                .ok_or(WsClientError::ConnectionClosed)?
                .map_err(WsClientError::WebSocket)?;
            self.last_read = Instant::now();

            match raw {
                Message::Text(text) => {
                    let frame_bytes = text.len();
                    let msg = parse_relay_message(&text)?;
                    match msg {
                        RelayMessage::Ok(ok) if ok.event_id == event_id => return Ok(ok),
                        RelayMessage::Auth { ref challenge } => {
                            self.pending_challenge = Some(challenge.clone());
                            self.push_buffered(msg, frame_bytes)?;
                        }
                        other => self.push_buffered(other, frame_bytes)?,
                    }
                }
                Message::Ping(data) => {
                    self.ws.send(Message::Pong(data)).await?;
                }
                Message::Close(_) => return Err(WsClientError::ConnectionClosed),
                _ => {}
            }
        }
    }
}

/// One-shot helper: connect, authenticate, send one event, disconnect.
///
/// Establishes a fresh WebSocket connection, completes NIP-42 authentication,
/// publishes `event`, waits for the relay's OK response, then closes the
/// connection. The entire operation is bounded by `timeout_secs`.
pub async fn publish_event(
    relay_url: &str,
    event: Event,
    keys: &Keys,
    auth_tag: Option<&Tag>,
    timeout_secs: u64,
) -> Result<OkResponse, WsClientError> {
    let result = tokio::time::timeout(Duration::from_secs(timeout_secs), async {
        let mut conn = NostrWsConnection::connect(relay_url).await?;
        conn.authenticate(keys, auth_tag).await?;
        let ok = conn.send_event(event).await?;
        let _ = conn.disconnect().await;
        Ok::<_, WsClientError>(ok)
    })
    .await
    .map_err(|_| WsClientError::Timeout)?;
    result
}

/// Submit one guarded gateway renewal using fresh owner authentication.
///
/// A legacy relay's NOTICE is terminal. The only write frame sent is
/// `GATEWAY_RENEW` and the connection is bounded by `timeout_secs`.
pub async fn publish_gateway_renewal(
    relay_url: &str,
    owner: &Keys,
    expected: nostr::EventId,
    event: &Event,
    timeout_secs: u64,
) -> Result<OkResponse, WsClientError> {
    tokio::time::timeout(Duration::from_secs(timeout_secs), async {
        let mut conn = NostrWsConnection::connect_authenticated(relay_url, owner, None).await?;
        let frame = serde_json::to_string(&("GATEWAY_RENEW", expected, event))?;
        conn.send_text(frame).await?;
        let event_id = event.id.to_hex();
        loop {
            match conn.next_event(Duration::from_secs(timeout_secs)).await? {
                RelayMessage::Ok(reply) if reply.event_id == event_id => return Ok(reply),
                RelayMessage::Notice { message } => {
                    return Err(WsClientError::EventRejected(message))
                }
                _ => {}
            }
        }
    })
    .await
    .map_err(|_| WsClientError::Timeout)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_challenge_timeout_meets_floor() {
        const { assert!(AUTH_CHALLENGE_TIMEOUT_SECS >= 20) };
    }

    #[test]
    fn auth_ok_timeout_meets_floor() {
        const { assert!(AUTH_OK_TIMEOUT_SECS >= 20) };
    }

    #[test]
    fn publish_ok_timeout_meets_floor() {
        const { assert!(PUBLISH_OK_TIMEOUT_SECS >= 30) };
    }

    // The handshake callback's `Result<Response, ErrorResponse>` is fixed by tungstenite.
    #[allow(clippy::result_large_err)]
    #[tokio::test]
    async fn connect_with_headers_sends_headers_on_upgrade() {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
        use tokio_tungstenite::tungstenite::http::HeaderValue;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut received = None;
            let _ws = tokio_tungstenite::accept_hdr_async(
                stream,
                |request: &Request, response: Response| {
                    received = request.headers().get("nostr-federated-identity").cloned();
                    Ok(response)
                },
            )
            .await
            .unwrap();
            received
        });

        let mut headers = HeaderMap::new();
        headers.insert(
            "Nostr-Federated-Identity",
            HeaderValue::from_static("Bearer header.payload.signature"),
        );
        let _conn = NostrWsConnection::connect_with_headers(&url, headers)
            .await
            .unwrap();

        assert_eq!(
            server.await.unwrap(),
            Some(HeaderValue::from_static("Bearer header.payload.signature"))
        );
    }

    #[tokio::test]
    async fn wait_for_auth_challenge_rejects_buffer_entry_overflow() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            for _ in 0..=MAX_BUFFERED_MESSAGES {
                if ws
                    .send(Message::Text(r#"["NOTICE","spam"]"#.into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });

        let mut conn = NostrWsConnection::connect(&url).await.unwrap();
        let err = conn
            .wait_for_auth_challenge(Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(
            matches!(err, WsClientError::UnexpectedMessage(ref m) if m.contains("buffer exceeded")),
            "expected buffer overflow error, got: {err:?}"
        );
        let _ = server.await;
    }

    #[tokio::test]
    async fn wait_for_auth_challenge_rejects_buffer_byte_overflow() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        // Each NOTICE payload is ~1 MiB (well below MAX_WS_FRAME_BYTES), so 17
        // frames exceed MAX_BUFFERED_BYTES (16 MiB) long before MAX_BUFFERED_MESSAGES.
        let big_notice = format!(r#"["NOTICE","{}"]"#, "x".repeat(1024 * 1024));
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            for _ in 0..20 {
                if ws
                    .send(Message::Text(big_notice.clone().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });

        let mut conn = NostrWsConnection::connect(&url).await.unwrap();
        let err = conn
            .wait_for_auth_challenge(Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(
            matches!(err, WsClientError::UnexpectedMessage(ref m) if m.contains("buffer exceeded")),
            "expected byte buffer overflow error, got: {err:?}"
        );
        let _ = server.await;
    }
}
