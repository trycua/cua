// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Native-client transport selection.
//!
//! WebSocket remains the compatibility path. QUIC carries lossless protocol
//! packets on one ordered bidirectional stream and reassembles replaceable
//! video from authenticated, unordered datagrams.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cua_media_protocol::{ClientMessage, WireHeader};
use cua_media_transport::{
    decode_packet, encode_packet, read_packet, write_packet, VideoDatagramReassembler,
};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt as _, StreamExt as _};
use quinn::crypto::rustls::QuicClientConfig;
use quinn::{ClientConfig, Endpoint, SendStream, TransportConfig};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncRead;
use tokio::net::TcpStream;
use tokio::sync::mpsc::{channel, Receiver};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use super::ClientResult;

const QUIC_DATAGRAM_BUFFER_BYTES: usize = 8 * 1024 * 1024;
const QUIC_IDLE_TIMEOUT: Duration = Duration::from_secs(6);
/// Reliable packets read ahead of the session loop. Past this the stream is
/// left unread, so QUIC flow control holds the sender back.
const MAX_READ_AHEAD_PACKETS: usize = 4;
/// Longest a small message may wait for the peer to read.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// Slowest link a payload is still given time for.
const MIN_SEND_BYTES_PER_SEC: u64 = 64 * 1024;

type NativeWebSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type WebSocketSink = SplitSink<NativeWebSocket, Message>;
type WebSocketSource = SplitStream<NativeWebSocket>;

pub(super) enum TransportEvent {
    Packet(WireHeader, Vec<u8>),
    VideoLoss {
        incomplete_frames: u64,
        lost_keyframe: bool,
    },
    Ping(Vec<u8>),
    Closed,
}

enum ClientSink {
    WebSocket(WebSocketSink),
    Quic(SendStream),
    /// The v2 link owns both directions (see `source`).
    V2,
}

enum ClientSource {
    WebSocket(WebSocketSource),
    Quic(Box<QuicSource>),
    V2(Box<crate::v2::V2Link>),
}

struct QuicSource {
    _endpoint: Endpoint,
    connection: quinn::Connection,
    reliable: Receiver<ReliableEvent>,
    reassembler: VideoDatagramReassembler,
    pending: VecDeque<TransportEvent>,
    /// The connection ended. Packets read before that are still delivered.
    datagrams_ended: bool,
}

/// The reader task holds the receive stream, which keeps the connection (and
/// its keep-alives) running until something closes it.
impl Drop for QuicSource {
    fn drop(&mut self) {
        self.connection.close(0_u32.into(), b"client closed");
    }
}

enum ReliableEvent {
    Packet(WireHeader, Vec<u8>),
    Closed,
    Error(String),
}

pub(super) struct ClientTransport {
    sink: ClientSink,
    source: ClientSource,
}

impl ClientTransport {
    pub(super) async fn connect(
        url: &str,
        certificate_sha256: Option<&str>,
        token: Option<&str>,
    ) -> ClientResult<Self> {
        if url.starts_with("http://") || url.starts_with("https://") {
            // rcdp wire v2: gRPC OpenMedia + ticketed /media or direct QUIC.
            let output: Box<dyn crate::v2::AudioOutput> =
                Box::new(crate::v2::speaker::Speaker::default());
            let link = crate::v2::V2Link::connect(url, token, Some(output))
                .await
                .map_err(|error| -> Box<dyn std::error::Error> { error })?;
            return Ok(Self {
                sink: ClientSink::V2,
                source: ClientSource::V2(Box::new(link)),
            });
        }
        if url.starts_with("quic://") {
            Self::connect_quic(url, certificate_sha256).await
        } else {
            let config = Some(crate::v2::ws_config());
            let (socket, _) =
                tokio_tungstenite::connect_async_with_config(url, config, false).await?;
            let (sink, source) = socket.split();
            Ok(Self {
                sink: ClientSink::WebSocket(sink),
                source: ClientSource::WebSocket(source),
            })
        }
    }

    async fn connect_quic(url: &str, certificate_sha256: Option<&str>) -> ClientResult<Self> {
        let expected = parse_sha256(
            certificate_sha256.ok_or("QUIC requires --quic-cert-sha256 or bundled pin")?,
        )?;
        let parsed = url::Url::parse(url)?;
        if parsed.scheme() != "quic" || parsed.path() != "" && parsed.path() != "/" {
            return Err("QUIC URL must be quic://HOST:PORT".into());
        }
        let host = crate::v2::resolver_host(&parsed).ok_or("QUIC URL has no host")?;
        let port = parsed.port().ok_or("QUIC URL has no port")?;
        // Named, not the process default: a build with two providers has none.
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let rustls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(PinnedCertificate::new(expected))
            .with_no_client_auth();
        let mut config = ClientConfig::new(Arc::new(QuicClientConfig::try_from(rustls)?));
        let mut transport = TransportConfig::default();
        transport
            .max_idle_timeout(Some(QUIC_IDLE_TIMEOUT.try_into()?))
            .keep_alive_interval(Some(Duration::from_secs(2)))
            .datagram_receive_buffer_size(Some(QUIC_DATAGRAM_BUFFER_BYTES))
            .datagram_send_buffer_size(0)
            .max_concurrent_bidi_streams(1_u8.into())
            .max_concurrent_uni_streams(0_u8.into());
        config.transport_config(Arc::new(transport));
        let (endpoint, connection) =
            cua_media_transport::quic::connect_host(&host, port, config).await?;
        let (send, reliable) = connection.open_bi().await?;
        Ok(Self {
            sink: ClientSink::Quic(send),
            source: ClientSource::Quic(Box::new(QuicSource {
                _endpoint: endpoint,
                connection,
                reliable: spawn_reliable_reader(reliable),
                reassembler: VideoDatagramReassembler::default(),
                pending: VecDeque::new(),
                datagrams_ended: false,
            })),
        })
    }

    pub(super) async fn send(&mut self, message: ClientMessage) -> ClientResult<()> {
        if let ClientSource::V2(link) = &mut self.source {
            return link
                .send(message)
                .await
                .map_err(|error| -> Box<dyn std::error::Error> { error });
        }
        let header = WireHeader::Client(message);
        match &mut self.sink {
            ClientSink::WebSocket(sink) => {
                let text = Message::Text(serde_json::to_string(&header)?);
                bounded_send(0, sink.send(text)).await?;
            }
            ClientSink::Quic(send) => bounded_send(0, write_packet(send, &header, &[])).await?,
            ClientSink::V2 => {}
        }
        Ok(())
    }

    pub(super) async fn send_payload(
        &mut self,
        message: ClientMessage,
        payload: &[u8],
    ) -> ClientResult<()> {
        let header = WireHeader::Client(message);
        match &mut self.sink {
            ClientSink::WebSocket(sink) => {
                let packet = Message::Binary(encode_packet(&header, payload)?);
                bounded_send(payload.len(), sink.send(packet)).await?;
            }
            ClientSink::Quic(send) => {
                bounded_send(payload.len(), write_packet(send, &header, payload)).await?;
            }
            // Payload messages (file clipboard) are not offered on v2.
            ClientSink::V2 => {}
        }
        Ok(())
    }

    pub(super) async fn send_pong(&mut self, payload: Vec<u8>) -> ClientResult<()> {
        if let ClientSink::WebSocket(sink) = &mut self.sink {
            bounded_send(0, sink.send(Message::Pong(payload))).await?;
        }
        Ok(())
    }

    pub(super) fn transport_rtt(&self) -> Option<Duration> {
        match &self.source {
            ClientSource::WebSocket(_) => None,
            ClientSource::Quic(source) => Some(source.connection.rtt()),
            ClientSource::V2(link) => link.rtt(),
        }
    }

    pub(super) async fn next(&mut self) -> ClientResult<TransportEvent> {
        match &mut self.source {
            ClientSource::V2(link) => {
                let event = link
                    .next()
                    .await
                    .map_err(|error| -> Box<dyn std::error::Error> { error })?;
                Ok(match event {
                    crate::v2::V2Event::Server(message) => {
                        TransportEvent::Packet(WireHeader::Server(message), Vec::new())
                    }
                    crate::v2::V2Event::Packet(header, payload) => {
                        TransportEvent::Packet(header, payload)
                    }
                    crate::v2::V2Event::VideoLoss {
                        incomplete_frames,
                        lost_keyframe,
                    } => TransportEvent::VideoLoss {
                        incomplete_frames,
                        lost_keyframe,
                    },
                    crate::v2::V2Event::Closed(code) => {
                        tracing::info!(close_code = ?code, "media socket closed");
                        TransportEvent::Closed
                    }
                })
            }
            ClientSource::WebSocket(source) => loop {
                let Some(message) = source.next().await else {
                    return Ok(TransportEvent::Closed);
                };
                match message? {
                    Message::Text(text) => {
                        return Ok(TransportEvent::Packet(
                            serde_json::from_str(&text)?,
                            Vec::new(),
                        ));
                    }
                    Message::Binary(packet) => {
                        let (header, payload) = decode_packet(&packet)?;
                        return Ok(TransportEvent::Packet(header, payload));
                    }
                    Message::Ping(payload) => return Ok(TransportEvent::Ping(payload)),
                    Message::Close(_) => return Ok(TransportEvent::Closed),
                    Message::Pong(_) | Message::Frame(_) => {}
                }
            },
            ClientSource::Quic(source) => {
                if let Some(event) = source.pending.pop_front() {
                    return Ok(event);
                }
                loop {
                    tokio::select! {
                        packet = source.reliable.recv() => {
                            return match packet {
                                Some(ReliableEvent::Packet(header, payload)) => {
                                    Ok(TransportEvent::Packet(header, payload))
                                }
                                Some(ReliableEvent::Closed) | None => Ok(TransportEvent::Closed),
                                Some(ReliableEvent::Error(error)) => Err(error.into()),
                            };
                        }
                        datagram = source.connection.read_datagram(), if !source.datagrams_ended => {
                            let Ok(datagram) = datagram else {
                                // The reader task ends with the connection,
                                // after the packets it already read.
                                source.datagrams_ended = true;
                                continue;
                            };
                            let update = source.reassembler.push(&datagram, Instant::now())?;
                            if let Some(packet) = update.packet {
                                let (header, payload) = decode_packet(&packet)?;
                                source.pending.push_back(TransportEvent::Packet(header, payload));
                            }
                            if update.dropped_incomplete > 0 {
                                return Ok(TransportEvent::VideoLoss {
                                    incomplete_frames: update.dropped_incomplete,
                                    lost_keyframe: update.lost_keyframe,
                                });
                            }
                            if let Some(event) = source.pending.pop_front() {
                                return Ok(event);
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Ends a send the peer never reads. The session loop awaits its sends, so an
/// unbounded one would also stop the stall watchdog and the reconnect.
async fn bounded_send<E>(
    payload_len: usize,
    send: impl Future<Output = Result<(), E>>,
) -> ClientResult<()>
where
    E: std::error::Error + 'static,
{
    let transfer = Duration::from_secs(payload_len as u64 / MIN_SEND_BYTES_PER_SEC);
    tokio::time::timeout(SEND_TIMEOUT + transfer, send)
        .await
        .map_err(|_| "the server stopped reading")??;
    Ok(())
}

fn spawn_reliable_reader<R>(mut reliable: R) -> Receiver<ReliableEvent>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let (sender, receiver) = channel(MAX_READ_AHEAD_PACKETS);
    tokio::spawn(async move {
        loop {
            let event = match read_packet(&mut reliable).await {
                Ok(Some((header, payload))) => ReliableEvent::Packet(header, payload),
                Ok(None) => ReliableEvent::Closed,
                Err(error) => ReliableEvent::Error(error.to_string()),
            };
            let terminal = matches!(event, ReliableEvent::Closed | ReliableEvent::Error(_));
            if sender.send(event).await.is_err() || terminal {
                break;
            }
        }
    });
    receiver
}

fn parse_sha256(value: &str) -> ClientResult<[u8; 32]> {
    let value = value.trim();
    if value.len() != 64 {
        return Err("QUIC certificate SHA-256 must contain 64 hexadecimal characters".into());
    }
    let mut output = [0_u8; 32];
    for (index, pair) in value.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let pair = std::str::from_utf8(pair)?;
        output[index] = u8::from_str_radix(pair, 16)
            .map_err(|_| "QUIC certificate SHA-256 contains non-hexadecimal characters")?;
    }
    Ok(output)
}

#[derive(Debug)]
struct PinnedCertificate {
    expected_sha256: [u8; 32],
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl PinnedCertificate {
    fn new(expected_sha256: [u8; 32]) -> Arc<Self> {
        Arc::new(Self {
            expected_sha256,
            provider: Arc::new(rustls::crypto::ring::default_provider()),
        })
    }
}

impl rustls::client::danger::ServerCertVerifier for PinnedCertificate {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let actual = Sha256::digest(end_entity.as_ref());
        if actual.as_slice() != self.expected_sha256 {
            return Err(rustls::Error::General(
                "RCDP QUIC certificate fingerprint mismatch".into(),
            ));
        }
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            certificate,
            signature,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            certificate,
            signature,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_media_protocol::{
        CodecEpoch, FrameSequence, GeometryEpoch, ServerMessage, VideoCodec, VideoFrameDescriptor,
        WindowSessionId,
    };
    use cua_media_transport::encode_packet;
    use tokio::io::AsyncWriteExt as _;

    #[test]
    fn certificate_pin_parser_is_strict() {
        let pin = "0123456789abcdef".repeat(4);
        assert_eq!(parse_sha256(&pin).unwrap()[0], 0x01);
        assert!(parse_sha256("01").is_err());
        assert!(parse_sha256(&"z".repeat(64)).is_err());
    }

    #[tokio::test]
    async fn reliable_reader_keeps_framing_when_consumer_wait_is_cancelled() {
        let (mut writer, reader) = tokio::io::duplex(1024);
        let mut receiver = spawn_reliable_reader(reader);
        let packet = encode_packet(&WireHeader::Server(ServerMessage::Authenticated), &[]).unwrap();
        let split = packet.len() / 2;
        writer.write_all(&packet[..split]).await.unwrap();

        tokio::select! {
            biased;
            _ = tokio::task::yield_now() => {}
            _ = receiver.recv() => panic!("partial packet must not be emitted"),
        }

        writer.write_all(&packet[split..]).await.unwrap();
        let Some(ReliableEvent::Packet(header, payload)) = receiver.recv().await else {
            panic!("complete reliable packet was not emitted");
        };
        assert_eq!(header, WireHeader::Server(ServerMessage::Authenticated));
        assert!(payload.is_empty());
    }

    #[tokio::test]
    async fn reliable_reader_stops_reading_when_the_consumer_falls_behind() {
        const PACKETS: usize = 64;
        let (mut writer, reader) = tokio::io::duplex(1024);
        let mut receiver = spawn_reliable_reader(reader);
        let packet = encode_packet(&WireHeader::Server(ServerMessage::Authenticated), &[]).unwrap();
        let writer = tokio::spawn(async move {
            for _ in 0..PACKETS {
                writer.write_all(&packet).await.unwrap();
            }
            writer
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!writer.is_finished(), "unread packets were buffered");
        for _ in 0..PACKETS {
            assert!(matches!(
                receiver.recv().await,
                Some(ReliableEvent::Packet(..))
            ));
        }
        writer.await.unwrap();
    }

    async fn quic_client(bind: &str) -> (quinn::Connection, ClientTransport) {
        let identity = cua_media_transport::quic::QuicIdentity::generate().unwrap();
        let endpoint = Endpoint::server(
            identity.server_config_with_alpns(&[]).unwrap(),
            bind.parse().unwrap(),
        )
        .unwrap();
        let url = format!("quic://{}", endpoint.local_addr().unwrap());
        let server = tokio::spawn(async move { endpoint.accept().await.unwrap().await.unwrap() });
        let client = ClientTransport::connect(&url, Some(&identity.certificate_sha256()), None)
            .await
            .unwrap();
        (server.await.unwrap(), client)
    }

    #[tokio::test]
    async fn dropping_a_quic_transport_ends_its_connection() {
        let (connection, client) = quic_client("127.0.0.1:0").await;
        drop(client);
        tokio::time::timeout(Duration::from_secs(5), connection.closed())
            .await
            .expect("a dropped transport must not keep the connection alive");
    }

    #[tokio::test]
    async fn packets_sent_before_a_close_are_delivered() {
        const PACKETS: usize = MAX_READ_AHEAD_PACKETS;
        let (connection, mut client) = quic_client("127.0.0.1:0").await;
        client
            .send(ClientMessage::ListWindows {
                on_screen_only: true,
            })
            .await
            .unwrap();
        let (mut send, _receive) = connection.accept_bi().await.unwrap();
        for _ in 0..PACKETS {
            write_packet(
                &mut send,
                &WireHeader::Server(ServerMessage::Authenticated),
                &[],
            )
            .await
            .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        connection.close(0_u32.into(), b"closed");
        tokio::time::sleep(Duration::from_millis(500)).await;
        for _ in 0..PACKETS {
            assert!(matches!(
                client.next().await,
                Ok(TransportEvent::Packet(
                    WireHeader::Server(ServerMessage::Authenticated),
                    _
                ))
            ));
        }
        assert!(matches!(
            client.next().await,
            Ok(TransportEvent::Closed) | Err(_)
        ));
    }

    /// `localhost` has an IPv4 and an IPv6 address; the server has only the
    /// one that is not resolved first.
    #[tokio::test]
    async fn a_quic_host_is_reached_at_any_of_its_addresses() {
        let addresses: Vec<_> = tokio::net::lookup_host(("localhost", 0))
            .await
            .unwrap()
            .collect();
        let identity = cua_media_transport::quic::QuicIdentity::generate().unwrap();
        let endpoint = Endpoint::server(
            identity.server_config_with_alpns(&[]).unwrap(),
            *addresses.last().unwrap(),
        )
        .unwrap();
        let url = format!("quic://localhost:{}", endpoint.local_addr().unwrap().port());
        let server = tokio::spawn(async move { endpoint.accept().await.unwrap().await.unwrap() });
        tokio::time::timeout(
            Duration::from_secs(4),
            ClientTransport::connect(&url, Some(&identity.certificate_sha256()), None),
        )
        .await
        .expect("the other address answers")
        .unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn quic_urls_accept_ipv6_hosts() {
        quic_client("[::1]:0").await;
    }

    #[tokio::test]
    async fn a_websocket_packet_over_16_mib_arrives() {
        const PAYLOAD: usize = 2560 * 2048 * 4;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let header = WireHeader::Video(VideoFrameDescriptor {
                session_id: WindowSessionId("large".into()),
                sequence: FrameSequence(1),
                geometry_epoch: GeometryEpoch(1),
                codec_epoch: CodecEpoch(1),
                width_px: 2560,
                height_px: 2048,
                capture_timestamp_us: 1,
                encode_duration_us: None,
                codec: VideoCodec::Bgra,
                keyframe: true,
            });
            let packet = encode_packet(&header, &vec![7; PAYLOAD]).unwrap();
            // Fails when the client refuses it; the client's side is checked.
            let _ = socket.send(Message::Binary(packet)).await;
            let _ = socket.next().await;
        });
        let mut client = ClientTransport::connect(&url, None, None).await.unwrap();
        let event = tokio::time::timeout(Duration::from_secs(30), client.next())
            .await
            .unwrap();
        match event {
            Ok(TransportEvent::Packet(_, payload)) => assert_eq!(payload.len(), PAYLOAD),
            Ok(_) => panic!("not the packet"),
            Err(error) => panic!("{error}"),
        }
        drop(client);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn sending_to_a_peer_that_stopped_reading_fails() {
        let mut transport = super::super::tests::silent_websocket().await;
        tokio::time::pause();
        let payload = vec![0; 32 * 1024 * 1024];
        tokio::time::timeout(
            Duration::from_secs(3600),
            transport.send_payload(
                ClientMessage::SetClipboardFiles {
                    files: Vec::new(),
                    byte_len: payload.len() as u64,
                },
                &payload,
            ),
        )
        .await
        .expect("a stalled send must end")
        .unwrap_err();
    }
}
