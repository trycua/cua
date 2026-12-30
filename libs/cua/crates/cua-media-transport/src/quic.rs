// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Direct QUIC media binding of rcdp wire v2 (MEDIA.md §2, §9, §12.6).
//!
//! - ALPN `rcdp/2`. The client pins the server's self-signed certificate by
//!   its SHA-256 (`QuicEndpoint.certificate_sha256` from `OpenMedia`).
//! - One client-opened bidirectional **reliable stream** carries messages
//!   framed as `u32` big-endian length + the message bytes. A message is
//!   exactly what a WebSocket frame would carry: a JSON control message
//!   (starts with `{`), or a binary audio packet (`RAU2`) too large for a
//!   datagram. The first client message must be
//!   `{"type":"ticket","payload":{"ticket":"…"}}`.
//! - **Datagrams** carry video as `RVD2` fragments of the length-prefixed
//!   video packet, and audio as whole `RAU2` packets. Audio is sent first
//!   and video yields datagram buffer space to it.
//! - Application close codes mirror the WebSocket close codes
//!   (`v2::close_code::quic_error`).

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cua_media_protocol::v2::{close_code::NORMAL, encode_client_text, ClientMessage};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

/// Largest reliable-stream message accepted (control headers are ≤ 1 MiB;
/// oversize audio packets are far smaller).
pub const MAX_STREAM_MESSAGE_BYTES: usize = 2 * 1024 * 1024;

/// Reliable-stream messages read ahead of the consumer. Past this the stream
/// is left unread, so QUIC flow control holds the sender back.
const MAX_READ_AHEAD_MESSAGES: usize = 16;

/// Name in the server's certificate. Clients check the pin, not the name.
const SERVER_NAME: &str = "cua-spacesd.local";

/// Write one length-delimited message.
pub async fn write_message<W: AsyncWrite + Unpin>(
    writer: &mut W,
    message: &[u8],
) -> std::io::Result<()> {
    if message.len() > MAX_STREAM_MESSAGE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "message too large",
        ));
    }
    writer.write_u32(message.len() as u32).await?;
    writer.write_all(message).await?;
    writer.flush().await
}

/// Read one length-delimited message; `Ok(None)` at a clean end of stream.
pub async fn read_message<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<Vec<u8>>> {
    let Some(length) = crate::read_length(reader).await? else {
        return Ok(None);
    };
    if length > MAX_STREAM_MESSAGE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "message too large",
        ));
    }
    let mut message = vec![0; length];
    reader.read_exact(&mut message).await?;
    Ok(Some(message))
}

/// Lowercase hex SHA-256 of a DER certificate.
pub fn certificate_sha256(der: &[u8]) -> String {
    Sha256::digest(der)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Parse a 64-character hex SHA-256 pin.
pub fn parse_sha256(value: &str) -> Option<[u8; 32]> {
    let value = value.trim();
    if value.len() != 64 {
        return None;
    }
    let mut output = [0u8; 32];
    for (index, byte) in output.iter_mut().enumerate() {
        *byte = u8::from_str_radix(value.get(index * 2..index * 2 + 2)?, 16).ok()?;
    }
    Some(output)
}

/// A self-signed server identity (in memory; a new one per process).
pub struct QuicIdentity {
    pub certificate_der: Vec<u8>,
    pub private_key_der: Vec<u8>,
}

impl QuicIdentity {
    pub fn generate() -> Result<Self, String> {
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec![SERVER_NAME.into()])
                .map_err(|error| error.to_string())?;
        Ok(Self {
            certificate_der: cert.der().to_vec(),
            private_key_der: signing_key.serialize_der(),
        })
    }

    pub fn certificate_sha256(&self) -> String {
        certificate_sha256(&self.certificate_der)
    }

    /// Server config: ALPN `rcdp/2`, datagrams on, one bidi stream.
    pub fn server_config(&self) -> Result<quinn::ServerConfig, String> {
        self.server_config_with_alpns(&[cua_media_protocol::v2::QUIC_ALPN])
    }

    /// [`Self::server_config`] offering several ALPN protocols (in
    /// preference order), for a listener that also serves the presence
    /// channel (`cua-presence/1`). The negotiated one is in the connection's
    /// handshake data.
    pub fn server_config_with_alpns(&self, alpns: &[&[u8]]) -> Result<quinn::ServerConfig, String> {
        let certificate = CertificateDer::from(self.certificate_der.clone());
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(self.private_key_der.clone());
        let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|error| error.to_string())?
        .with_no_client_auth()
        .with_single_cert(vec![certificate], key.into())
        .map_err(|error| error.to_string())?;
        tls.alpn_protocols = alpns.iter().map(|alpn| alpn.to_vec()).collect();
        let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls)
            .map_err(|error| error.to_string())?;
        let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
        let transport = Arc::get_mut(&mut config.transport).ok_or("shared transport config")?;
        transport
            .max_idle_timeout(Some(
                std::time::Duration::from_secs(60)
                    .try_into()
                    .expect("idle timeout"),
            ))
            .keep_alive_interval(Some(std::time::Duration::from_secs(5)))
            .datagram_receive_buffer_size(Some(4 * 1024 * 1024))
            .datagram_send_buffer_size(4 * 1024 * 1024)
            .max_concurrent_bidi_streams(1_u8.into())
            .max_concurrent_uni_streams(0_u8.into());
        Ok(config)
    }
}

/// Client config that accepts exactly the pinned certificate.
pub fn client_config(pin: [u8; 32]) -> Result<quinn::ClientConfig, String> {
    client_config_with_alpn(pin, cua_media_protocol::v2::QUIC_ALPN)
}

/// [`client_config`] for another ALPN on the same listener (for example
/// `cua_media_protocol::presence::PRESENCE_ALPN`).
pub fn client_config_with_alpn(pin: [u8; 32], alpn: &[u8]) -> Result<quinn::ClientConfig, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|error| error.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned { pin, provider }))
        .with_no_client_auth();
    tls.alpn_protocols = vec![alpn.to_vec()];
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls)
        .map_err(|error| error.to_string())?;
    let mut config = quinn::ClientConfig::new(Arc::new(crypto));
    let mut transport = quinn::TransportConfig::default();
    transport
        .datagram_receive_buffer_size(Some(4 * 1024 * 1024))
        .keep_alive_interval(Some(std::time::Duration::from_secs(5)))
        // The client opens the one stream there is. What a server sent on
        // streams of its own would be buffered, and never read.
        .max_concurrent_bidi_streams(0_u8.into())
        .max_concurrent_uni_streams(0_u8.into());
    config.transport_config(Arc::new(transport));
    Ok(config)
}

/// Head start each address of a host gets over the next one.
const ADDRESS_STAGGER: Duration = Duration::from_millis(250);

/// Connects to `host:port` at whichever of its addresses answers first. A
/// QUIC handshake with an address nobody listens on only times out, so the
/// addresses are tried side by side, not one after the other.
pub async fn connect_host(
    host: &str,
    port: u16,
    config: quinn::ClientConfig,
) -> Result<(quinn::Endpoint, quinn::Connection), String> {
    let addresses = tokio::net::lookup_host((host, port))
        .await
        .map_err(|error| format!("resolving {host}: {error}"))?;
    let mut attempts = tokio::task::JoinSet::new();
    for (index, address) in (0u32..).zip(addresses) {
        let config = config.clone();
        attempts.spawn(async move {
            tokio::time::sleep(ADDRESS_STAGGER * index).await;
            connect_address(address, config).await
        });
    }
    let mut failure = None;
    while let Some(attempt) = attempts.join_next().await {
        match attempt.unwrap_or_else(|error| Err(error.to_string())) {
            Ok(connected) => return Ok(connected),
            Err(error) => failure = failure.or(Some(error)),
        }
    }
    Err(failure.unwrap_or_else(|| "QUIC host resolved to no addresses".into()))
}

async fn connect_address(
    server: SocketAddr,
    config: quinn::ClientConfig,
) -> Result<(quinn::Endpoint, quinn::Connection), String> {
    let bind: SocketAddr = if server.is_ipv4() {
        (std::net::Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let endpoint = quinn::Endpoint::client(bind).map_err(|error| error.to_string())?;
    let connection = endpoint
        .connect_with(config, server, SERVER_NAME)
        .map_err(|error| error.to_string())?
        .await
        .map_err(|error| error.to_string())?;
    Ok((endpoint, connection))
}

/// One input from a [`MediaQuic`] connection, in the shape a WebSocket
/// carries it.
#[derive(Debug, PartialEq, Eq)]
pub enum QuicItem {
    /// A JSON control message.
    Text(String),
    /// A whole binary message: a reassembled length-prefixed video packet,
    /// or a `RAU2` audio packet.
    Binary(Vec<u8>),
    /// Video packets that lost fragments (the client should resync on a
    /// keyframe).
    Loss {
        incomplete_frames: u64,
        lost_keyframe: bool,
    },
    /// The connection ended, with the WebSocket close code its application
    /// close mirrors when it had one.
    Closed(Option<u16>),
}

/// A client attached to a direct QUIC media listener: the ticket is sent,
/// the reliable stream and datagrams are read as [`QuicItem`]s.
pub struct MediaQuic {
    _endpoint: quinn::Endpoint,
    connection: quinn::Connection,
    send: quinn::SendStream,
    reliable: tokio::sync::mpsc::Receiver<Option<Vec<u8>>>,
    reassembler: crate::VideoDatagramReassembler,
    pending: VecDeque<Vec<u8>>,
    /// The connection ended. Messages read before that are still delivered.
    datagrams_ended: bool,
}

impl MediaQuic {
    /// Connects to `host:port`, pinning the certificate to `pin` (the
    /// `QuicEndpoint.certificate_sha256` hex), and sends `ticket`, all
    /// within `timeout` (resolving the host through writing the ticket).
    pub async fn connect(
        host: &str,
        port: u16,
        pin: &str,
        ticket: &str,
        timeout: Duration,
    ) -> Result<Self, String> {
        tokio::time::timeout(timeout, Self::attach(host, port, pin, ticket))
            .await
            .map_err(|_| "QUIC connect timed out".to_string())?
    }

    async fn attach(host: &str, port: u16, pin: &str, ticket: &str) -> Result<Self, String> {
        let pin = parse_sha256(pin).ok_or("QuicEndpoint has no valid certificate_sha256")?;
        let (endpoint, connection) = connect_host(host, port, client_config(pin)?).await?;
        let (mut send, mut receive) = connection
            .open_bi()
            .await
            .map_err(|error| error.to_string())?;
        let ticket = encode_client_text(&ClientMessage::Ticket {
            ticket: ticket.to_owned(),
        });
        write_message(&mut send, ticket.as_bytes())
            .await
            .map_err(|error| error.to_string())?;
        let (sender, reliable) = tokio::sync::mpsc::channel(MAX_READ_AHEAD_MESSAGES);
        tokio::spawn(async move {
            loop {
                let message = read_message(&mut receive).await.ok().flatten();
                let end = message.is_none();
                if sender.send(message).await.is_err() || end {
                    return;
                }
            }
        });
        Ok(Self {
            _endpoint: endpoint,
            connection,
            send,
            reliable,
            reassembler: crate::VideoDatagramReassembler::default(),
            pending: VecDeque::new(),
            datagrams_ended: false,
        })
    }

    /// The next input. Cancel-safe: a dropped call loses nothing.
    pub async fn next(&mut self) -> Result<QuicItem, String> {
        if let Some(packet) = self.pending.pop_front() {
            return Ok(QuicItem::Binary(packet));
        }
        loop {
            let deadline = self.reassembler.deadline();
            let expired = async move {
                match deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                message = self.reliable.recv() => {
                    return match message.flatten() {
                        Some(bytes) if bytes.first() == Some(&b'{') => String::from_utf8(bytes)
                            .map(QuicItem::Text)
                            .map_err(|error| error.to_string()),
                        Some(bytes) => Ok(QuicItem::Binary(bytes)),
                        None => Ok(QuicItem::Closed(self.close_code())),
                    };
                }
                datagram = self.connection.read_datagram(), if !self.datagrams_ended => {
                    let Ok(datagram) = datagram else {
                        // The reader task ends with the connection, after the
                        // messages it already read.
                        self.datagrams_ended = true;
                        continue;
                    };
                    if crate::audio::is_audio_packet(&datagram) {
                        return Ok(QuicItem::Binary(datagram.to_vec()));
                    }
                    let update = self
                        .reassembler
                        .push(&datagram, Instant::now())
                        .map_err(|error| error.to_string())?;
                    if let Some(packet) = update.packet {
                        self.pending.push_back(packet);
                    }
                    if update.dropped_incomplete > 0 {
                        return Ok(QuicItem::Loss {
                            incomplete_frames: update.dropped_incomplete,
                            lost_keyframe: update.lost_keyframe,
                        });
                    }
                    if let Some(packet) = self.pending.pop_front() {
                        return Ok(QuicItem::Binary(packet));
                    }
                }
                () = expired, if !self.datagrams_ended => {
                    let update = self.reassembler.expire(Instant::now());
                    if update.dropped_incomplete > 0 {
                        return Ok(QuicItem::Loss {
                            incomplete_frames: update.dropped_incomplete,
                            lost_keyframe: update.lost_keyframe,
                        });
                    }
                }
            }
        }
    }

    /// Sends one client control message on the reliable stream.
    pub async fn send_text(&mut self, text: &str) -> std::io::Result<()> {
        write_message(&mut self.send, text.as_bytes()).await
    }

    /// The connection's current round-trip estimate.
    pub fn rtt(&self) -> Duration {
        self.connection.rtt()
    }

    /// Closes the connection.
    pub fn close(&self) {
        self.connection.close(0u32.into(), b"client closed");
    }

    fn close_code(&self) -> Option<u16> {
        match self.connection.close_reason() {
            Some(quinn::ConnectionError::ApplicationClosed(close)) => {
                if close.error_code.into_inner() == 0 {
                    return Some(NORMAL);
                }
                // 0x401 -> 4401: the hex digits read as decimal after "4".
                let digits = format!("{:x}", close.error_code.into_inner());
                digits
                    .parse::<u16>()
                    .ok()
                    .filter(|value| *value < 1000)
                    .map(|value| 4000 + value)
            }
            _ => None,
        }
    }
}

/// The reader task holds the receive stream, which keeps the connection (and
/// its keep-alives) running until something closes it.
impl Drop for MediaQuic {
    fn drop(&mut self) {
        self.close();
    }
}

#[derive(Debug)]
struct Pinned {
    pin: [u8; 32],
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if Sha256::digest(end_entity.as_ref()).as_slice() != self.pin {
            return Err(rustls::Error::General(
                "QUIC media certificate fingerprint mismatch".into(),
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

    #[tokio::test]
    async fn messages_round_trip_and_oversize_is_refused() {
        let (mut writer, mut reader) = tokio::io::duplex(64 * 1024);
        write_message(&mut writer, b"{\"type\":\"ping\"}")
            .await
            .unwrap();
        write_message(&mut writer, b"RAU2....").await.unwrap();
        drop(writer);
        assert_eq!(
            read_message(&mut reader).await.unwrap().unwrap(),
            b"{\"type\":\"ping\"}"
        );
        assert_eq!(
            read_message(&mut reader).await.unwrap().unwrap(),
            b"RAU2...."
        );
        assert!(read_message(&mut reader).await.unwrap().is_none());
        let mut sink = tokio::io::sink();
        assert!(
            write_message(&mut sink, &vec![0; MAX_STREAM_MESSAGE_BYTES + 1])
                .await
                .is_err()
        );
    }

    #[test]
    fn pins_parse_strictly() {
        let identity = QuicIdentity::generate().unwrap();
        let pin = identity.certificate_sha256();
        assert_eq!(parse_sha256(&pin).unwrap().len(), 32);
        assert!(parse_sha256("abc").is_none());
        assert!(parse_sha256(&"zz".repeat(32)).is_none());
    }

    #[tokio::test]
    async fn a_message_cut_inside_its_length_is_not_a_clean_end() {
        let mut cut: &[u8] = &[0, 0, 1];
        assert_eq!(
            read_message(&mut cut).await.unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
    }

    /// A loopback listener and one attached client.
    async fn attached() -> (quinn::Connection, quinn::SendStream, MediaQuic) {
        let identity = QuicIdentity::generate().unwrap();
        let endpoint = quinn::Endpoint::server(
            identity.server_config().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .unwrap();
        let port = endpoint.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let connection = endpoint.accept().await.unwrap().await.unwrap();
            let (send, mut receive) = connection.accept_bi().await.unwrap();
            read_message(&mut receive).await.unwrap().unwrap();
            (connection, send)
        });
        let client = MediaQuic::connect(
            "127.0.0.1",
            port,
            &identity.certificate_sha256(),
            "ticket",
            Duration::from_secs(10),
        )
        .await
        .unwrap();
        let (connection, send) = server.await.unwrap();
        (connection, send, client)
    }

    #[tokio::test]
    async fn a_server_cannot_open_streams_to_the_client() {
        let (connection, _send, _client) = attached().await;
        let opened = async {
            tokio::select! {
                stream = connection.open_uni() => drop(stream.unwrap()),
                stream = connection.open_bi() => drop(stream.unwrap()),
            }
        };
        tokio::time::timeout(Duration::from_millis(500), opened)
            .await
            .expect_err("the client would buffer what nobody reads");
    }

    #[tokio::test]
    async fn dropping_the_client_ends_the_connection() {
        let (connection, _send, client) = attached().await;
        drop(client);
        tokio::time::timeout(Duration::from_secs(5), connection.closed())
            .await
            .expect("a dropped client must not keep the connection alive");
    }

    #[tokio::test]
    async fn messages_sent_before_a_close_are_delivered() {
        const MESSAGES: usize = 12;
        let (connection, mut send, mut client) = attached().await;
        for index in 0..MESSAGES {
            write_message(&mut send, format!("{{\"n\":{index}}}").as_bytes())
                .await
                .unwrap();
        }
        // Let the client read them ahead, then close.
        tokio::time::sleep(Duration::from_millis(500)).await;
        connection.close(0x410_u32.into(), b"closed");
        tokio::time::sleep(Duration::from_millis(500)).await;
        for index in 0..MESSAGES {
            assert_eq!(
                client.next().await.unwrap(),
                QuicItem::Text(format!("{{\"n\":{index}}}"))
            );
        }
        assert_eq!(client.next().await.unwrap(), QuicItem::Closed(Some(4410)));
    }

    /// The last frame before the screen goes still: nothing follows it.
    #[tokio::test]
    async fn a_frame_cut_short_is_reported_without_another_datagram() {
        let (connection, _send, mut client) = attached().await;
        let fragments = crate::fragment_video_packet_v2(1, true, &[7; 3_000], 1_000).unwrap();
        connection
            .send_datagram(fragments[0].clone().into())
            .unwrap();
        let item = tokio::time::timeout(Duration::from_secs(5), client.next())
            .await
            .expect("the loss is reported on its own")
            .unwrap();
        assert_eq!(
            item,
            QuicItem::Loss {
                incomplete_frames: 1,
                lost_keyframe: true
            }
        );
    }

    #[tokio::test]
    async fn a_normal_close_reads_as_one() {
        use cua_media_protocol::v2::close_code::quic_error;
        let (connection, _send, mut client) = attached().await;
        connection.close(quic_error(NORMAL).into(), b"done");
        assert_eq!(client.next().await.unwrap(), QuicItem::Closed(Some(NORMAL)));
    }

    /// `localhost` has an IPv4 and an IPv6 address; the server has only the
    /// one that is not resolved first.
    #[tokio::test]
    async fn a_host_is_reached_at_any_of_its_addresses() {
        let addresses: Vec<_> = tokio::net::lookup_host(("localhost", 0))
            .await
            .unwrap()
            .collect();
        let identity = QuicIdentity::generate().unwrap();
        let endpoint = quinn::Endpoint::server(
            identity.server_config().unwrap(),
            *addresses.last().unwrap(),
        )
        .unwrap();
        let port = endpoint.local_addr().unwrap().port();
        let server = tokio::spawn(async move { endpoint.accept().await.unwrap().await.unwrap() });
        MediaQuic::connect(
            "localhost",
            port,
            &identity.certificate_sha256(),
            "ticket",
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn an_unread_reliable_stream_pushes_back_on_the_server() {
        const MESSAGES: usize = 100;
        let (_connection, mut send, mut client) = attached().await;
        let mut message = vec![b' '; 1024 * 1024];
        message[0] = b'{';
        let writer = tokio::spawn(async move {
            for _ in 0..MESSAGES {
                write_message(&mut send, &message).await.unwrap();
            }
            send
        });
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(
            !writer.is_finished(),
            "the client buffered 100 MiB nobody asked for"
        );
        for _ in 0..MESSAGES {
            let item = tokio::time::timeout(Duration::from_secs(10), client.next())
                .await
                .expect("reading resumes the stream")
                .unwrap();
            assert!(matches!(item, QuicItem::Text(text) if text.len() == 1024 * 1024));
        }
        writer.await.unwrap();
    }
}
