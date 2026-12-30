// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! QUIC binding with reliable control streams and replaceable video datagrams.

use std::error::Error;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use cua_media_protocol::{ClientMessage, ServerErrorCode, ServerMessage, WireHeader};
use cua_media_transport::{encode_packet, fragment_video_packet, write_packet, MAX_PAYLOAD_BYTES};
use cua_spacesd_session::{Connection, OutboundPacket};
use quinn::{Connection as QuicConnection, Endpoint, RecvStream, SendStream, ServerConfig};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use sha2::{Digest as _, Sha256};

use crate::conn::{self, PacketEvent, PacketReader, AUTH_DEADLINE};
use crate::ws::WsDaemon;

const QUIC_DATAGRAM_BUFFER_BYTES: usize = 8 * 1024 * 1024;
// Clipboard polling and keepalives provide traffic even when the remote
// window is visually idle. Retire a genuinely unreachable connection quickly
// so its input and geometry leases cannot block an automatic client reconnect.
const QUIC_IDLE_TIMEOUT: Duration = Duration::from_secs(6);

static NEXT_QUIC_CONNECTION: AtomicU64 = AtomicU64::new(1);

/// How long a closing connection waits for the client to take the last
/// messages, such as why it was refused.
const QUIC_LINGER: Duration = Duration::from_secs(2);

// No `Debug`: it holds the private key.
#[derive(Clone)]
pub struct QuicIdentity {
    certificate_der: Vec<u8>,
    private_key_der: Vec<u8>,
}

impl QuicIdentity {
    pub fn load_or_generate(directory: &Path) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let certificate_path = directory.join("certificate.der");
        let private_key_path = directory.join("private-key.der");
        match (certificate_path.is_file(), private_key_path.is_file()) {
            (true, true) => Ok(Self {
                certificate_der: std::fs::read(certificate_path)?,
                private_key_der: std::fs::read(private_key_path)?,
            }),
            (false, false) => {
                std::fs::create_dir_all(directory)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))?;
                }
                let rcgen::CertifiedKey { cert, signing_key } =
                    rcgen::generate_simple_self_signed(vec!["cua-spacesd.local".into()])?;
                let certificate_der = cert.der().to_vec();
                let private_key_der = signing_key.serialize_der();
                std::fs::write(&certificate_path, &certificate_der)?;
                crate::write_private_file(&private_key_path, &private_key_der)?;
                Ok(Self {
                    certificate_der,
                    private_key_der,
                })
            }
            _ => Err(format!(
                "QUIC identity at {} is incomplete; preserve or remove both identity files",
                directory.display()
            )
            .into()),
        }
    }

    pub fn certificate_sha256(&self) -> String {
        Sha256::digest(&self.certificate_der)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn server_config(&self) -> Result<ServerConfig, Box<dyn Error + Send + Sync>> {
        let certificate = CertificateDer::from(self.certificate_der.clone());
        let private_key = PrivatePkcs8KeyDer::from(self.private_key_der.clone());
        let mut config = ServerConfig::with_single_cert(vec![certificate], private_key.into())?;
        let transport = Arc::get_mut(&mut config.transport)
            .ok_or("new QUIC server transport config is unexpectedly shared")?;
        transport
            .max_idle_timeout(Some(QUIC_IDLE_TIMEOUT.try_into()?))
            .keep_alive_interval(Some(Duration::from_secs(2)))
            .datagram_receive_buffer_size(Some(QUIC_DATAGRAM_BUFFER_BYTES))
            .datagram_send_buffer_size(QUIC_DATAGRAM_BUFFER_BYTES)
            .max_concurrent_bidi_streams(1_u8.into())
            .max_concurrent_uni_streams(0_u8.into());
        Ok(config)
    }
}

pub async fn serve_quic(
    address: SocketAddr,
    daemon: Arc<WsDaemon>,
    identity_directory: PathBuf,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if !address.ip().is_loopback() && daemon.required_token().is_none() {
        return Err("a non-loopback QUIC listener requires an authentication token".into());
    }
    let identity = QuicIdentity::load_or_generate(&identity_directory)?;
    let fingerprint = identity.certificate_sha256();
    let endpoint = Endpoint::server(identity.server_config()?, address)?;
    tracing::info!(%address, certificate_sha256 = %fingerprint, "RCDP QUIC listener ready");
    eprintln!("cua-spacesd QUIC certificate SHA-256 {fingerprint}");
    while let Some(incoming) = endpoint.accept().await {
        let daemon = daemon.clone();
        tokio::spawn(async move {
            let result = async {
                let opening = async {
                    let quic = incoming.await?;
                    let streams = quic.accept_bi().await?;
                    Result::<_, quinn::ConnectionError>::Ok((quic, streams))
                };
                let opened_by = tokio::time::Instant::now() + AUTH_DEADLINE;
                let (quic, (mut send, receive)) = tokio::time::timeout_at(opened_by, opening)
                    .await
                    .map_err(|_| "the client did not open its stream in time")??;
                let peer = quic.remote_address();
                let served =
                    serve_quic_connection(&quic, &mut send, receive, opened_by, daemon).await;
                // Dropping the handles closes nothing by itself while a
                // peer keeps the connection alive, so end it here.
                if send.finish().is_ok() {
                    let _ = tokio::time::timeout(QUIC_LINGER, send.stopped()).await;
                }
                quic.close(0_u8.into(), b"");
                served?;
                Result::<_, Box<dyn Error + Send + Sync>>::Ok(peer)
            }
            .await;
            match result {
                Ok(peer) => tracing::debug!(%peer, "RCDP QUIC connection ended"),
                Err(error) => tracing::debug!(%error, "RCDP QUIC connection ended"),
            }
        });
    }
    Ok(())
}

async fn write_control(
    send: &mut SendStream,
    message: ServerMessage,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    write_reliable(send, &WireHeader::Server(message), &[]).await
}

async fn write_reliable(
    send: &mut SendStream,
    header: &WireHeader,
    payload: &[u8],
) -> Result<(), Box<dyn Error + Send + Sync>> {
    conn::send_within(payload.len(), write_packet(send, header, payload)).await
}

/// Waits for the client's token when one is required. `false` means the peer
/// left or was refused.
async fn authenticate(
    send: &mut SendStream,
    reliable: &mut PacketReader,
    daemon: &WsDaemon,
) -> Result<bool, Box<dyn Error + Send + Sync>> {
    if daemon.required_token().is_some() {
        let refusal = match reliable.recv().await {
            PacketEvent::Packet(WireHeader::Client(ClientMessage::Authenticate { token }), _) => {
                (!daemon.accepts(&token)).then_some("invalid authentication token")
            }
            PacketEvent::Packet(..) => Some("authenticate before other messages"),
            PacketEvent::Closed => return Ok(false),
            PacketEvent::Error(error) => return Err(error.into()),
        };
        if let Some(message) = refusal {
            let code = ServerErrorCode::HelloRequired;
            let message = message.into();
            write_control(send, ServerMessage::Error { code, message }).await?;
            return Ok(false);
        }
    }
    write_control(send, ServerMessage::Authenticated).await?;
    Ok(true)
}

async fn serve_quic_connection(
    quic: &QuicConnection,
    send: &mut SendStream,
    receive: RecvStream,
    authenticated_by: tokio::time::Instant,
    daemon: Arc<WsDaemon>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut reliable = PacketReader::spawn(receive);
    let authenticated =
        tokio::time::timeout_at(authenticated_by, authenticate(send, &mut reliable, &daemon))
            .await
            .map_err(|_| "the client did not authenticate in time")??;
    if !authenticated {
        return Ok(());
    }

    // Only an authenticated client hears about windows, users and cursors.
    let connection_id = NEXT_QUIC_CONNECTION.fetch_add(1, Ordering::Relaxed);
    let mut presence_rx = daemon.presence.register(connection_id);
    let mut session: Connection = daemon.runtime.connect();
    let outbound_ready = session.outbound_ready();
    let mut deadline_tick = tokio::time::interval(Duration::from_millis(50));
    deadline_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut video_packet_id = 0_u64;

    // Capture every `?` from the transport loop so presence is always
    // unregistered before the connection task returns.
    let result: Result<(), Box<dyn Error + Send + Sync>> = async {
        loop {
            tokio::select! {
            biased;
            incoming = reliable.recv() => {
                let (header, payload) = match incoming {
                    PacketEvent::Packet(header, payload) => (header, payload),
                    PacketEvent::Closed => break Ok(()),
                    PacketEvent::Error(error) => break Err(error.into()),
                };
                let WireHeader::Client(message) = header else {
                    break Err("client sent a non-client packet".into());
                };
                if let ClientMessage::Authenticate { token } = &message {
                    if !daemon.accepts(token) {
                        write_control(send, ServerMessage::Error {
                            code: ServerErrorCode::HelloRequired,
                            message: "invalid authentication token".into(),
                        }).await?;
                        break Ok(());
                    }
                    write_control(send, ServerMessage::Authenticated).await?;
                    continue;
                }
                if let Some(responses) = daemon.presence.handle(connection_id, &message) {
                    for response in responses {
                        write_control(send, response).await?;
                    }
                    continue;
                }
                write_outbound(
                    quic,
                    send,
                    session.handle_packet(message, payload).await,
                    &mut video_packet_id,
                ).await?;
            }
            presence_message = presence_rx.recv() => {
                let Some(message) = presence_message else {
                    break Err("the client fell too far behind".into());
                };
                write_control(send, message).await?;
            }
            _ = outbound_ready.notified() => {
                write_outbound(quic, send, session.drain_outbound(), &mut video_packet_id).await?;
            }
            _ = deadline_tick.tick() => {
                write_outbound(quic, send, session.drain_outbound(), &mut video_packet_id).await?;
            }
            }
        }
    }
    .await;
    daemon.presence.unregister(connection_id);
    result
}

async fn write_outbound(
    quic: &QuicConnection,
    send: &mut SendStream,
    packets: Vec<OutboundPacket>,
    video_packet_id: &mut u64,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    for packet in packets {
        match packet {
            OutboundPacket::Control(message) => {
                write_control(send, message).await?;
            }
            OutboundPacket::AppIcon {
                descriptor,
                payload,
            } => {
                write_reliable(send, &WireHeader::AppIcon(descriptor), &payload).await?;
            }
            OutboundPacket::ClipboardFiles { message, payload } => {
                write_reliable(send, &WireHeader::Server(message), &payload).await?;
            }
            OutboundPacket::Video {
                descriptor,
                payload,
            } => {
                let Some(max_datagram_size) = quic.max_datagram_size() else {
                    return Err("peer did not enable QUIC datagrams".into());
                };
                *video_packet_id = video_packet_id.saturating_add(1);
                let keyframe = descriptor.keyframe;
                let packet = encode_packet(&WireHeader::Video(descriptor), &payload)?;
                if packet.len() > MAX_PAYLOAD_BYTES + 1024 * 1024 + 8 {
                    return Err("encoded QUIC video packet exceeds the transport limit".into());
                }
                let fragments =
                    fragment_video_packet(*video_packet_id, keyframe, &packet, max_datagram_size)?;
                for fragment in fragments {
                    // `send_datagram` is deliberately non-waiting: Quinn may
                    // evict older queued datagrams so current video never
                    // waits behind obsolete media.
                    quic.send_datagram(Bytes::from(fragment))?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_quic_identity_is_stable_and_pinned() {
        let directory =
            std::env::temp_dir().join(format!("cua-env-quic-identity-{}", uuid::Uuid::new_v4()));
        let first = QuicIdentity::load_or_generate(&directory).unwrap();
        let second = QuicIdentity::load_or_generate(&directory).unwrap();
        assert_eq!(first.certificate_sha256(), second.certificate_sha256());
        assert_eq!(first.certificate_sha256().len(), 64);
        std::fs::remove_dir_all(directory).unwrap();
    }

    /// The key is never written through a link someone left in its place.
    #[cfg(unix)]
    #[test]
    fn the_private_key_is_written_for_this_user_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir().unwrap();
        let elsewhere = directory.path().join("elsewhere");
        let identity = directory.path().join("identity");
        std::fs::create_dir(&identity).unwrap();
        let key = identity.join("private-key.der");
        std::os::unix::fs::symlink(&elsewhere, &key).unwrap();
        QuicIdentity::load_or_generate(&identity).unwrap();
        assert!(!elsewhere.exists());
        let mode = std::fs::symlink_metadata(&key)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[cfg(unix)]
    struct Client {
        _endpoint: Endpoint,
        quic: QuicConnection,
        send: SendStream,
        receive: RecvStream,
    }

    #[cfg(unix)]
    impl Client {
        async fn authenticate(&mut self, token: &str) {
            let message = WireHeader::Client(ClientMessage::Authenticate {
                token: token.into(),
            });
            write_packet(&mut self.send, &message, &[]).await.unwrap();
        }

        async fn next(&mut self) -> Option<ServerMessage> {
            let read = cua_media_transport::read_packet(&mut self.receive);
            match tokio::time::timeout(Duration::from_secs(5), read).await {
                Ok(Ok(Some((WireHeader::Server(message), _)))) => Some(message),
                _ => None,
            }
        }
    }

    #[cfg(unix)]
    async fn start(daemon: &Arc<WsDaemon>, directory: &Path) -> (SocketAddr, Vec<u8>) {
        let identity = QuicIdentity::load_or_generate(directory).unwrap();
        let free = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let address = free.local_addr().unwrap();
        drop(free);
        let (daemon, directory) = (daemon.clone(), directory.to_owned());
        tokio::spawn(async move {
            let _ = serve_quic(address, daemon, directory).await;
        });
        (address, identity.certificate_der)
    }

    #[cfg(unix)]
    async fn connect((address, certificate): &(SocketAddr, Vec<u8>)) -> Client {
        let mut endpoint = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(certificate.clone().into()).unwrap();
        let config = quinn::ClientConfig::with_root_certificates(Arc::new(roots)).unwrap();
        endpoint.set_default_client_config(config);
        let connecting = endpoint.connect(*address, "cua-spacesd.local").unwrap();
        let quic = tokio::time::timeout(Duration::from_secs(5), connecting)
            .await
            .unwrap()
            .unwrap();
        let (send, receive) = quic.open_bi().await.unwrap();
        Client {
            _endpoint: endpoint,
            quic,
            send,
            receive,
        }
    }

    /// Window titles and cursors go to authenticated clients only.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_client_hears_nothing_until_it_authenticates() {
        let directory = tempfile::tempdir().unwrap();
        let daemon = crate::test_support::daemon(Some("right"));
        let server = start(&daemon, directory.path()).await;
        let windows = || ServerMessage::Windows {
            windows: Vec::new(),
        };
        let mut client = connect(&server).await;
        // Half a request: the server knows the stream, not the client.
        client.send.write_all(&[0]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        daemon.presence.broadcast_all(windows());
        let early = client.receive.read_chunk(1024, true);
        assert!(tokio::time::timeout(Duration::from_millis(500), early)
            .await
            .is_err());

        let mut client = connect(&server).await;
        client.authenticate("right").await;
        assert_eq!(client.next().await, Some(ServerMessage::Authenticated));
        tokio::time::sleep(Duration::from_millis(100)).await;
        daemon.presence.broadcast_all(windows());
        assert_eq!(client.next().await, Some(windows()));
    }

    /// A refused client reads why, then its connection ends, even though it
    /// keeps its side open.
    #[cfg(unix)]
    #[tokio::test]
    async fn refused_and_silent_clients_are_disconnected() {
        let directory = tempfile::tempdir().unwrap();
        let daemon = crate::test_support::daemon(Some("right"));
        let server = start(&daemon, directory.path()).await;
        let mut refused = connect(&server).await;
        refused.authenticate("wrong").await;
        assert!(matches!(
            refused.next().await,
            Some(ServerMessage::Error { .. })
        ));
        tokio::time::timeout(Duration::from_secs(5), refused.quic.closed())
            .await
            .expect("a refused client is still connected");

        // Never opens its stream.
        let silent = connect(&server).await;
        tokio::time::timeout(Duration::from_secs(15), silent.quic.closed())
            .await
            .expect("a silent client is still connected");
    }
}
