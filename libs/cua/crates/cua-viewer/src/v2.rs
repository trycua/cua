// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! rcdp wire v2 client link (MEDIA.md): gRPC `StreamService.OpenMedia`
//! mints a ticket, the media socket (WebSocket `/media` or direct QUIC)
//! attaches with it, and the server speaks first.
//!
//! The native UI loop was written against the v1 socket handshake
//! (`authenticate` → `hello` → `list_windows` → `open_session`). [`V2Link`]
//! keeps that loop unchanged: it answers the v1 handshake messages locally
//! or over gRPC and translates the session traffic both ways. Audio never
//! reaches the UI loop; RAU2 packets are decoded with `cua-media-codec` and
//! played through an [`AudioOutput`].
//!
//! Targets: a window handle from `ListTargets`, or `display:<id>` for a
//! whole display (the display is listed as a pseudo-window).

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::time::{Duration, Instant};

use cua_media_protocol::v2::{self, decode_server_text, encode_client_text};
use cua_media_protocol::{
    ClientMessage, Hello, ServerErrorCode, ServerMessage, SessionOpened, SurfaceGeometry,
    TargetEpoch, TargetHandle, VideoCodec, WindowDescriptor, WindowGeometryControl, WireHeader,
};
use cua_media_transport::audio::{track_restarted, MAX_AUDIO_TRACKS};
use cua_media_transport::quic::{MediaQuic, QuicItem};
use cua_proto::env::v1 as pb;
use futures_util::{SinkExt as _, StreamExt as _};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;

/// The largest media packet: payload, header and their two lengths.
const MAX_PACKET_BYTES: usize =
    cua_media_transport::MAX_PAYLOAD_BYTES + cua_media_transport::MAX_HEADER_BYTES + 8;
/// Media packets kept while waiting for `session_opened` / `audio_config`.
const MAX_EARLY_MEDIA: usize = 256;
/// ... and their bytes: room for the largest frame.
const MAX_EARLY_MEDIA_BYTES: usize = MAX_PACKET_BYTES;
/// ... and those of audio: over a second of uncompressed stereo.
const MAX_EARLY_AUDIO_BYTES: usize = 1024 * 1024;

/// Longest a gRPC call may take to answer.
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest a control message may wait for the server to read.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest each step of an orderly close may take.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

pub type V2Result<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Window handles with this prefix name a display (`display:<id>`).
pub const DISPLAY_PREFIX: &str = "display:";

/// Events the UI loop consumes (v1-shaped).
#[derive(Debug)]
pub enum V2Event {
    Server(ServerMessage),
    Packet(WireHeader, Vec<u8>),
    VideoLoss {
        incomplete_frames: u64,
        lost_keyframe: bool,
    },
    /// The media socket closed (with the v2 close code when known).
    Closed(Option<u16>),
}

/// Where decoded audio goes.
pub trait AudioOutput: Send {
    /// Interleaved samples at `sample_rate`/`channels`.
    fn write(&mut self, samples: &[i16], sample_rate: u32, channels: u16);
}

/// The URL's host in the form a resolver accepts: IPv6 without brackets.
pub fn resolver_host(url: &url::Url) -> Option<String> {
    Some(match url.host()? {
        url::Host::Ipv6(address) => address.to_string(),
        host => host.to_string(),
    })
}

/// Connection options parsed from a `http(s)://host:port[/?quic=1&audio=0]` URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V2Options {
    pub server: String,
    pub host: String,
    pub secure: bool,
    pub prefer_quic: bool,
    pub audio: bool,
}

impl V2Options {
    pub fn parse(url: &str) -> V2Result<Self> {
        let parsed = url::Url::parse(url)?;
        let secure = match parsed.scheme() {
            "http" => false,
            "https" => true,
            _ => return Err("v2 server URL must be http:// or https://".into()),
        };
        let host = resolver_host(&parsed).ok_or("server URL has no host")?;
        let port = parsed
            .port_or_known_default()
            .ok_or("server URL has no port")?;
        let flag = |name: &str, default: bool| {
            parsed
                .query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| matches!(value.as_ref(), "1" | "true" | "yes"))
                .unwrap_or(default)
        };
        let host_port = if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        Ok(Self {
            server: format!("{}://{host_port}", parsed.scheme()),
            host,
            secure,
            prefer_quic: flag("quic", false),
            audio: flag("audio", true),
        })
    }
}

#[derive(Clone)]
struct Bearer(Option<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>);

impl tonic::service::Interceptor for Bearer {
    fn call(
        &mut self,
        mut request: tonic::Request<()>,
    ) -> Result<tonic::Request<()>, tonic::Status> {
        if let Some(value) = &self.0 {
            request
                .metadata_mut()
                .insert("authorization", value.clone());
        }
        Ok(request)
    }
}

type Grpc = pb::stream_service_client::StreamServiceClient<
    tonic::service::interceptor::InterceptedService<tonic::transport::Channel, Bearer>,
>;

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

enum Media {
    Ws(Box<Socket>),
    Quic(Box<MediaQuic>),
}

/// Raw media-plane input before translation.
enum Raw {
    Text(String),
    Binary(Vec<u8>),
    Loss {
        incomplete_frames: u64,
        lost_keyframe: bool,
    },
    Closed(Option<u16>),
}

/// Packets kept for later, up to [`MAX_EARLY_MEDIA`] and a number of bytes.
/// Whoever sends them picks both.
struct Held<T> {
    items: VecDeque<(T, usize)>,
    bytes: usize,
    max_bytes: usize,
}

impl<T> Held<T> {
    const fn new(max_bytes: usize) -> Self {
        Self {
            items: VecDeque::new(),
            bytes: 0,
            max_bytes,
        }
    }

    /// Keeps `item`, or returns false when there is no room for it.
    fn push(&mut self, item: T, bytes: usize) -> bool {
        if self.items.len() >= MAX_EARLY_MEDIA || bytes > self.max_bytes - self.bytes {
            return false;
        }
        self.bytes += bytes;
        self.items.push_back((item, bytes));
        true
    }

    fn pop(&mut self) -> Option<T> {
        let (item, bytes) = self.items.pop_front()?;
        self.bytes -= bytes;
        Some(item)
    }
}

pub struct V2Link {
    options: V2Options,
    grpc: Grpc,
    media: Option<Media>,
    media_session_id: Option<String>,
    pending: VecDeque<V2Event>,
    /// Media that raced ahead of `session_opened` (QUIC datagrams are not
    /// ordered with the stream); replayed after it.
    early: Held<Raw>,
    audio: AudioPlayer,
    /// Kept so an `OpenSession` for a display maps back to its id.
    displays: HashMap<String, String>,
}

impl V2Link {
    pub async fn connect(
        url: &str,
        token: Option<&str>,
        output: Option<Box<dyn AudioOutput>>,
    ) -> V2Result<Self> {
        let options = V2Options::parse(url)?;
        let mut endpoint = tonic::transport::Endpoint::from_shared(options.server.clone())?
            .connect_timeout(Duration::from_secs(10));
        if options.secure {
            endpoint = endpoint
                .tls_config(tonic::transport::ClientTlsConfig::new().with_webpki_roots())?;
        }
        let channel = endpoint.connect().await?;
        let bearer = token
            .map(|token| format!("Bearer {token}").parse())
            .transpose()
            .map_err(|_| "token is not valid header text")?;
        let grpc = pb::stream_service_client::StreamServiceClient::with_interceptor(
            channel,
            Bearer(bearer),
        )
        .max_decoding_message_size(64 * 1024 * 1024);
        Ok(Self {
            options,
            grpc,
            media: None,
            media_session_id: None,
            pending: VecDeque::new(),
            early: Held::new(MAX_EARLY_MEDIA_BYTES),
            audio: AudioPlayer::new(output),
            displays: HashMap::new(),
        })
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn audio_stats(&self) -> AudioStats {
        self.audio.stats
    }

    pub fn rtt(&self) -> Option<Duration> {
        match &self.media {
            Some(Media::Quic(quic)) => Some(quic.rtt()),
            _ => None,
        }
    }

    /// v1 client message in; v2 traffic or a synthesized reply out.
    pub async fn send(&mut self, message: ClientMessage) -> V2Result<()> {
        match message {
            ClientMessage::Authenticate { .. } => self
                .pending
                .push_back(V2Event::Server(ServerMessage::Authenticated)),
            ClientMessage::Hello(hello) => {
                self.pending
                    .push_back(V2Event::Server(ServerMessage::Hello(Hello {
                        protocol_name: hello.protocol_name,
                        capabilities: Vec::new(),
                        ..Hello::default()
                    })))
            }
            ClientMessage::ListWindows { on_screen_only } => {
                let windows = self.list_targets(on_screen_only).await?;
                self.pending
                    .push_back(V2Event::Server(ServerMessage::Windows { windows }));
            }
            ClientMessage::OpenSession(open) => {
                let opened = self.open(&open).await?;
                self.pending
                    .push_back(V2Event::Server(ServerMessage::SessionOpened(opened)));
            }
            ClientMessage::CloseSession { .. } => self.close().await,
            ClientMessage::Action(action) => {
                self.send_v2(&v2::ClientMessage::Action(action)).await?
            }
            ClientMessage::InteractiveInput(batch) => {
                self.send_v2(&v2::ClientMessage::InteractiveInput(batch))
                    .await?
            }
            ClientMessage::RequestKeyframe { session_id } => {
                self.send_v2(&v2::ClientMessage::RequestKeyframe { session_id })
                    .await?
            }
            ClientMessage::SetStreamPreferences(preferences) => {
                self.send_v2(&v2::ClientMessage::SetStreamPreferences(preferences))
                    .await?
            }
            ClientMessage::SetWindowGeometry(request) => {
                self.send_v2(&v2::ClientMessage::SetWindowGeometry(request))
                    .await?
            }
            ClientMessage::GetStats { session_id } => {
                self.send_v2(&v2::ClientMessage::GetStats { session_id })
                    .await?
            }
            // Clipboard and the other v1-only messages are never advertised on v2.
            other => {
                tracing::debug!(target: "cua_spacesd_client::v2", message = ?std::mem::discriminant(&other), "v1 message has no v2 equivalent")
            }
        }
        Ok(())
    }

    pub async fn next(&mut self) -> V2Result<V2Event> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Ok(event);
            }
            let raw = match self.early.pop() {
                Some(raw) => raw,
                None => self.next_raw().await?,
            };
            if let Some(event) = self.translate(raw) {
                return Ok(event);
            }
        }
    }

    async fn list_targets(&mut self, on_screen_only: bool) -> V2Result<Vec<WindowDescriptor>> {
        let response = rpc(self.grpc.list_targets(pb::ListTargetsRequest {
            include_windows: true,
            window_filter: None,
        }))
        .await?;
        let mut windows = Vec::new();
        for target in response.targets {
            match target.target {
                Some(pb::stream_target::Target::Display(display)) => {
                    let handle = format!("{DISPLAY_PREFIX}{}", display.id);
                    self.displays.insert(handle.clone(), display.id.clone());
                    let size = display.native_size.unwrap_or_default();
                    windows.push(WindowDescriptor {
                        window: TargetHandle(handle),
                        target_epoch: TargetEpoch(1),
                        app_name: "Display".into(),
                        title: if display.name.is_empty() {
                            display.id.clone()
                        } else {
                            display.name.clone()
                        },
                        geometry: SurfaceGeometry {
                            width_px: size.width,
                            height_px: size.height,
                            scale_factor: if display.scale_factor > 0.0 {
                                display.scale_factor
                            } else {
                                1.0
                            },
                        },
                        visible: target.available,
                    });
                }
                Some(pb::stream_target::Target::Window(window)) => {
                    if on_screen_only && !window.on_screen {
                        continue;
                    }
                    let Some(reference) = window.r#ref else {
                        continue;
                    };
                    let bounds = window.bounds.unwrap_or_default();
                    windows.push(WindowDescriptor {
                        window: TargetHandle(reference.id),
                        target_epoch: TargetEpoch(reference.epoch),
                        app_name: window.app.map(|app| app.name).unwrap_or_default(),
                        title: window.title,
                        geometry: SurfaceGeometry {
                            width_px: bounds.width.max(0.0) as u32,
                            height_px: bounds.height.max(0.0) as u32,
                            scale_factor: 1.0,
                        },
                        visible: target.available && window.on_screen,
                    });
                }
                None => {}
            }
        }
        Ok(windows)
    }

    async fn open(&mut self, open: &cua_media_protocol::OpenSession) -> V2Result<SessionOpened> {
        self.close().await;
        let target = match open.window.0.strip_prefix(DISPLAY_PREFIX) {
            Some(display) => pb::media_target::Target::DisplayId(
                self.displays
                    .get(&open.window.0)
                    .cloned()
                    .unwrap_or_else(|| display.to_owned()),
            ),
            None => pb::media_target::Target::Window(pb::WindowRef {
                id: open.window.0.clone(),
                epoch: open.target_epoch.0,
            }),
        };
        let codecs = open
            .accepted_codecs
            .iter()
            .filter_map(|codec| match codec {
                VideoCodec::H264 => Some(pb::MediaCodec::H264 as i32),
                VideoCodec::Bgra => Some(pb::MediaCodec::Bgra as i32),
                _ => None,
            })
            .collect();
        let policy = match open.policy {
            cua_media_protocol::SessionPolicy::ViewOnly => pb::SessionPolicy::ViewOnly,
            cua_media_protocol::SessionPolicy::BackgroundOnly => pb::SessionPolicy::BackgroundOnly,
            cua_media_protocol::SessionPolicy::AllowActivation => {
                pb::SessionPolicy::AllowActivation
            }
        };
        let opened = rpc(self.grpc.open_media(pb::OpenMediaRequest {
            target: Some(pb::MediaTarget {
                target: Some(target),
            }),
            codecs,
            max_fps: u32::from(open.max_fps),
            max_dimension: open.max_dimension,
            bitrate_kbps: open.target_bitrate_kbps.unwrap_or(0),
            policy: policy as i32,
            geometry_control: if open.geometry_control == WindowGeometryControl::Bidirectional {
                pb::GeometryControl::Bidirectional as i32
            } else {
                pb::GeometryControl::ObserveOnly as i32
            },
            prefer_quic: self.options.prefer_quic,
            audio: self.options.audio.then(|| pb::AudioOptions {
                enabled: true,
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await?;
        self.media_session_id = Some(opened.media_session_id.clone());
        let media = match opened.quic.as_ref().filter(|_| self.options.prefer_quic) {
            Some(quic) => {
                let port = u16::try_from(quic.port)?;
                Media::Quic(Box::new(
                    MediaQuic::connect(
                        &self.options.host,
                        port,
                        &quic.certificate_sha256,
                        &opened.ticket,
                        Duration::from_secs(10),
                    )
                    .await?,
                ))
            }
            None => Media::Ws(Box::new(
                connect_ws(&self.options, &opened.ws_path, &opened.ticket).await?,
            )),
        };
        self.media = Some(media);
        // Server-first greeting: hello, then session_opened.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut hello = None;
        loop {
            let raw = tokio::time::timeout_at(deadline.into(), self.next_raw())
                .await
                .map_err(|_| "no session_opened within 10 s")??;
            match raw {
                Raw::Text(text) => match decode_server_text(&text)? {
                    v2::ServerMessage::Hello(server) => hello = Some(server),
                    v2::ServerMessage::SessionOpened(session) => {
                        let hello = hello.ok_or("session_opened before hello")?;
                        if hello.selected_version != v2::WIRE_VERSION {
                            return Err(format!(
                                "server selected wire version {}",
                                hello.selected_version
                            )
                            .into());
                        }
                        return Ok(v1_opened(session, &hello));
                    }
                    v2::ServerMessage::Error { code, message, .. } => {
                        return Err(format!("server error {code:?}: {message}").into())
                    }
                    _ => {}
                },
                Raw::Closed(code) => {
                    return Err(format!("media socket closed during attach ({code:?})").into())
                }
                Raw::Binary(packet) => {
                    let bytes = packet.len();
                    self.early.push(Raw::Binary(packet), bytes);
                }
                loss @ Raw::Loss { .. } => {
                    self.early.push(loss, 0);
                }
            }
        }
    }

    async fn close(&mut self) {
        self.early = Held::new(MAX_EARLY_MEDIA_BYTES);
        if let Some(media) = self.media.take() {
            match media {
                Media::Ws(mut socket) => {
                    let _ = tokio::time::timeout(CLOSE_TIMEOUT, socket.close()).await;
                }
                Media::Quic(quic) => quic.close(),
            }
        }
        if let Some(id) = self.media_session_id.take() {
            close_media(self.grpc.clone(), id).await;
        }
    }

    async fn send_v2(&mut self, message: &v2::ClientMessage) -> V2Result<()> {
        let text = encode_client_text(message);
        let media = self.media.as_mut().ok_or("no media session is open")?;
        let send = async {
            match media {
                Media::Ws(socket) => socket.send(Message::Text(text)).await?,
                Media::Quic(quic) => quic.send_text(&text).await?,
            }
            V2Result::Ok(())
        };
        tokio::time::timeout(SEND_TIMEOUT, send)
            .await
            .map_err(|_| "the server stopped reading")?
    }

    async fn next_raw(&mut self) -> V2Result<Raw> {
        let Some(media) = self.media.as_mut() else {
            return Ok(Raw::Closed(None));
        };
        match media {
            Media::Ws(socket) => loop {
                let Some(message) = socket.next().await else {
                    return Ok(Raw::Closed(None));
                };
                match message? {
                    Message::Text(text) => return Ok(Raw::Text(text)),
                    Message::Binary(bytes) => return Ok(Raw::Binary(bytes)),
                    Message::Close(frame) => {
                        return Ok(Raw::Closed(frame.map(|frame| u16::from(frame.code))))
                    }
                    Message::Ping(payload) => socket.send(Message::Pong(payload)).await?,
                    Message::Pong(_) | Message::Frame(_) => {}
                }
            },
            Media::Quic(quic) => Ok(match quic.next().await? {
                QuicItem::Text(text) => Raw::Text(text),
                QuicItem::Binary(bytes) => Raw::Binary(bytes),
                QuicItem::Loss {
                    incomplete_frames,
                    lost_keyframe,
                } => Raw::Loss {
                    incomplete_frames,
                    lost_keyframe,
                },
                QuicItem::Closed(code) => Raw::Closed(code),
            }),
        }
    }

    fn translate(&mut self, raw: Raw) -> Option<V2Event> {
        match raw {
            Raw::Closed(code) => {
                self.media = None;
                Some(V2Event::Closed(code))
            }
            Raw::Loss {
                incomplete_frames,
                lost_keyframe,
            } => Some(V2Event::VideoLoss {
                incomplete_frames,
                lost_keyframe,
            }),
            Raw::Binary(bytes) if cua_media_transport::audio::is_audio_packet(&bytes) => {
                self.audio.packet(&bytes);
                None
            }
            Raw::Binary(bytes) => match cua_media_transport::decode_packet(&bytes) {
                Ok((header, payload)) => Some(V2Event::Packet(header, payload)),
                Err(error) => {
                    tracing::warn!(target: "cua_spacesd_client::v2", %error, "undecodable media packet");
                    None
                }
            },
            Raw::Text(text) => {
                let message = match decode_server_text(&text) {
                    Ok(message) => message,
                    Err(error) => {
                        tracing::warn!(target: "cua_spacesd_client::v2", %error, "undecodable control message");
                        return None;
                    }
                };
                let v1 = match message {
                    v2::ServerMessage::AudioConfig(config) => {
                        self.audio.configure(&config);
                        return None;
                    }
                    v2::ServerMessage::AudioTrackState(track) => {
                        if track.state == v2::AudioTrackStateKind::Ended {
                            self.audio.tracks.remove(&track.track_id);
                        }
                        return None;
                    }
                    v2::ServerMessage::KeyframeRequested { session_id } => {
                        ServerMessage::KeyframeRequested { session_id }
                    }
                    v2::ServerMessage::StreamPreferencesApplied(preferences) => {
                        ServerMessage::StreamPreferencesApplied(preferences)
                    }
                    v2::ServerMessage::WindowGeometryResult(result) => {
                        ServerMessage::WindowGeometryResult(result)
                    }
                    v2::ServerMessage::Lifecycle { session_id, event } => {
                        ServerMessage::Lifecycle { session_id, event }
                    }
                    v2::ServerMessage::InteractiveInputAcknowledgement(ack) => {
                        ServerMessage::InteractiveInputAcknowledgement(ack)
                    }
                    v2::ServerMessage::ActionResult(result) => ServerMessage::ActionResult(result),
                    v2::ServerMessage::ActionFrameCorrelation(correlation) => {
                        ServerMessage::ActionFrameCorrelation(correlation)
                    }
                    v2::ServerMessage::WindowState(state) => ServerMessage::WindowState(state),
                    v2::ServerMessage::Stats(stats) => ServerMessage::Stats(stats.stream),
                    // Every later batch would be rejected too: restart the
                    // session, which starts a new sequence.
                    v2::ServerMessage::Error {
                        code: v2::ErrorCode::InputSequenceGap,
                        message,
                        ..
                    } => ServerMessage::Error {
                        code: ServerErrorCode::Internal,
                        message: format!("input sequence gap: {message}"),
                    },
                    v2::ServerMessage::Error { code, message, .. } => {
                        tracing::warn!(target: "cua_spacesd_client::v2", ?code, %message, "server error");
                        return None;
                    }
                    _ => return None,
                };
                Some(V2Event::Server(v1))
            }
        }
    }
}

/// Closing the socket leaves the session capturing on the server until it
/// expires, so a link dropped by an error still closes it.
impl Drop for V2Link {
    fn drop(&mut self) {
        let Some(id) = self.media_session_id.take() else {
            return;
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(close_media(self.grpc.clone(), id));
        }
    }
}

async fn close_media(mut grpc: Grpc, media_session_id: String) {
    let request = pb::CloseMediaRequest { media_session_id };
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, grpc.close_media(request)).await;
}

async fn rpc<T>(
    call: impl Future<Output = Result<tonic::Response<T>, tonic::Status>>,
) -> V2Result<T> {
    Ok(tokio::time::timeout(RPC_TIMEOUT, call)
        .await
        .map_err(|_| "the server did not answer in time")??
        .into_inner())
}

/// What the session loop calls [`v2::capability::INPUT_INTERACTIVE`]. The
/// batches are the same; v2 only relaxes where their sequence starts.
const V1_INPUT_INTERACTIVE: &str = "input.interactive.v1";

fn v1_opened(session: v2::SessionOpened, hello: &v2::Hello) -> SessionOpened {
    let mut capabilities = session.capabilities;
    for capability in &hello.capabilities {
        if !capabilities.contains(capability) {
            capabilities.push(capability.clone());
        }
    }
    let has = |name: &str| capabilities.iter().any(|capability| capability == name);
    if has(v2::capability::INPUT_INTERACTIVE) && !has(V1_INPUT_INTERACTIVE) {
        capabilities.push(V1_INPUT_INTERACTIVE.into());
    }
    SessionOpened {
        session_id: session.session_id,
        target_epoch: session.target_epoch,
        geometry_epoch: session.geometry_epoch,
        codec_epoch: session.codec_epoch,
        geometry: session.geometry,
        codec: session.codec,
        max_fps: session.max_fps,
        max_dimension: session.max_dimension,
        target_bitrate_kbps: session.target_bitrate_kbps,
        capabilities,
        action_capabilities: session.action_capabilities,
        policy: session.policy,
        geometry_control: session.geometry_control,
    }
}

/// Limits of a media WebSocket. A packet is one frame, and the default frame
/// limit (16 MiB) is less than one uncompressed picture of a large display.
pub fn ws_config() -> WebSocketConfig {
    WebSocketConfig {
        max_message_size: Some(MAX_PACKET_BYTES),
        max_frame_size: Some(MAX_PACKET_BYTES),
        ..WebSocketConfig::default()
    }
}

async fn connect_ws(options: &V2Options, ws_path: &str, ticket: &str) -> V2Result<Socket> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
    let scheme = if options.secure { "wss" } else { "ws" };
    let authority = options.server.split("://").nth(1).unwrap_or_default();
    // Header-free ticket form (MEDIA.md): drop `?ticket=` from the path.
    let path = ws_path
        .split('?')
        .next()
        .filter(|path| !path.is_empty())
        .unwrap_or("/media");
    // Anything else would extend the host (`@elsewhere/`), and the ticket
    // would go there.
    if !path.starts_with('/') {
        return Err(format!("the server's media path {path:?} is not absolute").into());
    }
    let mut request = format!("{scheme}://{authority}{path}").into_client_request()?;
    request.headers_mut().insert(
        "sec-websocket-protocol",
        format!(
            "{}, {}{ticket}",
            cua_media_protocol::v2::WS_SUBPROTOCOL,
            cua_media_protocol::v2::WS_TICKET_SUBPROTOCOL_PREFIX
        )
        .parse()?,
    );
    let (socket, _) = tokio::time::timeout(
        Duration::from_secs(10),
        tokio_tungstenite::connect_async_with_config(request, Some(ws_config()), false),
    )
    .await
    .map_err(|_| "media WebSocket connect timed out")??;
    Ok(socket)
}

/// Audio counters (for stats and tests).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioStats {
    pub packets: u64,
    pub decoded_samples: u64,
    pub concealed_frames: u64,
    pub dropped: u64,
}

struct AudioTrack {
    decoder: Box<dyn cua_media_codec::audio::codec::AudioDecoder>,
    config_epoch: u8,
    sample_rate: u32,
    channels: u16,
    last_sequence: Option<u32>,
    last_pts_us: u64,
}

/// Decodes RAU2 packets per track and plays them.
pub struct AudioPlayer {
    tracks: HashMap<u16, AudioTrack>,
    /// Packets that arrived before their track's `audio_config`.
    unconfigured: Held<Vec<u8>>,
    output: Option<Box<dyn AudioOutput>>,
    stats: AudioStats,
}

/// Longest gap filled with concealment; longer gaps restart playback.
const MAX_CONCEALED_FRAMES: u32 = 5;

impl AudioPlayer {
    pub fn new(output: Option<Box<dyn AudioOutput>>) -> Self {
        Self {
            tracks: HashMap::new(),
            unconfigured: Held::new(MAX_EARLY_AUDIO_BYTES),
            output,
            stats: AudioStats::default(),
        }
    }

    pub fn configure(&mut self, config: &v2::AudioConfig) {
        use cua_media_codec::audio::codec::{AudioCodecKind, AudioEncodingConfig};
        if config.direction != v2::AudioDirection::Down || self.output.is_none() {
            return;
        }
        let codec = match config.codec {
            v2::AudioCodecName::Opus => AudioCodecKind::Opus,
            v2::AudioCodecName::PcmS16le => AudioCodecKind::PcmS16le,
            v2::AudioCodecName::Unknown => return,
        };
        let format = cua_media_codec::audio::AudioFormat {
            sample_rate: config.sample_rate_hz,
            channels: u16::from(config.channels),
        };
        let encoding = AudioEncodingConfig {
            codec,
            format,
            bitrate_kbps: config.bitrate_kbps.max(6),
            fec: config.fec,
            dtx: config.dtx,
            frame_us: u64::from(config.frame_ms) * 1_000,
            ..AudioEncodingConfig::default()
        };
        // Each track holds decoder state, and the ids are the server's to choose.
        if self.tracks.len() >= MAX_AUDIO_TRACKS && !self.tracks.contains_key(&config.track_id) {
            tracing::warn!(target: "cua_spacesd_client::v2", track = config.track_id, "too many audio tracks");
            return;
        }
        match cua_media_codec::audio::codec::open_audio_decoder(&encoding) {
            Ok(decoder) => {
                self.tracks.insert(
                    config.track_id,
                    AudioTrack {
                        decoder,
                        config_epoch: config.config_epoch,
                        sample_rate: format.sample_rate,
                        channels: format.channels,
                        last_sequence: None,
                        last_pts_us: 0,
                    },
                );
            }
            Err(error) => {
                tracing::warn!(target: "cua_spacesd_client::v2", %error, track = config.track_id, "cannot decode audio track")
            }
        }
        // Those of other tracks are kept again.
        let mut held = std::mem::replace(&mut self.unconfigured, Held::new(MAX_EARLY_AUDIO_BYTES));
        while let Some(packet) = held.pop() {
            let ours = cua_media_transport::audio::decode_audio_packet(&packet)
                .is_ok_and(|(header, _)| header.track_id == config.track_id);
            if ours {
                self.packet(&packet);
            } else {
                let bytes = packet.len();
                self.unconfigured.push(packet, bytes);
            }
        }
    }

    pub fn packet(&mut self, bytes: &[u8]) {
        let Ok((header, payload)) = cua_media_transport::audio::decode_audio_packet(bytes) else {
            self.stats.dropped += 1;
            return;
        };
        let Some(track) = self.tracks.get_mut(&header.track_id) else {
            if self.output.is_none() || !self.unconfigured.push(bytes.to_vec(), bytes.len()) {
                self.stats.dropped += 1;
            }
            return;
        };
        let Some(output) = self.output.as_mut() else {
            return;
        };
        if header.config_epoch != track.config_epoch {
            self.stats.dropped += 1;
            return;
        }
        self.stats.packets += 1;
        let frame_samples = usize::from(header.frame_samples);
        let restarted = track_restarted(header.discontinuity, header.pts_us, track.last_pts_us);
        if let Some(last) = track.last_sequence.filter(|_| !restarted) {
            let gap = header.sequence.wrapping_sub(last).wrapping_sub(1);
            if !header.discontinuity
                && gap > 0
                && gap <= MAX_CONCEALED_FRAMES
                && cua_media_transport::audio::sequence_after(header.sequence, last)
            {
                for _ in 0..gap {
                    if let Ok(samples) = track.decoder.conceal(frame_samples) {
                        self.stats.concealed_frames += 1;
                        output.write(&samples, track.sample_rate, track.channels);
                    }
                }
            } else if !cua_media_transport::audio::sequence_after(header.sequence, last) {
                self.stats.dropped += 1;
                return;
            }
        }
        track.last_sequence = Some(header.sequence);
        track.last_pts_us = header.pts_us;
        if header.dtx || payload.is_empty() {
            return;
        }
        match track.decoder.decode(payload) {
            Ok(samples) => {
                self.stats.decoded_samples += samples.len() as u64;
                output.write(&samples, track.sample_rate, track.channels);
            }
            Err(_) => self.stats.dropped += 1,
        }
    }
}

/// Speaker output through cpal on a dedicated thread (the stream is not
/// `Send` everywhere). Keeps at most ~200 ms queued; older audio is dropped.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub mod speaker {
    use std::collections::VecDeque;
    use std::sync::mpsc::{Receiver, Sender};
    use std::sync::{Arc, Mutex};

    use cpal::traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _};

    const MAX_QUEUED_MS: usize = 200;

    #[derive(Default)]
    pub struct Speaker {
        queue: Arc<Mutex<VecDeque<i16>>>,
        format: Option<(u32, u16)>,
        /// Formats for the audio thread, which ends when this is dropped.
        formats: Option<Sender<(u32, u16)>>,
    }

    /// Plays `queue` in the newest of `formats` until their sender is gone.
    fn play(formats: &Receiver<(u32, u16)>, queue: &Arc<Mutex<VecDeque<i16>>>) {
        let mut next = formats.recv().ok();
        while let Some(format) = next {
            // Opening a device takes far longer than a packet that asks for
            // another format.
            let (sample_rate, channels) = formats.try_iter().last().unwrap_or(format);
            let _stream = open(sample_rate, channels, queue.clone());
            next = formats.recv().ok();
        }
    }

    fn open(
        sample_rate: u32,
        channels: u16,
        queue: Arc<Mutex<VecDeque<i16>>>,
    ) -> Option<cpal::Stream> {
        let Some(device) = cpal::default_host().default_output_device() else {
            tracing::warn!(target: "cua_spacesd_client::v2", "no audio output device");
            return None;
        };
        let config = cpal::StreamConfig {
            channels,
            sample_rate: cpal::SampleRate(sample_rate),
            buffer_size: cpal::BufferSize::Default,
        };
        let stream = device.build_output_stream(
            &config,
            move |output: &mut [f32], _| {
                let mut queue = queue.lock().unwrap();
                for sample in output.iter_mut() {
                    *sample = queue
                        .pop_front()
                        .map(|value| f32::from(value) / 32768.0)
                        .unwrap_or(0.0);
                }
            },
            |error| tracing::warn!(target: "cua_spacesd_client::v2", %error, "audio output error"),
            None,
        );
        match stream {
            Ok(stream) => {
                if let Err(error) = stream.play() {
                    tracing::warn!(target: "cua_spacesd_client::v2", %error, "audio output did not start");
                    return None;
                }
                Some(stream)
            }
            Err(error) => {
                tracing::warn!(target: "cua_spacesd_client::v2", %error, sample_rate, channels, "cannot open audio output");
                None
            }
        }
    }

    impl Speaker {
        fn start(&mut self, sample_rate: u32, channels: u16) {
            self.queue.lock().unwrap().clear();
            let format = (sample_rate, channels);
            self.format = Some(format);
            // One thread for good: the server picks every packet's format.
            let formats = self.formats.get_or_insert_with(|| {
                let (sender, formats) = std::sync::mpsc::channel();
                let queue = self.queue.clone();
                std::thread::Builder::new()
                    .name("cua-viewer-audio".into())
                    .spawn(move || play(&formats, &queue))
                    .ok();
                sender
            });
            // Fails only when there is no thread: no audio, then.
            let _ = formats.send(format);
        }
    }

    impl super::AudioOutput for Speaker {
        fn write(&mut self, samples: &[i16], sample_rate: u32, channels: u16) {
            if self.format != Some((sample_rate, channels)) {
                self.start(sample_rate, channels);
            }
            let limit = sample_rate as usize * usize::from(channels) * MAX_QUEUED_MS / 1000;
            let mut queue = self.queue.lock().unwrap();
            queue.extend(samples.iter().copied());
            let excess = queue.len().saturating_sub(limit);
            queue.drain(..excess);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::super::AudioOutput as _;
        use super::*;

        #[test]
        fn changing_formats_does_not_pile_up_audio_threads() {
            let mut speaker = Speaker::default();
            for index in 0..200 {
                speaker.write(&[0; 2], if index % 2 == 0 { 48_000 } else { 44_100 }, 2);
            }
            // Each thread and each open stream holds the queue.
            let holders = Arc::strong_count(&speaker.queue);
            assert!(holders <= 3, "{holders} holders of the queue");
        }
    }
}

#[cfg(test)]
mod tests;
