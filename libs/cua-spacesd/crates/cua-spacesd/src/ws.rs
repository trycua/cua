// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! WebSocket binding for the RCDP daemon.
//!
//! Control packets travel as WebSocket text messages carrying one JSON
//! `WireHeader`. Video packets travel as binary messages with the same
//! length-prefixed layout as the local transport: two network-order `u32`
//! lengths, the JSON header, then the payload. This matches the HTML client.

use std::error::Error;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cua_media_protocol::{ClientMessage, ServerErrorCode, ServerMessage, WireHeader};
use cua_spacesd_session::{Connection, OutboundPacket, ServerRuntime};
use futures_util::{SinkExt as _, StreamExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;

use crate::conn::{self, AUTH_DEADLINE};
use crate::presence::PresenceHub;

pub struct WsDaemon {
    pub runtime: Arc<ServerRuntime>,
    pub presence: Arc<PresenceHub>,
    /// Required authentication token. `None` (or an empty one) accepts any
    /// `authenticate`.
    pub token: Option<String>,
}

impl WsDaemon {
    /// The token clients must present. An empty one is no token.
    pub(crate) fn required_token(&self) -> Option<&str> {
        self.token.as_deref().filter(|token| !token.is_empty())
    }

    /// Whether `token` authenticates a client.
    pub(crate) fn accepts(&self, token: &str) -> bool {
        self.required_token().is_none_or(|required| {
            cua_spacesd_server::util::constant_time_eq(required.as_bytes(), token.as_bytes())
        })
    }
}

static NEXT_WS_CONNECTION: AtomicU64 = AtomicU64::new(1);

pub async fn serve_ws(
    address: SocketAddr,
    daemon: Arc<WsDaemon>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let listener = TcpListener::bind(address).await?;
    tracing::info!(%address, "RCDP WebSocket listener ready");
    serve_ws_listener(listener, daemon).await
}

/// Serves an already bound listener (see [`serve_ws`]).
pub async fn serve_ws_listener(
    listener: TcpListener,
    daemon: Arc<WsDaemon>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // A token-less loopback listener trusts local processes, not web pages:
    // refuse handshakes from other origins or host names.
    let guard_browsers =
        daemon.required_token().is_none() && listener.local_addr()?.ip().is_loopback();
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                conn::accept_failed("websocket", &error).await;
                continue;
            }
        };
        let daemon = daemon.clone();
        tokio::spawn(async move {
            let connection_id = NEXT_WS_CONNECTION.fetch_add(1, Ordering::Relaxed);
            if let Err(error) =
                serve_ws_connection(stream, connection_id, daemon.clone(), guard_browsers).await
            {
                tracing::debug!(%peer, %error, "RCDP WebSocket connection ended");
            }
            daemon.presence.unregister(connection_id);
        });
    }
}

fn control_message(message: &ServerMessage) -> Result<Message, serde_json::Error> {
    Ok(Message::Text(serde_json::to_string(&WireHeader::Server(
        message.clone(),
    ))?))
}

fn encode_packet(packet: OutboundPacket) -> Result<Message, serde_json::Error> {
    match packet {
        OutboundPacket::Control(message) => control_message(&message),
        OutboundPacket::Video {
            descriptor,
            payload,
        } => {
            let header = serde_json::to_vec(&WireHeader::Video(descriptor))?;
            let mut frame = Vec::with_capacity(8 + header.len() + payload.len());
            frame.extend_from_slice(&(header.len() as u32).to_be_bytes());
            frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            frame.extend_from_slice(&header);
            frame.extend_from_slice(&payload);
            Ok(Message::Binary(frame))
        }
        OutboundPacket::AppIcon {
            descriptor,
            payload,
        } => {
            let header = serde_json::to_vec(&WireHeader::AppIcon(descriptor))?;
            let mut frame = Vec::with_capacity(8 + header.len() + payload.len());
            frame.extend_from_slice(&(header.len() as u32).to_be_bytes());
            frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            frame.extend_from_slice(&header);
            frame.extend_from_slice(&payload);
            Ok(Message::Binary(frame))
        }
        OutboundPacket::ClipboardFiles { message, payload } => {
            let header = serde_json::to_vec(&WireHeader::Server(message))?;
            let mut frame = Vec::with_capacity(8 + header.len() + payload.len());
            frame.extend_from_slice(&(header.len() as u32).to_be_bytes());
            frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            frame.extend_from_slice(&header);
            frame.extend_from_slice(&payload);
            Ok(Message::Binary(frame))
        }
    }
}

use tokio_tungstenite::tungstenite::handshake::server::{
    ErrorResponse, Request as HandshakeRequest, Response as HandshakeResponse,
};

/// Refuses a browser handshake from another origin or host name when
/// `guard_browsers` (a token-less loopback listener).
#[allow(clippy::result_large_err)]
fn handshake_check(
    guard_browsers: bool,
    request: &HandshakeRequest,
    response: HandshakeResponse,
) -> Result<HandshakeResponse, ErrorResponse> {
    if guard_browsers {
        if let Some(reason) =
            cua_spacesd_server::browser_guard::refusal(request.headers(), request.uri())
        {
            let mut refused = ErrorResponse::new(Some(reason.to_owned()));
            *refused.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::FORBIDDEN;
            return Err(refused);
        }
    }
    Ok(response)
}

type WsStream = tokio_tungstenite::WebSocketStream<TcpStream>;
type WsSink = futures_util::stream::SplitSink<WsStream, Message>;
type WsSource = futures_util::stream::SplitStream<WsStream>;

async fn send(sink: &mut WsSink, message: Message) -> Result<(), Box<dyn Error + Send + Sync>> {
    conn::send_within(message.len(), sink.send(message)).await
}

async fn send_error(
    sink: &mut WsSink,
    code: ServerErrorCode,
    message: impl Into<String>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let message = message.into();
    send(
        sink,
        control_message(&ServerMessage::Error { code, message })?,
    )
    .await
}

/// Upgrades `stream` and waits for its token when one is required. `None`
/// means the peer left or was refused.
#[allow(clippy::result_large_err)] // tungstenite's handshake callback type
async fn open_ws_connection(
    stream: TcpStream,
    daemon: &WsDaemon,
    guard_browsers: bool,
) -> Result<Option<(WsSink, WsSource)>, Box<dyn Error + Send + Sync>> {
    let check = move |request: &HandshakeRequest, response: HandshakeResponse| {
        handshake_check(guard_browsers, request, response)
    };
    let websocket = tokio_tungstenite::accept_hdr_async(stream, check).await?;
    let (mut sink, mut source) = websocket.split();
    // WebSocket clients use the same authentication phase machine whether a
    // deployment requires a token or trusts its loopback boundary. Complete
    // that phase eagerly for the latter so clients do not have to guess which
    // handshake the server selected.
    while daemon.required_token().is_some() {
        let Some(incoming) = source.next().await else {
            return Ok(None);
        };
        let text = match incoming? {
            Message::Text(text) => text,
            Message::Binary(_) => return Err("authenticate before binary messages".into()),
            Message::Ping(payload) => {
                send(&mut sink, Message::Pong(payload)).await?;
                continue;
            }
            Message::Close(_) => return Ok(None),
            _ => continue,
        };
        let refusal = match serde_json::from_str(&text) {
            Ok(WireHeader::Client(ClientMessage::Authenticate { token })) => {
                if daemon.accepts(&token) {
                    break;
                }
                "invalid authentication token"
            }
            _ => "authenticate before other messages",
        };
        send_error(&mut sink, ServerErrorCode::HelloRequired, refusal).await?;
        return Ok(None);
    }
    send(&mut sink, control_message(&ServerMessage::Authenticated)?).await?;
    Ok(Some((sink, source)))
}

async fn serve_ws_connection(
    stream: TcpStream,
    connection_id: u64,
    daemon: Arc<WsDaemon>,
    guard_browsers: bool,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let opening = open_ws_connection(stream, &daemon, guard_browsers);
    let Some((mut sink, mut source)) = tokio::time::timeout(AUTH_DEADLINE, opening)
        .await
        .map_err(|_| "the client did not authenticate in time")??
    else {
        return Ok(());
    };
    // Only an authenticated client hears about windows, users and cursors.
    let mut presence_rx = daemon.presence.register(connection_id);
    let mut connection: Connection = daemon.runtime.connect();
    let outbound_ready = connection.outbound_ready();
    let mut deadline_tick = tokio::time::interval(Duration::from_millis(50));
    deadline_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            incoming = source.next() => {
                let Some(incoming) = incoming else {
                    return Ok(());
                };
                let message = incoming?;
                match message {
                    Message::Text(text) => {
                        let header: WireHeader = match serde_json::from_str(&text) {
                            Ok(header) => header,
                            Err(error) => {
                                send_error(
                                    &mut sink,
                                    ServerErrorCode::UnsupportedMessage,
                                    format!("invalid wire header: {error}"),
                                ).await?;
                                continue;
                            }
                        };
                        let WireHeader::Client(client_message) = header else {
                            send_error(
                                &mut sink,
                                ServerErrorCode::UnsupportedMessage,
                                "clients must send client-direction packets",
                            ).await?;
                            continue;
                        };
                        if let ClientMessage::Authenticate { token } = &client_message {
                            if !daemon.accepts(token) {
                                send_error(
                                    &mut sink,
                                    ServerErrorCode::HelloRequired,
                                    "invalid authentication token",
                                ).await?;
                                return Ok(());
                            }
                            send(&mut sink, control_message(&ServerMessage::Authenticated)?).await?;
                            continue;
                        }
                        if let Some(responses) = daemon.presence.handle(connection_id, &client_message) {
                            for response in responses {
                                send(&mut sink, control_message(&response)?).await?;
                            }
                            continue;
                        }
                        for packet in connection.handle(client_message).await {
                            send(&mut sink, encode_packet(packet)?).await?;
                        }
                    }
                    Message::Binary(packet) => {
                        let (header, payload) = match cua_media_transport::decode_packet(&packet) {
                            Ok(packet) => packet,
                            Err(error) => {
                                send_error(
                                    &mut sink,
                                    ServerErrorCode::UnsupportedMessage,
                                    format!("invalid binary packet: {error}"),
                                ).await?;
                                continue;
                            }
                        };
                        let WireHeader::Client(client_message) = header else {
                            return Err("client binary packet had the wrong direction".into());
                        };
                        if matches!(client_message, ClientMessage::Authenticate { .. }) {
                            return Err("authentication must be a control message".into());
                        }
                        if daemon.presence.handle(connection_id, &client_message).is_some() {
                            return Err("presence messages cannot carry binary payloads".into());
                        }
                        for packet in connection.handle_packet(client_message, payload).await {
                            send(&mut sink, encode_packet(packet)?).await?;
                        }
                    }
                    Message::Ping(payload) => send(&mut sink, Message::Pong(payload)).await?,
                    Message::Close(_) => return Ok(()),
                    _ => {}
                }
            }
            presence_message = presence_rx.recv() => {
                let Some(message) = presence_message else {
                    return Err("the client fell too far behind".into());
                };
                send(&mut sink, control_message(&message)?).await?;
            }
            _ = outbound_ready.notified() => {
                for packet in connection.drain_outbound() {
                    send(&mut sink, encode_packet(packet)?).await?;
                }
            }
            _ = deadline_tick.tick() => {
                for packet in connection.drain_outbound() {
                    send(&mut sink, encode_packet(packet)?).await?;
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::result_large_err)]
mod guard_tests {
    use super::*;

    fn request(origin: Option<&str>) -> HandshakeRequest {
        let mut b = HandshakeRequest::builder()
            .uri("/")
            .header("host", "127.0.0.1:3211");
        if let Some(origin) = origin {
            b = b.header("origin", origin);
        }
        b.body(()).unwrap()
    }

    #[test]
    fn tokenless_loopback_handshakes_refuse_foreign_origins() {
        let ok =
            |guard, origin| handshake_check(guard, &request(origin), HandshakeResponse::default());
        assert!(ok(true, None).is_ok());
        assert!(ok(true, Some("http://localhost:8080")).is_ok());
        let refused = ok(true, Some("https://evil.example")).unwrap_err();
        assert_eq!(refused.status(), 403);
        // Token-protected or non-loopback listeners (for example behind a
        // gateway) are not guarded here.
        assert!(ok(false, Some("https://evil.example")).is_ok());
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::test_support;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

    type Client = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    async fn start(daemon: &Arc<WsDaemon>) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let daemon = daemon.clone();
        tokio::spawn(async move {
            let _ = serve_ws_listener(listener, daemon).await;
        });
        address
    }

    async fn connect(address: SocketAddr) -> Client {
        let (client, _) = tokio_tungstenite::connect_async(format!("ws://{address}"))
            .await
            .unwrap();
        client
    }

    async fn next(client: &mut Client) -> Option<ServerMessage> {
        let message = tokio::time::timeout(Duration::from_secs(2), client.next())
            .await
            .ok()??;
        let Message::Text(text) = message.ok()? else {
            return None;
        };
        let WireHeader::Server(message) = serde_json::from_str(&text).unwrap() else {
            panic!("expected a server message");
        };
        Some(message)
    }

    async fn authenticate(client: &mut Client, token: &str) {
        let message = WireHeader::Client(ClientMessage::Authenticate {
            token: token.into(),
        });
        let text = serde_json::to_string(&message).unwrap();
        client.send(Message::Text(text)).await.unwrap();
    }

    /// Window titles and cursors go to authenticated clients only.
    #[tokio::test]
    async fn a_client_hears_nothing_until_it_authenticates() {
        let daemon = test_support::daemon(Some("right"));
        let address = start(&daemon).await;
        let mut client = connect(address).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let windows = || ServerMessage::Windows {
            windows: Vec::new(),
        };
        daemon.presence.broadcast_all(windows());
        authenticate(&mut client, "right").await;
        assert_eq!(next(&mut client).await, Some(ServerMessage::Authenticated));
        tokio::time::sleep(Duration::from_millis(100)).await;
        daemon.presence.broadcast_all(windows());
        assert_eq!(next(&mut client).await, Some(windows()));

        let mut client = connect(address).await;
        authenticate(&mut client, "wrong").await;
        assert!(matches!(
            next(&mut client).await,
            Some(ServerMessage::Error { .. })
        ));
        assert_eq!(next(&mut client).await, None);
    }

    /// An empty token protects nothing, so web pages are kept out as they are
    /// without one.
    #[tokio::test]
    async fn an_empty_token_does_not_let_web_pages_in() {
        let address = start(&test_support::daemon(Some(""))).await;
        let mut request = format!("ws://{address}").into_client_request().unwrap();
        request
            .headers_mut()
            .insert("origin", "https://evil.example".parse().unwrap());
        assert!(tokio_tungstenite::connect_async(request).await.is_err());
        let mut client = connect(address).await;
        assert_eq!(next(&mut client).await, Some(ServerMessage::Authenticated));
    }

    /// Neither a peer that never upgrades nor one that never authenticates
    /// may hold its connection.
    #[tokio::test]
    async fn silent_peers_are_disconnected() {
        use tokio::io::AsyncReadExt as _;
        let address = start(&test_support::daemon(Some("right"))).await;
        let mut raw = TcpStream::connect(address).await.unwrap();
        let mut client = connect(address).await;
        let ended = async {
            let mut byte = [0];
            assert!(matches!(raw.read(&mut byte).await, Ok(0) | Err(_)));
            assert!(!matches!(client.next().await, Some(Ok(_))));
        };
        tokio::time::timeout(Duration::from_secs(15), ended)
            .await
            .expect("silent peers are still connected");
    }

    #[tokio::test]
    async fn the_listener_outlives_running_out_of_descriptors() {
        if !test_support::in_own_process(
            "ws::tests::the_listener_outlives_running_out_of_descriptors",
        ) {
            return;
        }
        let address = start(&test_support::daemon(None)).await;
        drop(connect(address).await);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut taken = test_support::take_all_descriptors();
        taken.pop();
        let refused = TcpStream::connect(address).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(taken);
        drop(refused);
        let mut client = connect(address).await;
        assert_eq!(next(&mut client).await, Some(ServerMessage::Authenticated));
    }
}
