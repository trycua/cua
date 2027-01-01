// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Service tests over a fake backend (host-safe: no real desktop, no apps).
//! The server runs on loopback; clients are the generated tonic clients and
//! a tokio-tungstenite WebSocket.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cua_media_protocol::v2::{decode_server_text, ServerMessage};
use cua_media_protocol::{
    ActionCapability, SessionPolicy as WirePolicy, SurfaceGeometry, TargetEpoch, TargetGrant,
    TargetHandle, WindowDescriptor,
};
use cua_proto::env::v1::{
    accessibility_service_client::AccessibilityServiceClient,
    computer_service_client::ComputerServiceClient, join_response, key_input, keyboard_request,
    media_target, pointer_request, presence_service_client::PresenceServiceClient,
    stream_service_client::StreamServiceClient, windows_service_client::WindowsServiceClient,
    AccessibilityAction, AccessibilityQuery, ActRequest, CloseMediaRequest, CoordinateSpace,
    CursorPosition, Delivery, ElementRef, FindRequest, GetTreeRequest, ImageFormat, InputTarget,
    JoinRequest, Key, KeyInput, KeyboardPress, KeyboardRequest, ListTargetsRequest,
    ListWindowsRequest, MediaCodec, MediaTarget, MinimizeWindowRequest, OpenMediaRequest, Point,
    PointerClick, PointerRequest, Principal, PrincipalKind, ScreenshotRequest, SessionPolicy,
    UpdateCursorRequest, WindowFilter, WindowRef,
};
use cua_spacesd_provider_api::*;
use cua_spacesd_session::media::audio::{
    AudioFrameSink, AudioProvider, AudioSourceInfo, AudioSourceKind, AudioTrackConfig,
    AudioTrackLease,
};
use cua_spacesd_session::media::MediaProviders;
use futures_util::StreamExt as _;
use prost::Message as _;
use tokio_tungstenite::tungstenite;

use super::backend::*;
use super::DesktopServiceProvider;
use cua_spacesd_server::{ServerConfig, ServerContext};

// ---------------------------------------------------------------- fakes

type PointerCall = (Option<String>, DeliveryRequest, (f64, f64), PointerAction);
type DesktopReadHook = Arc<dyn Fn() -> Result<(), ProviderError> + Send + Sync>;
type ClipboardGetHook = Arc<dyn Fn() + Send + Sync>;
type ClipboardSetHook =
    Arc<dyn Fn(ClipboardData) -> Result<ClipboardData, ProviderError> + Send + Sync>;

#[derive(Default)]
struct Calls {
    pointer: Vec<PointerCall>,
    keyboard: Vec<(Option<String>, KeyAction)>,
    window_actions: Vec<(String, WindowAction)>,
    a11y_acts: Vec<(String, A11yActionKind)>,
    clipboard: ClipboardData,
    clipboard_on_get: Option<ClipboardGetHook>,
    clipboard_on_set: Option<ClipboardSetHook>,
    /// Runs on every read of the desktop (displays, windows, readiness).
    desktop_on_read: Option<DesktopReadHook>,
    /// How far the windows were moved.
    windows_moved_by: f64,
}

struct FakeBackend {
    calls: Arc<Mutex<Calls>>,
    capture: Arc<FakeCapture>,
    a11y_generation: Mutex<u64>,
    audio: Option<Arc<dyn AudioProvider>>,
}

fn window(id: &str, title: &str, kind: WindowKind, x: f64) -> WindowRecord {
    WindowRecord {
        handle: TargetHandle(id.into()),
        epoch: TargetEpoch(1),
        title: title.into(),
        app_name: "Fixture".into(),
        app_id: "fixture".into(),
        pid: 100,
        bounds: (x, 50.0, 200.0, 100.0),
        display_id: "0".into(),
        state: WindowStateKind::Normal,
        kind,
        focused: id == "w1",
        on_screen: true,
        z_order: 0,
    }
}

fn display() -> ProviderDisplay {
    ProviderDisplay {
        id: "0".into(),
        name: "fake".into(),
        primary: true,
        bounds: (0.0, 0.0, 640.0, 480.0),
        native_width_px: 640,
        native_height_px: 480,
        scale_factor: 1.0,
        refresh_rate_hz: 60,
    }
}

impl FakeBackend {
    fn read(&self) -> Result<(), ProviderError> {
        let hook = self.calls.lock().unwrap().desktop_on_read.clone();
        hook.map_or(Ok(()), |hook| hook())
    }
}

impl DesktopBackend for FakeBackend {
    fn desktop_ready(&self) -> Result<(), String> {
        self.read().map_err(|error| error.message)
    }

    fn displays(&self) -> Result<Vec<ProviderDisplay>, ProviderError> {
        self.read()?;
        Ok(vec![display()])
    }

    fn windows(&self) -> Result<Vec<WindowRecord>, ProviderError> {
        self.read()?;
        let moved = self.calls.lock().unwrap().windows_moved_by;
        Ok(vec![
            window("w1", "One", WindowKind::Standard, 10.0 + moved),
            window("w2", "Two", WindowKind::Standard, 300.0 + moved),
            window("phantom", "", WindowKind::Phantom, 0.0),
            window("dock", "Dock", WindowKind::System, 0.0),
        ])
    }

    fn capture_display(&self, _display_id: &str) -> Result<CapturedImage, ProviderError> {
        Ok(CapturedImage {
            bgra: [255, 0, 0, 255].repeat(640 * 480),
            width: 640,
            height: 480,
            logical_bounds: (0.0, 0.0, 640.0, 480.0),
            display_id: "0".into(),
        })
    }

    fn capture_window(&self, window: &WindowRecord) -> Result<CapturedImage, ProviderError> {
        Ok(CapturedImage {
            bgra: [0, 255, 0, 255].repeat(200 * 100),
            width: 200,
            height: 100,
            logical_bounds: window.bounds,
            display_id: "0".into(),
        })
    }

    fn pointer(
        &self,
        window: Option<&WindowRecord>,
        delivery: DeliveryRequest,
        point: (f64, f64),
        action: &PointerAction,
    ) -> Result<DeliveryResult, ProviderError> {
        self.calls.lock().unwrap().pointer.push((
            window.map(|w| w.handle.0.clone()),
            delivery,
            point,
            action.clone(),
        ));
        Ok(DeliveryResult {
            delivery: if delivery == DeliveryRequest::Foreground {
                DeliveryUsed::Foreground
            } else {
                DeliveryUsed::Background
            },
            focus_changed: false,
            pointer_moved: delivery == DeliveryRequest::Foreground,
            detail: "fake".into(),
        })
    }

    fn keyboard(
        &self,
        window: Option<&WindowRecord>,
        _delivery: DeliveryRequest,
        action: &KeyAction,
    ) -> Result<DeliveryResult, ProviderError> {
        self.calls
            .lock()
            .unwrap()
            .keyboard
            .push((window.map(|w| w.handle.0.clone()), action.clone()));
        Ok(DeliveryResult {
            delivery: DeliveryUsed::Background,
            focus_changed: false,
            pointer_moved: false,
            detail: "fake".into(),
        })
    }

    fn cursor_position(&self) -> Result<(f64, f64), ProviderError> {
        Ok((1.0, 2.0))
    }

    fn clipboard_get(&self) -> Result<ClipboardData, ProviderError> {
        let hook = self.calls.lock().unwrap().clipboard_on_get.clone();
        if let Some(hook) = hook {
            hook();
        }
        Ok(self.calls.lock().unwrap().clipboard.clone())
    }

    fn clipboard_set(&self, data: ClipboardData) -> Result<ClipboardData, ProviderError> {
        let hook = self.calls.lock().unwrap().clipboard_on_set.clone();
        let canonical = match hook {
            Some(hook) => hook(data)?,
            None => data,
        };
        self.calls.lock().unwrap().clipboard = canonical.clone();
        Ok(canonical)
    }

    fn window_action(
        &self,
        window: &WindowRecord,
        action: WindowAction,
    ) -> Result<(), ProviderError> {
        self.calls
            .lock()
            .unwrap()
            .window_actions
            .push((window.handle.0.clone(), action));
        Ok(())
    }

    fn set_window_bounds(
        &self,
        _: &WindowRecord,
        _: Option<(f64, f64)>,
        _: Option<(f64, f64)>,
    ) -> Result<(), ProviderError> {
        Ok(())
    }

    fn launch(&self, _: &LaunchRequest) -> Result<u32, ProviderError> {
        Ok(0)
    }

    fn open(&self, _: &OpenTarget, _: Option<&AppSpecData>, _: bool) -> Result<u32, ProviderError> {
        Ok(0)
    }

    fn a11y_tree(&self, _: &WindowRecord, _: u32, _: u32) -> Result<A11yTree, ProviderError> {
        let mut generation = self.a11y_generation.lock().unwrap();
        *generation += 1;
        Ok(A11yTree {
            snapshot: *generation,
            nodes: vec![
                A11yNode {
                    element_id: "0".into(),
                    role: "window".into(),
                    name: "One".into(),
                    ..A11yNode::default()
                },
                A11yNode {
                    element_id: "1".into(),
                    parent_id: "0".into(),
                    depth: 1,
                    role: "button".into(),
                    native_role: "push button".into(),
                    name: "Press Me".into(),
                    actions: vec!["click".into()],
                    states: vec!["enabled".into()],
                    ..A11yNode::default()
                },
            ],
            truncated: false,
        })
    }

    fn a11y_act(
        &self,
        _: &WindowRecord,
        _: u64,
        element_id: &str,
        action: A11yActionKind,
        _: &str,
    ) -> Result<(), ProviderError> {
        self.calls
            .lock()
            .unwrap()
            .a11y_acts
            .push((element_id.into(), action));
        Ok(())
    }

    fn media_providers(&self) -> MediaProviders {
        MediaProviders {
            audio: self.audio.clone(),
            ..media_over(Arc::new(FakeProviders {
                capture: self.capture.clone(),
                scale: 1.0,
            }))
        }
    }

    fn features(&self) -> Vec<FeatureStatus> {
        vec![FeatureStatus::yes("desktop_stream")]
    }
}

/// Fake media providers (one display at `scale`, BGRA capture) for backend tests.
pub(super) fn fake_media_providers(scale: f64) -> MediaProviders {
    media_over(Arc::new(FakeProviders {
        capture: Arc::new(FakeCapture::default()),
        scale,
    }))
}

fn media_over(fake: Arc<FakeProviders>) -> MediaProviders {
    {
        MediaProviders {
            targets: fake.clone(),
            displays: fake.clone(),
            captures: fake.clone(),
            actions: fake.clone(),
            accessibility: fake.clone(),
            geometry: fake.clone(),
            inputs: Arc::new(UnsupportedInteractiveInputProvider),
            audio: None,
        }
    }
}

#[derive(Default)]
struct FakeCapture {
    sinks: Mutex<Vec<Arc<dyn CaptureSink>>>,
}

impl FakeCapture {
    fn emit(&self) {
        self.emit_frame(true);
    }

    fn emit_frame(&self, keyframe: bool) {
        let sinks = self.sinks.lock().unwrap().clone();
        for sink in sinks {
            sink.on_event(CaptureEvent::Frame(OwnedFrame {
                bytes: Arc::from([10u8, 20, 30, 255].repeat(64 * 48)),
                format: PixelFormat::Bgra8,
                width_px: 64,
                height_px: 48,
                bytes_per_row: Some(256),
                capture_timestamp_us: cua_spacesd_session::media::clock::now_us(),
                encode_duration_us: None,
                codec_epoch: 1,
                keyframe,
            }));
        }
    }
}

struct FakeLease {
    capture: Arc<FakeCapture>,
    stopped: AtomicBool,
}

impl CaptureLease for FakeLease {
    fn request_keyframe(&self) {
        if !self.stopped.load(Ordering::Relaxed) {
            self.capture.emit();
        }
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
    }
}

struct FakeProviders {
    capture: Arc<FakeCapture>,
    scale: f64,
}

fn provider_target(handle: &str) -> ProviderTarget {
    ProviderTarget {
        id: ProviderTargetId {
            key: BackendTargetKey::new(format!("fake:{handle}")),
            epoch: TargetEpoch(1),
        },
        descriptor: WindowDescriptor {
            window: TargetHandle(handle.into()),
            target_epoch: TargetEpoch(1),
            app_name: "Fixture".into(),
            title: handle.into(),
            geometry: SurfaceGeometry {
                width_px: 64,
                height_px: 48,
                scale_factor: 1.0,
            },
            visible: true,
        },
        grant: Some(TargetGrant("g".into())),
    }
}

impl TargetProvider for FakeProviders {
    fn enumerate(&self, _: &TargetQuery) -> Result<Vec<ProviderTarget>, ProviderError> {
        Ok(vec![provider_target("w1"), provider_target("w2")])
    }
    fn pick(&self, _: &PickTargetRequest) -> Result<ProviderTarget, ProviderError> {
        Ok(provider_target("w1"))
    }
    fn restore(&self, _: &TargetGrant) -> Result<ProviderTarget, ProviderError> {
        Ok(provider_target("w1"))
    }
    fn resolve(
        &self,
        handle: &TargetHandle,
        _: TargetEpoch,
    ) -> Result<ProviderTarget, ProviderError> {
        Ok(provider_target(&handle.0))
    }
}

impl DisplayProvider for FakeProviders {
    fn displays(&self) -> Result<Vec<ProviderDisplay>, ProviderError> {
        Ok(vec![ProviderDisplay {
            scale_factor: self.scale,
            ..display()
        }])
    }
    fn display_target(&self, display_id: &str) -> Result<ProviderTarget, ProviderError> {
        Ok(provider_target(&format!("display-{display_id}")))
    }
}

impl CaptureProvider for FakeProviders {
    fn formats(&self, _: &ProviderTargetId) -> Result<Vec<PixelFormat>, ProviderError> {
        Ok(vec![PixelFormat::Bgra8])
    }
    fn start(
        &self,
        _: &ProviderTargetId,
        _: &CaptureConfig,
        sink: Arc<dyn CaptureSink>,
    ) -> Result<Arc<dyn CaptureLease>, ProviderError> {
        self.capture.sinks.lock().unwrap().push(sink);
        self.capture.emit();
        Ok(Arc::new(FakeLease {
            capture: self.capture.clone(),
            stopped: AtomicBool::new(false),
        }))
    }
}

impl ActionProvider for FakeProviders {
    fn capabilities(&self, _: &ProviderTargetId) -> Result<Vec<ActionCapability>, ProviderError> {
        Ok(Vec::new())
    }
    fn perform<'a>(
        &'a self,
        _: &'a ProviderTargetId,
        _: ActionInvocation,
        _: WirePolicy,
    ) -> ProviderFuture<'a, Result<ActionOutcome, ProviderError>> {
        Box::pin(async {
            Ok(ActionOutcome {
                delivered: true,
                detail: None,
            })
        })
    }
}

impl AccessibilityProvider for FakeProviders {
    fn snapshot<'a>(
        &'a self,
        _: &'a ProviderTargetId,
    ) -> ProviderFuture<'a, Result<AccessibilitySnapshot, ProviderError>> {
        Box::pin(async { Err(ProviderError::new(ProviderErrorCode::Unsupported, "fake")) })
    }
}

impl WindowGeometryProvider for FakeProviders {
    fn supports(&self, _: &ProviderTargetId) -> Result<bool, ProviderError> {
        Ok(false)
    }
    fn resize<'a>(
        &'a self,
        _: &'a ProviderTargetId,
        _: u32,
        _: u32,
    ) -> ProviderFuture<'a, Result<AppliedWindowGeometry, ProviderError>> {
        Box::pin(async { Err(ProviderError::new(ProviderErrorCode::Unsupported, "fake")) })
    }
}

// ---------------------------------------------------------------- harness

struct Server {
    ctx: ServerContext,
    provider: DesktopServiceProvider,
    capture: Arc<FakeCapture>,
    address: SocketAddr,
    calls: Arc<Mutex<Calls>>,
    channel: tonic::transport::Channel,
}

async fn server() -> Server {
    server_with_audio(None).await
}

async fn server_with_audio(audio: Option<Arc<dyn AudioProvider>>) -> Server {
    let calls = Arc::new(Mutex::new(Calls::default()));
    let capture = Arc::new(FakeCapture::default());
    let backend = Arc::new(FakeBackend {
        calls: calls.clone(),
        capture: capture.clone(),
        a11y_generation: Mutex::new(0),
        audio,
    });
    let ctx = ServerContext::new(ServerConfig::default(), None);
    let provider = DesktopServiceProvider::new(backend, ctx.clone());
    let router = provider.standalone_router();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let channel = tonic::transport::Channel::from_shared(format!("http://{address}"))
        .unwrap()
        .connect()
        .await
        .unwrap();
    Server {
        ctx,
        provider,
        capture,
        address,
        calls,
        channel,
    }
}

fn with_principal<T>(message: T, principal: &Principal) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    request.metadata_mut().insert_bin(
        cua_proto::metadata::PRINCIPAL_BIN,
        tonic::metadata::MetadataValue::from_bytes(&principal.encode_to_vec()),
    );
    request
}

fn principal(id: &str, kind: PrincipalKind) -> Principal {
    Principal {
        id: id.into(),
        display_name: id.into(),
        color: String::new(),
        kind: kind as i32,
    }
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Read at most `limit` messages (bounded: a runaway server fails the test).
async fn read_until<T>(
    socket: &mut Socket,
    limit: usize,
    mut pick: impl FnMut(&tungstenite::Message) -> Option<T>,
) -> T {
    for _ in 0..limit {
        let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("message within 5 s")
            .expect("socket open")
            .expect("valid frame");
        if let Some(found) = pick(&message) {
            return found;
        }
    }
    panic!("wanted message not seen within {limit} messages");
}

// ---------------------------------------------------------------- tests

#[tokio::test]
async fn open_media_ticket_attaches_the_websocket_with_server_first_hello_and_a_keyframe() {
    let server = server().await;
    let mut stream = StreamServiceClient::new(server.channel.clone());
    let targets = stream
        .list_targets(ListTargetsRequest {
            include_windows: true,
            window_filter: None,
        })
        .await
        .unwrap()
        .into_inner();
    // One display, two windows; phantom and system windows are never listed.
    assert_eq!(targets.targets.len(), 3);
    let opened = stream
        .open_media(OpenMediaRequest {
            target: Some(MediaTarget {
                target: Some(media_target::Target::DisplayId("primary".into())),
            }),
            codecs: vec![MediaCodec::Bgra as i32],
            policy: SessionPolicy::ViewOnly as i32,
            ..OpenMediaRequest::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(opened.wire_version, 2);
    assert_eq!(opened.codec, MediaCodec::Bgra as i32);
    assert!(opened.ws_path.starts_with("/media?ticket="));
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{}{}", server.address, opened.ws_path))
            .await
            .unwrap();
    let first = read_until(&mut socket, 1, |message| match message {
        tungstenite::Message::Text(text) => Some(decode_server_text(text).unwrap()),
        _ => None,
    })
    .await;
    assert!(matches!(first, ServerMessage::Hello(ref hello) if hello.selected_version == 2));
    let second = read_until(&mut socket, 1, |message| match message {
        tungstenite::Message::Text(text) => Some(decode_server_text(text).unwrap()),
        _ => None,
    })
    .await;
    match second {
        ServerMessage::SessionOpened(session) => {
            assert_eq!(session.session_id.0, opened.media_session_id)
        }
        other => panic!("unexpected {other:?}"),
    }
    let keyframe = read_until(&mut socket, 8, |message| match message {
        tungstenite::Message::Binary(bytes) => {
            let (header, payload) = cua_media_transport::decode_packet(bytes).unwrap();
            match header {
                cua_media_protocol::WireHeader::Video(descriptor) => {
                    Some((descriptor, payload.len()))
                }
                _ => None,
            }
        }
        _ => None,
    })
    .await;
    assert!(keyframe.0.keyframe);
    assert_eq!(keyframe.1, 64 * 48 * 4);

    // A bad ticket is refused at the upgrade with 401.
    let refused =
        tokio_tungstenite::connect_async(format!("ws://{}/media?ticket=nope", server.address))
            .await;
    match refused {
        Err(tungstenite::Error::Http(response)) => assert_eq!(response.status(), 401),
        other => panic!("expected 401, got {other:?}"),
    }

    // CloseMedia closes attached sockets with 4404; the ticket then gets 410.
    stream
        .close_media(CloseMediaRequest {
            media_session_id: opened.media_session_id.clone(),
        })
        .await
        .unwrap();
    let code = read_until(&mut socket, 64, |message| match message {
        tungstenite::Message::Close(Some(frame)) => Some(u16::from(frame.code)),
        _ => None,
    })
    .await;
    assert_eq!(code, 4404);
    match tokio_tungstenite::connect_async(format!("ws://{}{}", server.address, opened.ws_path))
        .await
    {
        Err(tungstenite::Error::Http(response)) => assert_eq!(response.status(), 410),
        other => panic!("expected 410, got {other:?}"),
    }
}

/// A click by a screenshot of window `w2` (or of `region` in it), at image
/// point (5, 5).
async fn click_by_screenshot(
    computer: &mut ComputerServiceClient<tonic::transport::Channel>,
    region: Option<cua_proto::env::v1::Rect>,
) -> PointerRequest {
    let w2 = WindowRef {
        id: "w2".into(),
        epoch: 1,
    };
    let source = cua_proto::env::v1::screenshot_request::Source::Window(w2.clone());
    let shot = computer
        .screenshot(ScreenshotRequest {
            source: Some(source),
            format: ImageFormat::Png as i32,
            region,
            ..ScreenshotRequest::default()
        })
        .await
        .unwrap()
        .into_inner();
    PointerRequest {
        target: Some(InputTarget {
            window: Some(w2),
            space: CoordinateSpace::Screenshot as i32,
            screenshot_id: shot.screenshot_id,
            ..InputTarget::default()
        }),
        action: Some(pointer_request::Action::Click(PointerClick {
            position: Some(Point { x: 5.0, y: 5.0 }),
            count: 1,
            ..PointerClick::default()
        })),
    }
}

#[tokio::test]
async fn a_click_by_a_screenshot_of_a_region_lands_in_it() {
    let server = server().await;
    let mut computer = ComputerServiceClient::new(server.channel.clone());
    let region = cua_proto::env::v1::Rect {
        x: 100.0,
        y: 40.0,
        width: 50.0,
        height: 20.0,
    };
    let click = click_by_screenshot(&mut computer, Some(region)).await;
    computer.pointer(click).await.unwrap();
    assert_eq!(server.calls.lock().unwrap().pointer[0].2, (405.0, 95.0));
}

/// The click would land where the window was.
#[tokio::test]
async fn a_click_by_a_screenshot_of_a_window_that_moved_is_refused() {
    let server = server().await;
    let mut computer = ComputerServiceClient::new(server.channel.clone());
    let click = click_by_screenshot(&mut computer, None).await;
    server.calls.lock().unwrap().windows_moved_by = 40.0;
    let refused = computer.pointer(click).await.unwrap_err();
    assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
    assert!(server.calls.lock().unwrap().pointer.is_empty());
}

#[tokio::test]
async fn pointer_converts_coordinate_spaces_and_reports_delivery() {
    let server = server().await;
    let mut computer = ComputerServiceClient::new(server.channel.clone());
    let target = |space: CoordinateSpace, delivery: Delivery| InputTarget {
        window: Some(WindowRef {
            id: "w2".into(),
            epoch: 1,
        }),
        display_id: String::new(),
        delivery: delivery as i32,
        space: space as i32,
        screenshot_id: String::new(),
    };
    let click = |x: f64, y: f64| {
        Some(pointer_request::Action::Click(PointerClick {
            position: Some(Point { x, y }),
            button: 0,
            count: 1,
            modifiers: vec![],
        }))
    };
    let response = computer
        .pointer(PointerRequest {
            target: Some(target(CoordinateSpace::Normalized, Delivery::Background)),
            action: click(0.5, 0.5),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        response.report.unwrap().delivery,
        Delivery::Background as i32
    );
    computer
        .pointer(PointerRequest {
            target: Some(target(CoordinateSpace::Window, Delivery::Foreground)),
            action: click(10.0, 20.0),
        })
        .await
        .unwrap();
    // Screenshot pixel space: the window screenshot is 200x100 at scale 1.
    let shot = computer
        .screenshot(ScreenshotRequest {
            source: Some(cua_proto::env::v1::screenshot_request::Source::Window(
                WindowRef {
                    id: "w2".into(),
                    epoch: 1,
                },
            )),
            format: ImageFormat::Png as i32,
            max_dimension: 100,
            ..ScreenshotRequest::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(shot.image_size.unwrap().width, 100);
    assert_eq!(shot.native_size.unwrap().width, 200);
    assert!((shot.scale - 0.5).abs() < 1e-9);
    assert!(shot.image.starts_with(&[0x89, b'P', b'N', b'G']));
    let mut screenshot_target = target(CoordinateSpace::Screenshot, Delivery::Auto);
    screenshot_target.screenshot_id = shot.screenshot_id;
    computer
        .pointer(PointerRequest {
            target: Some(screenshot_target),
            action: click(50.0, 25.0),
        })
        .await
        .unwrap();
    let calls = server.calls.lock().unwrap();
    assert_eq!(calls.pointer[0].2, (400.0, 100.0));
    assert_eq!(calls.pointer[1].2, (310.0, 70.0));
    assert_eq!(calls.pointer[2].2, (400.0, 100.0));
    assert_eq!(calls.pointer[2].1, DeliveryRequest::Auto);
}

#[tokio::test]
async fn window_input_is_leased_per_principal() {
    let server = server().await;
    let mut computer = ComputerServiceClient::new(server.channel.clone());
    let press = |window: &str| KeyboardRequest {
        target: Some(InputTarget {
            window: Some(WindowRef {
                id: window.into(),
                epoch: 1,
            }),
            ..InputTarget::default()
        }),
        action: Some(keyboard_request::Action::Press(KeyboardPress {
            key: Some(KeyInput {
                key: Some(key_input::Key::Named(Key::Enter as i32)),
            }),
            modifiers: vec![Key::Control as i32],
            repeat: 1,
        })),
    };
    let alice = principal("alice", PrincipalKind::Human);
    let bob = principal("bob", PrincipalKind::Human);
    computer
        .keyboard(with_principal(press("w1"), &alice))
        .await
        .unwrap();
    // Bob may drive another window at the same time...
    computer
        .keyboard(with_principal(press("w2"), &bob))
        .await
        .unwrap();
    // ...but not Alice's.
    let refused = computer
        .keyboard(with_principal(press("w1"), &bob))
        .await
        .unwrap_err();
    assert_eq!(refused.code(), tonic::Code::Aborted);
    let calls = server.calls.lock().unwrap();
    assert_eq!(calls.keyboard.len(), 2);
    assert_eq!(
        calls.keyboard[0].1,
        KeyAction::Press {
            key: "return".into(),
            modifiers: vec!["ctrl".into()],
            repeat: 1
        }
    );
}

#[tokio::test]
async fn presence_clients_see_each_other_and_agent_input_publishes_an_agent_cursor() {
    let server = server().await;
    let mut alice_client = PresenceServiceClient::new(server.channel.clone());
    let mut bob_client = PresenceServiceClient::new(server.channel.clone());
    let mut alice = alice_client
        .join(JoinRequest {
            principal: Some(principal("alice", PrincipalKind::Human)),
            keepalive_interval: None,
            ..JoinRequest::default()
        })
        .await
        .unwrap()
        .into_inner();
    let alice_joined = match alice.next().await.unwrap().unwrap().event {
        Some(join_response::Event::Joined(joined)) => joined.participant.unwrap(),
        other => panic!("unexpected {other:?}"),
    };
    let mut bob = bob_client
        .join(JoinRequest {
            principal: Some(principal("bob", PrincipalKind::Human)),
            keepalive_interval: None,
            ..JoinRequest::default()
        })
        .await
        .unwrap()
        .into_inner();
    let roster = match bob.next().await.unwrap().unwrap().event {
        Some(join_response::Event::Joined(joined)) => joined.roster,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(roster.len(), 1);
    let bob_color = roster[0]
        .participant
        .as_ref()
        .unwrap()
        .principal
        .as_ref()
        .unwrap()
        .color
        .clone();
    assert!(bob_color.starts_with('#'));
    alice_client
        .update_cursor(UpdateCursorRequest {
            participant_id: alice_joined.participant_id.clone(),
            cursor: Some(CursorPosition {
                display_id: "0".into(),
                window: None,
                position: Some(Point { x: 0.1, y: 0.2 }),
                visible: true,
                ..CursorPosition::default()
            }),
        })
        .await
        .unwrap();
    let mut saw_alice = false;
    for _ in 0..10 {
        let event = tokio::time::timeout(Duration::from_secs(2), bob.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let Some(join_response::Event::CursorMoved(moved)) = event.event {
            assert_eq!(moved.participant_id, alice_joined.participant_id);
            saw_alice = true;
            break;
        }
    }
    assert!(saw_alice);
    // An agent principal driving ComputerService shows up as an agent cursor.
    let mut computer = ComputerServiceClient::new(server.channel.clone());
    computer
        .pointer(with_principal(
            PointerRequest {
                target: Some(InputTarget {
                    space: CoordinateSpace::Screen as i32,
                    ..InputTarget::default()
                }),
                action: Some(pointer_request::Action::Click(PointerClick {
                    position: Some(Point { x: 320.0, y: 240.0 }),
                    button: 0,
                    count: 1,
                    modifiers: vec![],
                })),
            },
            &principal("agent-7", PrincipalKind::Agent),
        ))
        .await
        .unwrap();
    let mut agent_joined = false;
    let mut agent_cursor = false;
    for _ in 0..20 {
        let Ok(Some(Ok(event))) = tokio::time::timeout(Duration::from_secs(2), bob.next()).await
        else {
            break;
        };
        match event.event {
            Some(join_response::Event::ParticipantJoined(participant)) => {
                agent_joined |= participant.principal.unwrap().kind == PrincipalKind::Agent as i32;
            }
            Some(join_response::Event::CursorMoved(moved))
                if moved.participant_id != alice_joined.participant_id =>
            {
                let position = moved.cursor.unwrap().position.unwrap();
                assert!((position.x - 0.5).abs() < 1e-9 && (position.y - 0.5).abs() < 1e-9);
                agent_cursor = true;
            }
            _ => {}
        }
        if agent_joined && agent_cursor {
            break;
        }
    }
    assert!(agent_joined && agent_cursor);
}

#[tokio::test]
async fn accessibility_find_then_act_and_stale_snapshots_are_refused() {
    let server = server().await;
    let mut a11y = AccessibilityServiceClient::new(server.channel.clone());
    let found = a11y
        .find(FindRequest {
            window: Some(WindowRef {
                id: "w1".into(),
                epoch: 1,
            }),
            query: Some(AccessibilityQuery {
                role: "button".into(),
                name: "Press Me".into(),
                ..AccessibilityQuery::default()
            }),
            max_results: 0,
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(found.nodes.len(), 1);
    assert_eq!(
        found.nodes[0].actions,
        vec![AccessibilityAction::Press as i32]
    );
    let element = ElementRef {
        snapshot_id: found.snapshot_id.clone(),
        element_id: found.nodes[0].element_id.clone(),
    };
    a11y.act(ActRequest {
        element: Some(element.clone()),
        action: AccessibilityAction::Press as i32,
        ..ActRequest::default()
    })
    .await
    .unwrap();
    assert_eq!(
        server.calls.lock().unwrap().a11y_acts,
        vec![("1".to_owned(), A11yActionKind::Press)]
    );
    a11y.get_tree(GetTreeRequest {
        window: Some(WindowRef {
            id: "w1".into(),
            epoch: 1,
        }),
        ..GetTreeRequest::default()
    })
    .await
    .unwrap();
    let stale = a11y
        .act(ActRequest {
            element: Some(element),
            action: AccessibilityAction::Press as i32,
            ..ActRequest::default()
        })
        .await
        .unwrap_err();
    assert_eq!(stale.code(), tonic::Code::FailedPrecondition);
}

#[tokio::test]
async fn windows_hide_phantom_and_system_windows_unless_asked_and_manage_windows() {
    let server = server().await;
    let mut windows = WindowsServiceClient::new(server.channel.clone());
    let listed = windows
        .list_windows(ListWindowsRequest { filter: None })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.windows.len(), 2);
    let all = windows
        .list_windows(ListWindowsRequest {
            filter: Some(WindowFilter {
                include_system: true,
                ..WindowFilter::default()
            }),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(all.windows.len(), 4);
    windows
        .minimize_window(MinimizeWindowRequest {
            window: Some(WindowRef {
                id: "w2".into(),
                epoch: 1,
            }),
        })
        .await
        .unwrap();
    let stale = windows
        .minimize_window(MinimizeWindowRequest {
            window: Some(WindowRef {
                id: "w2".into(),
                epoch: 9,
            }),
        })
        .await
        .unwrap_err();
    assert_eq!(stale.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        server.calls.lock().unwrap().window_actions,
        vec![("w2".to_owned(), WindowAction::Minimize)]
    );
    let _ = HashMap::<(), ()>::new();
}

#[tokio::test]
async fn v2_ticket_subprotocol_attaches_and_token_rotation_closes_with_4401() {
    ticket_subprotocol_attaches_and_token_rotation_closes_with_4401(
        cua_media_protocol::v2::WS_TICKET_SUBPROTOCOL_PREFIX,
    )
    .await;
}

#[tokio::test]
async fn legacy_rcdp_ticket_subprotocol_still_attaches() {
    ticket_subprotocol_attaches_and_token_rotation_closes_with_4401(
        cua_media_protocol::v2::LEGACY_WS_TICKET_SUBPROTOCOL_PREFIX,
    )
    .await;
}

#[tokio::test]
async fn ticket_subprotocol_without_wire_subprotocol_is_echoed() {
    for prefix in [
        cua_media_protocol::v2::WS_TICKET_SUBPROTOCOL_PREFIX,
        cua_media_protocol::v2::LEGACY_WS_TICKET_SUBPROTOCOL_PREFIX,
    ] {
        let server = server().await;
        let opened = StreamServiceClient::new(server.channel.clone())
            .open_media(OpenMediaRequest {
                target: Some(MediaTarget {
                    target: Some(media_target::Target::DisplayId("primary".into())),
                }),
                codecs: vec![MediaCodec::Bgra as i32],
                ..OpenMediaRequest::default()
            })
            .await
            .unwrap()
            .into_inner();
        use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
        let protocol = format!("{prefix}{}", opened.ticket);
        let mut request = format!("ws://{}/media", server.address)
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("sec-websocket-protocol", protocol.parse().unwrap());
        let (_socket, response) = tokio_tungstenite::connect_async(request).await.unwrap();
        assert_eq!(
            response.headers().get("sec-websocket-protocol").unwrap(),
            protocol.as_str()
        );
        // A wrong ticket in either form is refused during the upgrade.
        let mut request = format!("ws://{}/media", server.address)
            .into_client_request()
            .unwrap();
        request.headers_mut().insert(
            "sec-websocket-protocol",
            format!("rcdp.v2, {prefix}not-a-ticket").parse().unwrap(),
        );
        match tokio_tungstenite::connect_async(request).await {
            Err(tungstenite::Error::Http(response)) => assert_eq!(response.status(), 401),
            other => panic!("expected 401, got {:?}", other.map(|(_, r)| r.status())),
        }
    }
}

async fn ticket_subprotocol_attaches_and_token_rotation_closes_with_4401(prefix: &str) {
    let server = server().await;
    let mut stream = StreamServiceClient::new(server.channel.clone());
    let opened = stream
        .open_media(OpenMediaRequest {
            target: Some(MediaTarget {
                target: Some(media_target::Target::DisplayId("primary".into())),
            }),
            codecs: vec![MediaCodec::Bgra as i32],
            ..OpenMediaRequest::default()
        })
        .await
        .unwrap()
        .into_inner();
    // Header-free form from MEDIA.md: `rcdp.v2` + `<prefix><ticket>`.
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
    let mut request = format!("ws://{}/media", server.address)
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "sec-websocket-protocol",
        format!("rcdp.v2, {prefix}{}", opened.ticket)
            .parse()
            .unwrap(),
    );
    let (mut socket, response) = tokio_tungstenite::connect_async(request).await.unwrap();
    assert_eq!(
        response.headers().get("sec-websocket-protocol").unwrap(),
        "rcdp.v2"
    );
    let hello = read_until(&mut socket, 1, |message| match message {
        tungstenite::Message::Text(text) => Some(decode_server_text(text).unwrap()),
        _ => None,
    })
    .await;
    assert!(matches!(hello, ServerMessage::Hello(_)));
    server.ctx.notify_token_rotated();
    let code = read_until(&mut socket, 64, |message| match message {
        tungstenite::Message::Close(Some(frame)) => Some(u16::from(frame.code)),
        _ => None,
    })
    .await;
    assert_eq!(code, 4401);
}

// ---------------------------------------------------------------- QUIC media

async fn quic_connect(port: u16, pin: &str) -> Result<quinn::Connection, String> {
    let pin = cua_media_transport::quic::parse_sha256(pin).ok_or("bad pin")?;
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap())
        .map_err(|error| error.to_string())?;
    endpoint.set_default_client_config(cua_media_transport::quic::client_config(pin)?);
    let connecting = endpoint
        .connect(
            SocketAddr::from(([127, 0, 0, 1], port)),
            "cua-spacesd.local",
        )
        .map_err(|error| error.to_string())?;
    tokio::time::timeout(Duration::from_secs(5), connecting)
        .await
        .map_err(|_| "connect timeout".to_string())?
        .map_err(|error| error.to_string())
}

async fn quic_send(send: &mut quinn::SendStream, message: &cua_media_protocol::v2::ClientMessage) {
    let text = cua_media_protocol::v2::encode_client_text(message);
    cua_media_transport::quic::write_message(send, text.as_bytes())
        .await
        .unwrap();
}

async fn quic_read_control(receive: &mut quinn::RecvStream) -> ServerMessage {
    let bytes = tokio::time::timeout(
        Duration::from_secs(5),
        cua_media_transport::quic::read_message(receive),
    )
    .await
    .expect("control message within 5 s")
    .unwrap()
    .expect("stream open");
    decode_server_text(&String::from_utf8(bytes).unwrap()).unwrap()
}

/// Tiny deterministic PRNG for the simulated loss.
fn next_random(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

#[tokio::test]
async fn a_new_machine_gets_a_new_quic_certificate_and_the_old_pin_stops_working() {
    let server = server().await;
    let quic = server
        .provider
        .start_quic("127.0.0.1:0".parse().unwrap())
        .unwrap();
    let old_pin = quic.certificate_sha256.clone();
    assert!(quic_connect(quic.port, &old_pin).await.is_ok());

    // What Init{new_machine} (and a first token after a snapshot) signals.
    server.ctx.first_token_installed();
    let mut stream = StreamServiceClient::new(server.channel.clone());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let new_pin = loop {
        let opened = stream
            .open_media(OpenMediaRequest {
                target: Some(MediaTarget {
                    target: Some(media_target::Target::DisplayId("primary".into())),
                }),
                codecs: vec![MediaCodec::Bgra as i32],
                prefer_quic: true,
                ..OpenMediaRequest::default()
            })
            .await
            .unwrap()
            .into_inner();
        let pin = opened.quic.expect("QUIC still offered").certificate_sha256;
        if pin != old_pin {
            break pin;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "certificate never renewed"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(
        quic_connect(quic.port, &old_pin).await.is_err(),
        "the snapshot's certificate is no longer served"
    );
    assert!(quic_connect(quic.port, &new_pin).await.is_ok());
}

#[tokio::test]
async fn quic_media_pins_the_certificate_requires_a_ticket_and_recovers_from_datagram_loss_with_a_keyframe(
) {
    use cua_media_protocol::v2::{close_code, ClientMessage};
    let server = server().await;
    let quic = server
        .provider
        .start_quic("127.0.0.1:0".parse().unwrap())
        .unwrap();
    let mut stream = StreamServiceClient::new(server.channel.clone());
    let opened = stream
        .open_media(OpenMediaRequest {
            target: Some(MediaTarget {
                target: Some(media_target::Target::DisplayId("primary".into())),
            }),
            codecs: vec![MediaCodec::Bgra as i32],
            prefer_quic: true,
            ..OpenMediaRequest::default()
        })
        .await
        .unwrap()
        .into_inner();
    let endpoint = opened
        .quic
        .clone()
        .expect("QUIC endpoint offered when prefer_quic");
    assert_eq!(endpoint.port, u32::from(quic.port));
    assert_eq!(endpoint.certificate_sha256, quic.certificate_sha256);

    // A wrong pin fails the handshake.
    assert!(quic_connect(quic.port, &"00".repeat(32)).await.is_err());

    // A bad ticket closes with the QUIC mirror of 4401.
    let connection = quic_connect(quic.port, &endpoint.certificate_sha256)
        .await
        .unwrap();
    let (mut send, _receive) = connection.open_bi().await.unwrap();
    quic_send(
        &mut send,
        &ClientMessage::Ticket {
            ticket: "nope".into(),
        },
    )
    .await;
    let reason = tokio::time::timeout(Duration::from_secs(5), connection.closed())
        .await
        .unwrap();
    match reason {
        quinn::ConnectionError::ApplicationClosed(close) => {
            assert_eq!(
                close.error_code.into_inner(),
                u64::from(close_code::quic_error(close_code::TICKET_INVALID))
            );
        }
        other => panic!("expected application close, got {other:?}"),
    }

    // The real ticket: server-first greeting on the reliable stream, video in RVD2 datagrams.
    let connection = quic_connect(quic.port, &endpoint.certificate_sha256)
        .await
        .unwrap();
    let (mut send, mut receive) = connection.open_bi().await.unwrap();
    quic_send(
        &mut send,
        &ClientMessage::Ticket {
            ticket: opened.ticket.clone(),
        },
    )
    .await;
    assert!(
        matches!(quic_read_control(&mut receive).await, ServerMessage::Hello(ref hello) if hello.selected_version == 2)
    );
    let session_id = match quic_read_control(&mut receive).await {
        ServerMessage::SessionOpened(session) => {
            assert_eq!(session.session_id.0, opened.media_session_id);
            session.session_id
        }
        other => panic!("unexpected {other:?}"),
    };
    // Drain the reliable stream in the background (bounded by the connection lifetime).
    tokio::spawn(async move {
        for _ in 0..10_000 {
            if cua_media_transport::quic::read_message(&mut receive)
                .await
                .ok()
                .flatten()
                .is_none()
            {
                return;
            }
        }
    });

    // Deltas stream continuously while the client drops ~8% of datagrams.
    let capture = server.capture.clone();
    let emitter = tokio::spawn(async move {
        for _ in 0..500 {
            capture.emit_frame(false);
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    });
    let mut reassembler = cua_media_transport::VideoDatagramReassembler::default();
    let mut random = 0x9e37_79b9_7f4a_7c15u64;
    let (mut first_keyframe, mut losses, mut dropped_datagrams, mut recovered) =
        (false, 0u64, 0u64, false);
    let mut keyframe_requests = 0u32;
    for _ in 0..20_000 {
        let datagram = tokio::time::timeout(Duration::from_secs(5), connection.read_datagram())
            .await
            .expect("datagram within 5 s")
            .unwrap();
        // Simulated loss only after the attach keyframe arrived.
        if first_keyframe && next_random(&mut random) % 100 < 8 {
            dropped_datagrams += 1;
            continue;
        }
        let update = reassembler
            .push(&datagram, std::time::Instant::now())
            .unwrap();
        if update.dropped_incomplete > 0 {
            losses += update.dropped_incomplete;
            if keyframe_requests < 50 {
                keyframe_requests += 1;
                quic_send(
                    &mut send,
                    &ClientMessage::RequestKeyframe {
                        session_id: session_id.clone(),
                    },
                )
                .await;
            }
        }
        let Some(packet) = update.packet else {
            continue;
        };
        let (header, payload) = cua_media_transport::decode_packet(&packet).unwrap();
        let cua_media_protocol::WireHeader::Video(descriptor) = header else {
            panic!("datagrams carry only video here")
        };
        assert_eq!(payload.len(), 64 * 48 * 4);
        if !first_keyframe {
            assert!(descriptor.keyframe, "attach starts with a keyframe");
            first_keyframe = true;
        } else if descriptor.keyframe && losses > 0 {
            recovered = true;
            break;
        }
    }
    emitter.abort();
    assert!(first_keyframe);
    assert!(
        dropped_datagrams > 0 && losses > 0,
        "loss was simulated ({dropped_datagrams} datagrams, {losses} packets)"
    );
    assert!(recovered, "a keyframe arrived after the loss");

    // CloseMedia closes the QUIC connection with the mirror of 4404.
    stream
        .close_media(CloseMediaRequest {
            media_session_id: opened.media_session_id.clone(),
        })
        .await
        .unwrap();
    match tokio::time::timeout(Duration::from_secs(5), connection.closed())
        .await
        .unwrap()
    {
        quinn::ConnectionError::ApplicationClosed(close) => {
            assert_eq!(
                close.error_code.into_inner(),
                u64::from(close_code::quic_error(close_code::SESSION_CLOSED))
            );
        }
        other => panic!("expected application close, got {other:?}"),
    }
    quic.close();
}

#[tokio::test]
async fn health_reports_the_desktop_component() {
    use cua_proto::env::v1::HealthStatus;
    use cua_spacesd_server::ServiceProvider as _;
    let server = server().await;
    let components = server.provider.health();
    let desktop = components
        .iter()
        .find(|c| c.name == "desktop")
        .expect("a desktop component");
    assert_eq!(desktop.status, HealthStatus::Serving as i32);
    assert!(desktop.detail.is_empty());

    let starting = super::desktop_component(Err("no window manager is running yet".into()));
    assert_eq!(starting.name, "desktop");
    assert_eq!(starting.status, HealthStatus::NotServing as i32);
    assert_eq!(starting.detail, "no window manager is running yet");
}

// ------------------------------------------------ presence v5 (shapes)

/// A hit-test-only backend over the fake 640x480 display: the left half is a
/// text field, the right half a link. Never moves anything.
struct HitTestOnly;

impl cua_driver_core::pointer_shape::PointerShapeBackend for HitTestOnly {
    fn names(&self) -> cua_driver_core::pointer_shape::BackendNames {
        cua_driver_core::pointer_shape::BackendNames {
            hit_test: "fake",
            system: "",
            probe: "",
        }
    }
    fn hit_test(&self, x: f64, _y: f64) -> Option<cua_driver_core::pointer_shape::HitTest> {
        use cua_driver_core::cursor_shape::SystemCursorShape;
        Some(cua_driver_core::pointer_shape::HitTest {
            shape: if x < 320.0 {
                SystemCursorShape::Text
            } else {
                SystemCursorShape::Pointer
            },
            role: "fake".into(),
            window: None,
            element: None,
        })
    }
    fn pointer_position(&self) -> Option<(f64, f64)> {
        None
    }
    fn warp_pointer(&self, _x: f64, _y: f64) -> bool {
        false
    }
    fn limitation(&self) -> Option<String> {
        Some("fake backend".into())
    }
}

/// Events of a Join stream until `pick` matches, bounded by count and time.
async fn next_matching<T>(
    stream: &mut tonic::Streaming<cua_proto::env::v1::JoinResponse>,
    limit: usize,
    mut pick: impl FnMut(&join_response::Event) -> Option<T>,
) -> Option<T> {
    for _ in 0..limit {
        let Ok(Some(Ok(event))) = tokio::time::timeout(Duration::from_secs(3), stream.next()).await
        else {
            return None;
        };
        if let Some(found) = event.event.as_ref().and_then(&mut pick) {
            return Some(found);
        }
    }
    None
}

#[tokio::test]
async fn presence_shapes_are_negotiated_and_old_clients_are_untouched() {
    use cua_proto::env::v1::{CursorShape, CursorShapeSource, LeaveReason};
    use cua_spacesd_server::ServiceProvider as _;
    let server = server().await;
    let feature = |provider: &DesktopServiceProvider| {
        provider
            .capabilities()
            .into_iter()
            .find(|feature| feature.name == "presence.cursor_shape")
            .unwrap()
    };
    assert!(
        !feature(&server.provider).supported,
        "no backend, no shapes"
    );
    server.provider.with_pointer_shapes(Arc::new(HitTestOnly));
    let shapes = feature(&server.provider);
    assert!(shapes.supported);
    assert_eq!(shapes.attributes["hit_test"], "fake");
    assert_eq!(shapes.attributes["probe"], "none");
    assert_eq!(shapes.limitation, "fake backend");

    let mut old_client = PresenceServiceClient::new(server.channel.clone());
    let mut new_client = PresenceServiceClient::new(server.channel.clone());
    let mut old = old_client
        .join(JoinRequest {
            principal: Some(principal("old", PrincipalKind::Human)),
            ..JoinRequest::default()
        })
        .await
        .unwrap()
        .into_inner();
    let old_me = next_matching(&mut old, 1, |e| match e {
        join_response::Event::Joined(joined) => joined.participant.clone(),
        _ => None,
    })
    .await
    .unwrap();
    let mut new = new_client
        .join(JoinRequest {
            principal: Some(principal("new", PrincipalKind::Human)),
            cursor_shapes: true,
            cursor_batches: true,
            roster_interval: Some(cua_proto::wkt::Duration {
                seconds: 1,
                nanos: 0,
            }),
            ..JoinRequest::default()
        })
        .await
        .unwrap()
        .into_inner();
    let new_me = next_matching(&mut new, 1, |e| match e {
        join_response::Event::Joined(joined) => {
            assert!(joined.datagrams.is_none(), "not requested");
            joined.participant.clone()
        }
        _ => None,
    })
    .await
    .unwrap();
    // The new client's own cursor gets a shape (sent to itself).
    new_client
        .update_cursor(UpdateCursorRequest {
            participant_id: new_me.participant_id.clone(),
            cursor: Some(CursorPosition {
                display_id: "0".into(),
                position: Some(Point { x: 0.25, y: 0.5 }),
                visible: true,
                ..CursorPosition::default()
            }),
        })
        .await
        .unwrap();
    let own = next_matching(&mut new, 20, |e| match e {
        join_response::Event::CursorShapeChanged(changed)
            if changed.participant_id == new_me.participant_id =>
        {
            Some(changed.clone())
        }
        _ => None,
    })
    .await
    .expect("own shape");
    assert_eq!(own.shape, CursorShape::Text as i32);
    assert_eq!(own.source, CursorShapeSource::HitTest as i32);
    // The old client moves; the new client sees it shaped, in a batch.
    old_client
        .update_cursor(UpdateCursorRequest {
            participant_id: old_me.participant_id.clone(),
            cursor: Some(CursorPosition {
                display_id: "0".into(),
                position: Some(Point { x: 0.75, y: 0.5 }),
                visible: true,
                ..CursorPosition::default()
            }),
        })
        .await
        .unwrap();
    // Moves go out on the next tick; the shape follows when the prober has
    // it (in `CursorShapeChanged`, and in every later move).
    let (mut batched, mut shaped) = (false, false);
    next_matching(&mut new, 40, |e| {
        match e {
            join_response::Event::CursorBatch(batch) => {
                batched |= batch
                    .moves
                    .iter()
                    .any(|m| m.participant_id == old_me.participant_id);
            }
            join_response::Event::CursorShapeChanged(changed)
                if changed.participant_id == old_me.participant_id =>
            {
                shaped |= changed.shape == CursorShape::Pointer as i32;
            }
            join_response::Event::CursorMoved(_) => panic!("batched clients get no singles"),
            _ => {}
        }
        (batched && shaped).then_some(())
    })
    .await
    .expect("the old client's move in a batch, and its shape");
    let beat = next_matching(&mut new, 60, |e| match e {
        join_response::Event::RosterHeartbeat(beat) => Some(beat.clone()),
        _ => None,
    })
    .await
    .expect("a heartbeat within the interval");
    assert!(beat.participant_ids.contains(&old_me.participant_id));
    // The old client never sees shapes or the new events.
    let new_cursor = next_matching(&mut old, 20, |e| match e {
        join_response::Event::CursorMoved(moved) => moved.cursor.clone(),
        join_response::Event::CursorShapeChanged(_)
        | join_response::Event::CursorBatch(_)
        | join_response::Event::RosterHeartbeat(_) => panic!("old client got {e:?}"),
        _ => None,
    })
    .await
    .expect("the new client's cursor");
    assert_eq!(new_cursor.shape, 0);
    // The old client goes away: an explicit leave with a reason.
    drop(old);
    let left = next_matching(&mut new, 60, |e| match e {
        join_response::Event::ParticipantLeft(left)
            if left.participant_id == old_me.participant_id =>
        {
            Some(left.reason)
        }
        _ => None,
    })
    .await;
    assert_eq!(left, Some(LeaveReason::Disconnected as i32));
}

#[tokio::test]
async fn an_agent_run_ending_removes_its_cursor() {
    use cua_proto::env::v1::LeaveReason;
    let server = server().await;
    server.provider.install_agent_cursor_hook();
    let mut client = PresenceServiceClient::new(server.channel.clone());
    let mut events = client
        .join(JoinRequest {
            principal: Some(principal("watcher", PrincipalKind::Human)),
            ..JoinRequest::default()
        })
        .await
        .unwrap()
        .into_inner();
    let run = "agent-run-presence-e2e-41c9";
    server.provider.presence().agent_cursor(
        &format!("cua-driver:{run}"),
        "Agent",
        "0",
        None,
        (0.5, 0.5),
    );
    let agent = next_matching(&mut events, 10, |e| match e {
        join_response::Event::ParticipantJoined(p) => Some(p.participant_id.clone()),
        _ => None,
    })
    .await
    .unwrap();
    cua_driver_core::session::end_session(run);
    let left = next_matching(&mut events, 20, |e| match e {
        join_response::Event::ParticipantLeft(left) if left.participant_id == agent => {
            Some(left.reason)
        }
        _ => None,
    })
    .await;
    assert_eq!(left, Some(LeaveReason::RunEnded as i32));
}

#[tokio::test]
async fn join_with_datagrams_hands_out_the_quic_channel() {
    let server = server().await;
    let quic = server
        .provider
        .start_quic("127.0.0.1:0".parse().unwrap())
        .unwrap();
    let mut client = PresenceServiceClient::new(server.channel.clone());
    let mut events = client
        .join(JoinRequest {
            principal: Some(principal("dg", PrincipalKind::Human)),
            cursor_datagrams: true,
            ..JoinRequest::default()
        })
        .await
        .unwrap()
        .into_inner();
    let datagrams = next_matching(&mut events, 1, |e| match e {
        join_response::Event::Joined(joined) => joined.datagrams.clone(),
        _ => None,
    })
    .await
    .expect("datagram channel offered");
    let endpoint = datagrams.endpoint.unwrap();
    assert_eq!(endpoint.port, u32::from(quic.port));
    assert_eq!(endpoint.alpn, "cua-presence/1");
    assert_eq!(endpoint.certificate_sha256, quic.certificate_sha256);
    assert!(!datagrams.ticket.is_empty());
    // The ticket works on the real listener (the media ALPN still does too).
    let mut client_endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    client_endpoint.set_default_client_config(
        cua_media_transport::quic::client_config_with_alpn(
            cua_media_transport::quic::parse_sha256(&endpoint.certificate_sha256).unwrap(),
            b"cua-presence/1",
        )
        .unwrap(),
    );
    let connection = client_endpoint
        .connect(quic.local_addr().unwrap(), "cua-spacesd.local")
        .unwrap()
        .await
        .unwrap();
    let (mut send, mut receive) = connection.open_bi().await.unwrap();
    let mut line = serde_json::to_vec(
        &cua_media_protocol::presence::PresenceControl::PresenceTicket {
            ticket: datagrams.ticket,
        },
    )
    .unwrap();
    line.push(b'\n');
    send.write_all(&line).await.unwrap();
    let mut buffer = vec![0u8; 4096];
    let read = tokio::time::timeout(Duration::from_secs(5), receive.read(&mut buffer))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let text = String::from_utf8_lossy(&buffer[..read]);
    assert!(text.starts_with(r#"{"type":"slots""#), "{text}");
    connection.close(0u32.into(), b"");
    quic.close();
}

/// Regression (Omarchy): a human clicking through a media stream showed a
/// second cursor named "CUA agent". The viewer's media input must be
/// attributed to its own presence participant, and the driver's cursor
/// moves for that input must never publish an agent participant.
#[tokio::test]
async fn human_media_input_is_attributed_to_the_viewer_and_never_an_agent() {
    let server = server().await;
    let mut client = PresenceServiceClient::new(server.channel.clone());
    let mut dana_events = client
        .join(JoinRequest {
            principal: Some(Principal {
                id: "user:dana@example.com".into(),
                display_name: "Dana".into(),
                color: String::new(),
                kind: PrincipalKind::Human as i32,
            }),
            ..JoinRequest::default()
        })
        .await
        .unwrap()
        .into_inner();
    let dana = match dana_events.next().await.unwrap().unwrap().event {
        Some(join_response::Event::Joined(joined)) => joined.participant.unwrap(),
        other => panic!("unexpected {other:?}"),
    };
    let mut watcher = client
        .join(JoinRequest {
            principal: Some(principal("watcher", PrincipalKind::Human)),
            ..JoinRequest::default()
        })
        .await
        .unwrap()
        .into_inner();
    next_matching(&mut watcher, 4, |e| match e {
        join_response::Event::Joined(_) => Some(()),
        _ => None,
    })
    .await
    .unwrap();

    // The viewer names its participant when it opens the stream; the
    // connection itself carries no principal (the apps' local path).
    let mut stream = StreamServiceClient::new(server.channel.clone());
    let open = |participant: &str| OpenMediaRequest {
        target: Some(MediaTarget {
            target: Some(media_target::Target::DisplayId("primary".into())),
        }),
        codecs: vec![MediaCodec::Bgra as i32],
        policy: SessionPolicy::AllowActivation as i32,
        presence_participant_id: participant.into(),
        ..OpenMediaRequest::default()
    };
    let opened = stream
        .open_media(open(&dana.participant_id))
        .await
        .unwrap()
        .into_inner();
    let session = server
        .provider
        .state
        .media
        .session(&opened.media_session_id)
        .unwrap();
    assert_eq!(session.principal().id, "user:dana@example.com");
    assert_eq!(session.principal().name, "Dana");
    assert!(!session.principal().agent);
    // An unknown participant falls back to the connection's principal.
    let unknown = stream
        .open_media(open("p-nobody"))
        .await
        .unwrap()
        .into_inner();
    let unknown = server
        .provider
        .state
        .media
        .session(&unknown.media_session_id)
        .unwrap();
    assert_eq!(unknown.principal().id, "anonymous");
    assert!(!unknown.principal().agent);

    // Dana's input runs in her human-origin driver session: the driver's
    // cursor moves for it publish nothing.
    let human = format!(
        "__cua_runtime_test:{}",
        crate::human_input_session("user:dana@example.com")
    );
    cua_driver_core::agent_cursor::set_input_origin(
        &human,
        cua_driver_core::agent_cursor::InputOrigin::Human,
    );
    let move_to = |cursor_id: &str| cua_driver_core::cursor_hook::CursorHookEvent {
        cursor_id: cursor_id.into(),
        x: 320.0,
        y: 240.0,
        pressed: true,
    };
    super::publish_driver_cursor(&server.provider.state, &move_to(&human));
    // An agent's driver session still shows as an agent, which also proves
    // the watcher would have seen a human-origin cursor had it published.
    super::publish_driver_cursor(&server.provider.state, &move_to("agent-run-human-cursor-7"));
    let joined = next_matching(&mut watcher, 10, |e| match e {
        join_response::Event::ParticipantJoined(p) => Some(p.principal.clone().unwrap()),
        _ => None,
    })
    .await
    .unwrap();
    assert_eq!(joined.kind, PrincipalKind::Agent as i32);
    assert_eq!(joined.id, "cua-driver:agent-run-human-cursor-7");
    let agents = server
        .provider
        .presence()
        .principals()
        .into_iter()
        .filter(|principal| principal.kind == PrincipalKind::Agent as i32)
        .map(|principal| principal.id)
        .collect::<Vec<_>>();
    assert_eq!(
        agents,
        vec!["cua-driver:agent-run-human-cursor-7".to_owned()]
    );
    cua_driver_core::agent_cursor::forget_input_origin(&human);
}

/// A caller the server authenticated cannot attribute its media input to
/// someone else's presence participant.
#[test]
fn an_authenticated_caller_cannot_borrow_another_participant() {
    let hub = super::presence::PresenceHub::new();
    let (alice, _, _receiver) = hub.join(principal("alice", PrincipalKind::Human));
    let bob = principal("bob", PrincipalKind::Human);
    let resolve = |authenticated: Option<&Principal>| {
        super::stream::viewer_principal(
            &hub,
            Some(bob.clone()),
            authenticated,
            &alice.participant_id,
        )
        .unwrap()
        .id
    };
    assert_eq!(resolve(None), "alice");
    assert_eq!(resolve(Some(&bob)), "bob");
    assert_eq!(
        resolve(Some(&principal("alice", PrincipalKind::Human))),
        "alice"
    );
}

#[tokio::test]
async fn clipboard_generation_tracks_a_guest_copy_before_the_first_read() {
    use cua_proto::env::v1::{ClipboardContent, GetClipboardRequest, SetClipboardRequest};

    let server = server().await;
    let mut computer = ComputerServiceClient::new(server.channel.clone());
    for flavor in ["text", "image", "files"] {
        let data = |value: &str| match flavor {
            "text" => ClipboardData {
                text: Some(value.into()),
                ..Default::default()
            },
            "image" => ClipboardData {
                image_png: Some(value.as_bytes().into()),
                ..Default::default()
            },
            _ => ClipboardData {
                files: vec![std::env::temp_dir()
                    .join(value)
                    .to_string_lossy()
                    .into_owned()],
                ..Default::default()
            },
        };
        let a = data("A");
        let set = computer
            .set_clipboard(SetClipboardRequest {
                content: Some(ClipboardContent {
                    text: a.text,
                    file_paths: a.files,
                    image_png: a.image_png,
                }),
            })
            .await
            .unwrap()
            .into_inner();
        // Change the backend directly, before any GetClipboard has sampled A.
        let b = data("B");
        server.calls.lock().unwrap().clipboard = b.clone();
        let first = computer
            .get_clipboard(GetClipboardRequest {})
            .await
            .unwrap()
            .into_inner();
        let second = computer
            .get_clipboard(GetClipboardRequest {})
            .await
            .unwrap()
            .into_inner();
        assert!(first.generation > set.generation, "{flavor}");
        assert_eq!(second.generation, first.generation, "{flavor}");
        let content = first.content.unwrap();
        assert_eq!(content.text, b.text);
        assert_eq!(content.file_paths, b.files);
        assert_eq!(content.image_png, b.image_png);
    }
}

#[tokio::test]
async fn clipboard_generation_is_stable_after_a_write_and_isolated_per_backend() {
    use cua_proto::env::v1::{ClipboardContent, GetClipboardRequest, SetClipboardRequest};

    let first = server().await;
    let second = server().await;
    let mut one = ComputerServiceClient::new(first.channel.clone());
    let mut two = ComputerServiceClient::new(second.channel.clone());
    let set = one
        .set_clipboard(SetClipboardRequest {
            content: Some(ClipboardContent {
                text: Some("A".into()),
                ..Default::default()
            }),
        })
        .await
        .unwrap()
        .into_inner();
    let read = one
        .get_clipboard(GetClipboardRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(read.generation, set.generation);
    second.calls.lock().unwrap().clipboard.text = Some("unrelated".into());
    two.get_clipboard(GetClipboardRequest {}).await.unwrap();
    let again = one
        .get_clipboard(GetClipboardRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(again.generation, set.generation);
    assert_eq!(again.content.unwrap().text.as_deref(), Some("A"));
}

#[tokio::test]
async fn clipboard_parallel_writes_keep_content_and_generation_together() {
    use cua_proto::env::v1::{ClipboardContent, GetClipboardRequest, SetClipboardRequest};

    let server = server().await;
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..8 {
        let mut computer = ComputerServiceClient::new(server.channel.clone());
        tasks.spawn(async move {
            let text = format!("write-{i}");
            let response = computer
                .set_clipboard(SetClipboardRequest {
                    content: Some(ClipboardContent {
                        text: Some(text.clone()),
                        ..Default::default()
                    }),
                })
                .await
                .unwrap()
                .into_inner();
            (response.generation, text)
        });
    }
    let mut writes = Vec::new();
    while let Some(result) = tasks.join_next().await {
        writes.push(result.unwrap());
    }
    writes.sort();
    for pair in writes.windows(2) {
        assert_eq!(pair[0].0 + 1, pair[1].0);
    }
    let last = writes.last().unwrap();
    let response = ComputerServiceClient::new(server.channel.clone())
        .get_clipboard(GetClipboardRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.generation, last.0);
    assert_eq!(response.content.unwrap().text.as_ref(), Some(&last.1));
}

#[tokio::test]
async fn clipboard_failed_set_preserves_generation_and_hash() {
    use super::computer::Computer;
    use cua_proto::env::v1::{
        computer_service_server::ComputerService, ClipboardContent, GetClipboardRequest,
        SetClipboardRequest,
    };
    use cua_spacesd_server::{CallerIdentity, ViewerGrant};
    use tonic::{Code, Request};

    let server = server().await;
    let service = Computer(server.provider.state.clone());

    let set_text = |text: &str| {
        Request::new(SetClipboardRequest {
            content: Some(ClipboardContent {
                text: Some(text.into()),
                ..Default::default()
            }),
        })
    };
    let denied_viewer = || CallerIdentity {
        viewer: Some(Arc::new(ViewerGrant {
            clipboard: false,
            ..Default::default()
        })),
        ..Default::default()
    };

    // Baseline write "A" without a subsequent GetClipboard so clearing `hash`
    // would suppress the later guest-copy bump.
    let initial = service
        .set_clipboard(set_text("A"))
        .await
        .unwrap()
        .into_inner();

    server.calls.lock().unwrap().clipboard_on_set = Some(Arc::new(|_| {
        Err(ProviderError::new(
            ProviderErrorCode::DeliveryFailed,
            "backend write failed",
        ))
    }));
    let err = service.set_clipboard(set_text("B")).await.unwrap_err();
    assert_eq!(err.code(), Code::Internal);
    server.calls.lock().unwrap().clipboard_on_set = None;

    let too_long = "x".repeat(1024 * 1024 + 1);
    assert_eq!(
        service
            .set_clipboard(set_text(&too_long))
            .await
            .unwrap_err()
            .code(),
        Code::InvalidArgument
    );

    assert_eq!(
        service
            .set_clipboard(Request::new(SetClipboardRequest {
                content: Some(ClipboardContent {
                    image_png: Some(vec![0u8; MAX_CLIPBOARD_IMAGE_BYTES + 1]),
                    ..Default::default()
                }),
            }))
            .await
            .unwrap_err()
            .code(),
        Code::InvalidArgument
    );

    assert_eq!(
        service
            .set_clipboard(Request::new(SetClipboardRequest {
                content: Some(ClipboardContent {
                    file_paths: vec!["relative/path.txt".into()],
                    ..Default::default()
                }),
            }))
            .await
            .unwrap_err()
            .code(),
        Code::InvalidArgument
    );

    let mut denied_set = set_text("B");
    denied_set.extensions_mut().insert(denied_viewer());
    assert_eq!(
        service.set_clipboard(denied_set).await.unwrap_err().code(),
        Code::PermissionDenied
    );

    let mut denied_get = Request::new(GetClipboardRequest {});
    denied_get.extensions_mut().insert(denied_viewer());
    assert_eq!(
        service.get_clipboard(denied_get).await.unwrap_err().code(),
        Code::PermissionDenied
    );

    // A guest copy to "B" must advance the generation from `initial`, proving
    // none of the failed writes cleared the tracked hash to `None` or replaced
    // it with "B".
    server.calls.lock().unwrap().clipboard.text = Some("B".into());
    let after_guest = service
        .get_clipboard(Request::new(GetClipboardRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(after_guest.generation, initial.generation + 1);
    assert_eq!(after_guest.content.unwrap().text.as_deref(), Some("B"));

    // Also verify a failed write neither bumps generation nor overwrites hash
    // when the backend content stays unchanged.
    let second = service
        .set_clipboard(set_text("C"))
        .await
        .unwrap()
        .into_inner();
    server.calls.lock().unwrap().clipboard_on_set = Some(Arc::new(|_| {
        Err(ProviderError::new(
            ProviderErrorCode::DeliveryFailed,
            "still failing",
        ))
    }));
    assert_eq!(
        service
            .set_clipboard(set_text("D"))
            .await
            .unwrap_err()
            .code(),
        Code::Internal
    );
    server.calls.lock().unwrap().clipboard_on_set = None;
    let unchanged = service
        .get_clipboard(Request::new(GetClipboardRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(unchanged.generation, second.generation);
    assert_eq!(unchanged.content.unwrap().text.as_deref(), Some("C"));
}

#[tokio::test]
async fn clipboard_clear_and_repeat_identical_writes_track_generation() {
    use cua_proto::env::v1::{ClipboardContent, GetClipboardRequest, SetClipboardRequest};

    let server = server().await;
    let mut computer = ComputerServiceClient::new(server.channel.clone());

    let set_text = |text: Option<&str>| SetClipboardRequest {
        content: text.map(|value| ClipboardContent {
            text: Some(value.into()),
            ..Default::default()
        }),
    };

    let first = computer
        .set_clipboard(set_text(Some("A")))
        .await
        .unwrap()
        .into_inner();
    // Repeat identical write without an intervening guest copy.
    let repeat_same = computer
        .set_clipboard(set_text(Some("A")))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(repeat_same.generation, first.generation + 1);
    let read = computer
        .get_clipboard(GetClipboardRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(read.generation, repeat_same.generation);
    assert_eq!(read.content.unwrap().text.as_deref(), Some("A"));

    // Repeat identical write after an unobserved guest copy to "B".
    server.calls.lock().unwrap().clipboard.text = Some("B".into());
    let repeat_after_guest = computer
        .set_clipboard(set_text(Some("A")))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(repeat_after_guest.generation, repeat_same.generation + 1);
    let read_after = computer
        .get_clipboard(GetClipboardRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(read_after.generation, repeat_after_guest.generation);
    assert_eq!(read_after.content.unwrap().text.as_deref(), Some("A"));

    // Clear with `None` content.
    let cleared = computer
        .set_clipboard(set_text(None))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(cleared.generation, repeat_after_guest.generation + 1);
    let empty = computer
        .get_clipboard(GetClipboardRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(empty.generation, cleared.generation);
    let empty_content = empty.content.unwrap();
    assert_eq!(empty_content.text, None);
    assert!(empty_content.file_paths.is_empty());
    assert_eq!(empty_content.image_png, None);

    // Copying the prior value "A" back after clearing must bump generation.
    server.calls.lock().unwrap().clipboard.text = Some("A".into());
    let restored = computer
        .get_clipboard(GetClipboardRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(restored.generation, cleared.generation + 1);

    // Set explicit empty string `Some("")`.
    let blank = computer
        .set_clipboard(set_text(Some("")))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(blank.generation, restored.generation + 1);
    let blank_read = computer
        .get_clipboard(GetClipboardRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(blank_read.generation, blank.generation);
    assert_eq!(blank_read.content.unwrap().text.as_deref(), Some(""));

    // Copying "A" back after `Some("")` must bump generation.
    server.calls.lock().unwrap().clipboard.text = Some("A".into());
    let restored_again = computer
        .get_clipboard(GetClipboardRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(restored_again.generation, blank.generation + 1);
}

#[tokio::test]
async fn clipboard_tool_backend_canonicalizes_cleared_empty_text() {
    use super::computer::Computer;
    use super::tool_backend::{
        DriverTools, NativeCatalog, NativeWindow, TextClipboard, ToolBackend,
    };
    use cua_proto::env::v1::{
        computer_service_server::ComputerService, ClipboardContent, GetClipboardRequest,
        SetClipboardRequest,
    };
    use serde_json::Value;
    use tonic::{Code, Request};

    struct NoTools;
    impl DriverTools for NoTools {
        fn invoke(&self, _: &str, _: Value) -> Result<Value, String> {
            Err("unused".into())
        }
        fn has(&self, _: &str) -> bool {
            false
        }
    }

    struct EmptyCatalog;
    impl NativeCatalog for EmptyCatalog {
        fn windows(&self) -> Result<Vec<NativeWindow>, ProviderError> {
            Ok(Vec::new())
        }
    }

    // Mirrors `WlClipboard`: `set_text("")` runs `wl-copy --clear`, so `get_text()`
    // subsequently returns `None`.
    struct ClearingClipboard(Arc<Mutex<Option<String>>>);
    impl TextClipboard for ClearingClipboard {
        fn get_text(&self) -> Result<Option<String>, String> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn set_text(&self, text: &str) -> Result<Option<String>, String> {
            let stored = (!text.is_empty()).then(|| text.to_owned());
            *self.0.lock().unwrap() = stored.clone();
            Ok(stored)
        }
    }

    let backing = Arc::new(Mutex::new(None));
    let backend = ToolBackend::new(
        Arc::new(NoTools),
        Arc::new(EmptyCatalog),
        fake_media_providers(1.0),
        None,
        "Linux Wayland",
    )
    .with_text_clipboard(Arc::new(ClearingClipboard(backing.clone())));
    let ctx = ServerContext::new(ServerConfig::default(), None);
    let provider = DesktopServiceProvider::new(Arc::new(backend), ctx);
    let service = Computer(provider.state);

    let set_a = service
        .set_clipboard(Request::new(SetClipboardRequest {
            content: Some(ClipboardContent {
                text: Some("A".into()),
                ..Default::default()
            }),
        }))
        .await
        .unwrap()
        .into_inner();
    let clear_empty = service
        .set_clipboard(Request::new(SetClipboardRequest {
            content: Some(ClipboardContent {
                text: Some(String::new()),
                ..Default::default()
            }),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(clear_empty.generation, set_a.generation + 1);
    let read = service
        .get_clipboard(Request::new(GetClipboardRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(read.generation, clear_empty.generation);
    assert_eq!(read.content.unwrap().text, None);

    let clear_none = service
        .set_clipboard(Request::new(SetClipboardRequest { content: None }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(clear_none.generation, clear_empty.generation + 1);
    let read_none = service
        .get_clipboard(Request::new(GetClipboardRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(read_none.generation, clear_none.generation);
    assert_eq!(read_none.content.unwrap().text, None);

    // Non-text write is rejected without bumping or losing state.
    assert_eq!(
        service
            .set_clipboard(Request::new(SetClipboardRequest {
                content: Some(ClipboardContent {
                    image_png: Some(vec![1, 2, 3]),
                    ..Default::default()
                }),
            }))
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
    *backing.lock().unwrap() = Some("B".into());
    let after_guest = service
        .get_clipboard(Request::new(GetClipboardRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(after_guest.generation, clear_none.generation + 1);
    assert_eq!(after_guest.content.unwrap().text.as_deref(), Some("B"));
}

#[tokio::test]
async fn clipboard_canonicalized_png_write_keeps_generation_stable() {
    use cua_proto::env::v1::{ClipboardContent, GetClipboardRequest, SetClipboardRequest};
    use std::io::Cursor;

    let encode_rgb_png = |pixel: [u8; 3]| {
        let img = image::RgbImage::from_pixel(2, 2, image::Rgb(pixel));
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    };
    let canonicalize_png = |bytes: &[u8]| {
        let decoded = image::load_from_memory(bytes).unwrap();
        let mut out = Cursor::new(Vec::new());
        decoded
            .to_rgba8()
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        out.into_inner()
    };

    let raw_png = encode_rgb_png([255, 0, 0]);
    let canonical_png = canonicalize_png(&raw_png);
    assert_ne!(raw_png, canonical_png);
    assert_eq!(canonicalize_png(&canonical_png), canonical_png);

    let server = server().await;
    server.calls.lock().unwrap().clipboard_on_set = Some(Arc::new(move |mut data| {
        if let Some(png) = data.image_png {
            let encoded = canonicalize_png(&png);
            data.image_png = (encoded.len() <= MAX_CLIPBOARD_IMAGE_BYTES).then_some(encoded);
        }
        Ok(data)
    }));

    let mut computer = ComputerServiceClient::new(server.channel.clone());
    let set = computer
        .set_clipboard(SetClipboardRequest {
            content: Some(ClipboardContent {
                image_png: Some(raw_png),
                ..Default::default()
            }),
        })
        .await
        .unwrap()
        .into_inner();
    let first = computer
        .get_clipboard(GetClipboardRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(first.generation, set.generation);
    assert_eq!(first.content.unwrap().image_png, Some(canonical_png));

    let other_png = canonicalize_png(&encode_rgb_png([0, 255, 0]));
    server.calls.lock().unwrap().clipboard.image_png = Some(other_png.clone());
    let changed = computer
        .get_clipboard(GetClipboardRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(changed.generation, set.generation + 1);
    assert_eq!(changed.content.unwrap().image_png, Some(other_png));
}

#[tokio::test]
async fn clipboard_concurrent_get_cannot_overwrite_newer_set_hash() {
    use cua_proto::env::v1::{ClipboardContent, GetClipboardRequest, SetClipboardRequest};
    use std::sync::mpsc;

    let server = server().await;
    let mut computer = ComputerServiceClient::new(server.channel.clone());
    let initial = computer
        .set_clipboard(SetClipboardRequest {
            content: Some(ClipboardContent {
                text: Some("initial".into()),
                ..Default::default()
            }),
        })
        .await
        .unwrap()
        .into_inner();

    // Guest changes the clipboard before the slow GetClipboard starts.
    server.calls.lock().unwrap().clipboard.text = Some("stale".into());

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let gate = Arc::new(Mutex::new(Some((entered_tx, release_rx))));
    server.calls.lock().unwrap().clipboard_on_get = Some(Arc::new(move || {
        let Some((entered_tx, release_rx)) = gate.lock().unwrap().take() else {
            return;
        };
        let _ = entered_tx.send(());
        release_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("release slow clipboard_get");
    }));

    let set_entered = Arc::new(AtomicBool::new(false));
    let set_entered_hook = set_entered.clone();
    server.calls.lock().unwrap().clipboard_on_set = Some(Arc::new(move |data| {
        set_entered_hook.store(true, Ordering::SeqCst);
        Ok(data)
    }));

    let mut get_client = ComputerServiceClient::new(server.channel.clone());
    let get_task = tokio::spawn(async move {
        get_client
            .get_clipboard(GetClipboardRequest {})
            .await
            .unwrap()
            .into_inner()
    });
    tokio::time::timeout(Duration::from_secs(5), entered_rx)
        .await
        .expect("clipboard_get started")
        .expect("entered channel open");

    let mut set_client = ComputerServiceClient::new(server.channel.clone());
    let set_task = tokio::spawn(async move {
        set_client
            .set_clipboard(SetClipboardRequest {
                content: Some(ClipboardContent {
                    text: Some("newer".into()),
                    ..Default::default()
                }),
            })
            .await
            .unwrap()
            .into_inner()
    });

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !set_entered.load(Ordering::SeqCst),
        "SetClipboard must serialize behind the in-flight GetClipboard"
    );

    release_tx.send(()).unwrap();
    let get_response = get_task.await.unwrap();
    let set_response = set_task.await.unwrap();

    assert!(set_entered.load(Ordering::SeqCst));
    assert_eq!(get_response.content.unwrap().text.as_deref(), Some("stale"));
    assert_eq!(get_response.generation, initial.generation + 1);
    assert_eq!(set_response.generation, get_response.generation + 1);

    let after = computer
        .get_clipboard(GetClipboardRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(after.generation, set_response.generation);
    assert_eq!(after.content.unwrap().text.as_deref(), Some("newer"));

    // If the slow GetClipboard had overwritten the hash with "stale", copying
    // "stale" back would fail to advance the generation.
    server.calls.lock().unwrap().clipboard.text = Some("stale".into());
    let reverted = computer
        .get_clipboard(GetClipboardRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(reverted.generation, set_response.generation + 1);
    assert_eq!(reverted.content.unwrap().text.as_deref(), Some("stale"));
}

#[tokio::test]
async fn clipboard_recovers_after_backend_panic_poisons_mutex() {
    use cua_proto::env::v1::{ClipboardContent, GetClipboardRequest, SetClipboardRequest};
    use tonic::Code;

    let server = server().await;
    let mut computer = ComputerServiceClient::new(server.channel.clone());
    let set = computer
        .set_clipboard(SetClipboardRequest {
            content: Some(ClipboardContent {
                text: Some("A".into()),
                ..Default::default()
            }),
        })
        .await
        .unwrap()
        .into_inner();

    server.calls.lock().unwrap().clipboard_on_set = Some(Arc::new(|_| {
        panic!("simulated clipboard backend panic");
    }));
    let err = computer
        .set_clipboard(SetClipboardRequest {
            content: Some(ClipboardContent {
                text: Some("B".into()),
                ..Default::default()
            }),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::Internal);
    assert!(server.provider.state.clipboard.is_poisoned());

    server.calls.lock().unwrap().clipboard_on_set = None;
    server.calls.lock().unwrap().clipboard.text = Some("C".into());
    // Recovery clears the cached hash, so the first read re-baselines cleanly.
    let rebased = computer
        .get_clipboard(GetClipboardRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(rebased.generation, set.generation);
    assert_eq!(rebased.content.unwrap().text.as_deref(), Some("C"));
    assert!(!server.provider.state.clipboard.is_poisoned());

    server.calls.lock().unwrap().clipboard.text = Some("D".into());
    let next = computer
        .get_clipboard(GetClipboardRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(next.generation, set.generation + 1);
    assert_eq!(next.content.unwrap().text.as_deref(), Some("D"));
}

// ------------------------------------------- hostile clients, hung desktops

/// A display that answers only once this is dropped, or gives up after 3 s.
struct Hang {
    _release: std::sync::mpsc::Sender<()>,
    reads: Arc<AtomicUsize>,
    expired: Arc<AtomicBool>,
}

fn hang_desktop(server: &Server) -> Hang {
    let (release, held) = std::sync::mpsc::channel::<()>();
    let held = Mutex::new(held);
    let hang = Hang {
        _release: release,
        reads: Arc::default(),
        expired: Arc::default(),
    };
    let (reads, expired) = (hang.reads.clone(), hang.expired.clone());
    server.calls.lock().unwrap().desktop_on_read = Some(Arc::new(move || {
        reads.fetch_add(1, Ordering::SeqCst);
        let wait = held.lock().unwrap().recv_timeout(Duration::from_secs(3));
        if wait == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
            expired.store(true, Ordering::SeqCst);
        }
        Ok(())
    }));
    hang
}

/// A display that stops answering may fail the calls that need it, but the
/// daemon's workers must stay free for everything else.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_hung_display_does_not_block_the_daemon() {
    use cua_proto::env::v1::{screenshot_request, GetWindowRequest};
    let server = server().await;
    let w1 = || WindowRef {
        id: "w1".into(),
        epoch: 0,
    };
    let target = move || {
        Some(InputTarget {
            window: Some(w1()),
            ..InputTarget::default()
        })
    };
    for call in 0..6 {
        let hang = hang_desktop(&server);
        let channel = server.channel.clone();
        let running = tokio::spawn(async move {
            let mut computer = ComputerServiceClient::new(channel.clone());
            let mut windows = WindowsServiceClient::new(channel.clone());
            let mut stream = StreamServiceClient::new(channel);
            match call {
                0 => windows
                    .get_window(GetWindowRequest { window: Some(w1()) })
                    .await
                    .map(drop),
                1 => computer
                    .screenshot(ScreenshotRequest::default())
                    .await
                    .map(drop),
                2 => computer
                    .screenshot(ScreenshotRequest {
                        source: Some(screenshot_request::Source::Window(w1())),
                        ..ScreenshotRequest::default()
                    })
                    .await
                    .map(drop),
                3 => computer
                    .pointer(PointerRequest {
                        target: target(),
                        action: Some(pointer_request::Action::Click(PointerClick::default())),
                    })
                    .await
                    .map(drop),
                4 => computer
                    .keyboard(KeyboardRequest {
                        target: target(),
                        action: Some(keyboard_request::Action::Type(
                            cua_proto::env::v1::KeyboardType {
                                text: "x".into(),
                                ..Default::default()
                            },
                        )),
                    })
                    .await
                    .map(drop),
                _ => stream
                    .open_media(OpenMediaRequest {
                        target: Some(MediaTarget {
                            target: Some(media_target::Target::Window(w1())),
                        }),
                        codecs: vec![MediaCodec::Bgra as i32],
                        ..OpenMediaRequest::default()
                    })
                    .await
                    .map(drop),
            }
        });
        for _ in 0..500 {
            if hang.reads.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(hang.reads.load(Ordering::SeqCst) > 0, "call {call} reads");
        // Another task runs while the display still hangs.
        tokio::spawn(async {}).await.unwrap();
        let blocked = hang.expired.load(Ordering::SeqCst);
        drop(hang);
        assert!(!blocked, "call {call} blocked the daemon");
        running.await.unwrap().unwrap();
    }
}

/// A sound server that notes the threads it is asked on.
struct ThreadNotingAudio(Arc<Mutex<Vec<std::thread::ThreadId>>>);

impl AudioProvider for ThreadNotingAudio {
    fn sources(&self) -> Vec<AudioSourceInfo> {
        self.0.lock().unwrap().push(std::thread::current().id());
        vec![AudioSourceInfo {
            source_id: "fixture".into(),
            kind: AudioSourceKind::Application,
            name: "Fixture".into(),
            pid: Some(100),
            available: true,
            limitation: None,
            desktop_fallback: false,
        }]
    }

    fn codecs(&self) -> Vec<cua_media_protocol::v2::AudioCodecName> {
        Vec::new()
    }

    fn start(
        &self,
        _: &AudioTrackConfig,
        _: Arc<dyn AudioFrameSink>,
    ) -> Result<Arc<dyn AudioTrackLease>, ProviderError> {
        Err(ProviderError::new(ProviderErrorCode::Unsupported, "fake"))
    }
}

/// The display and the sound server can hang, so what opens a stream with
/// sound asks them on a thread that may block, never on the daemon's worker.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn opening_a_stream_with_sound_reads_the_desktop_off_the_workers() {
    let worker = tokio::spawn(async { std::thread::current().id() })
        .await
        .unwrap();
    let (audio_reads, desktop_reads) = (Arc::default(), Arc::<Mutex<Vec<_>>>::default());
    let audio = ThreadNotingAudio(Arc::clone(&audio_reads));
    let server = server_with_audio(Some(Arc::new(audio))).await;
    let noted = desktop_reads.clone();
    server.calls.lock().unwrap().desktop_on_read = Some(Arc::new(move || {
        noted.lock().unwrap().push(std::thread::current().id());
        Ok(())
    }));
    let mut stream = StreamServiceClient::new(server.channel.clone());
    stream
        .list_targets(ListTargetsRequest {
            include_windows: true,
            ..ListTargetsRequest::default()
        })
        .await
        .unwrap();
    let listed = audio_reads.lock().unwrap().len();
    assert!(listed > 0);
    assert!(!audio_reads.lock().unwrap().contains(&worker), "listing");
    let before = desktop_reads.lock().unwrap().len();
    // Whether the fake sound can be streamed does not matter here.
    let _ = stream
        .open_media(OpenMediaRequest {
            target: Some(MediaTarget {
                target: Some(media_target::Target::Window(WindowRef {
                    id: "w1".into(),
                    epoch: 0,
                })),
            }),
            codecs: vec![MediaCodec::Bgra as i32],
            audio: Some(cua_proto::env::v1::AudioOptions {
                enabled: true,
                ..Default::default()
            }),
            ..OpenMediaRequest::default()
        })
        .await;
    assert!(audio_reads.lock().unwrap().len() > listed);
    // One read finds the window, one its process.
    assert!(desktop_reads.lock().unwrap().len() >= before + 2);
    assert!(!audio_reads.lock().unwrap().contains(&worker), "opening");
    assert!(!desktop_reads.lock().unwrap().contains(&worker), "opening");
}

/// Polling `Health` while the display hangs must not pile up threads.
#[tokio::test]
async fn health_checks_a_hung_display_once() {
    use cua_proto::env::v1::HealthStatus;
    use cua_spacesd_server::ServiceProvider as _;
    let server = server().await;
    let hang = hang_desktop(&server);
    std::thread::scope(|scope| {
        let polls: Vec<_> = (0..4)
            .map(|_| scope.spawn(|| server.provider.health()))
            .collect();
        for poll in polls {
            let desktop = poll.join().unwrap().remove(0);
            assert_eq!(desktop.status, HealthStatus::NotServing as i32);
        }
    });
    assert_eq!(hang.reads.load(Ordering::SeqCst), 1);
    drop(hang);
    for _ in 0..100 {
        if server.provider.health()[0].status == HealthStatus::Serving as i32 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("health did not recover");
}

/// A desktop that cannot be read for a moment has not closed its windows.
#[tokio::test]
async fn a_failed_read_does_not_report_windows_closed() {
    use cua_proto::env::v1::{watch_windows_response, WatchWindowsRequest};
    let server = server().await;
    let fail = |failing: bool| {
        server.calls.lock().unwrap().desktop_on_read = failing.then(|| {
            Arc::new(|| Err(ProviderError::new(ProviderErrorCode::Internal, "gone")))
                as DesktopReadHook
        });
    };
    let mut client = WindowsServiceClient::new(server.channel.clone());
    let mut events = client
        .watch_windows(WatchWindowsRequest::default())
        .await
        .unwrap()
        .into_inner();
    let first = events.next().await.unwrap().unwrap();
    assert!(matches!(
        first.event,
        Some(watch_windows_response::Event::Snapshot(snapshot)) if snapshot.windows.len() == 2
    ));
    fail(true);
    let event = tokio::time::timeout(Duration::from_millis(800), events.next()).await;
    assert!(event.is_err(), "{event:?}");
    fail(false);
    let event = tokio::time::timeout(Duration::from_millis(800), events.next()).await;
    assert!(event.is_err(), "{event:?}");

    fail(true);
    let first = match client.watch_windows(WatchWindowsRequest::default()).await {
        Ok(events) => events.into_inner().next().await.unwrap().map(drop),
        Err(status) => Err(status),
    };
    assert!(first.is_err(), "an unreadable desktop has no snapshot");
}

/// Coordinates that are not numbers, and endless drags, never reach the
/// pointer or the window manager.
#[tokio::test]
async fn impossible_input_is_refused() {
    use cua_proto::env::v1::{PointerDrag, SetWindowBoundsRequest};
    let server = server().await;
    let mut computer = ComputerServiceClient::new(server.channel.clone());
    let mut actions = Vec::new();
    for bad in [f64::NAN, f64::INFINITY] {
        actions.push(pointer_request::Action::Click(PointerClick {
            position: Some(Point { x: bad, y: 1.0 }),
            ..PointerClick::default()
        }));
    }
    actions.push(pointer_request::Action::Drag(PointerDrag {
        from: Some(Point { x: 1.0, y: 1.0 }),
        to: Some(Point { x: 2.0, y: 2.0 }),
        path: vec![Point { x: 1.0, y: 1.0 }; 100_000],
        ..PointerDrag::default()
    }));
    for action in actions {
        let status = computer
            .pointer(PointerRequest {
                target: None,
                action: Some(action),
            })
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
    }
    assert!(server.calls.lock().unwrap().pointer.is_empty());

    let mut windows = WindowsServiceClient::new(server.channel.clone());
    let bounds = |x: f64, width: f64| SetWindowBoundsRequest {
        window: Some(WindowRef {
            id: "w1".into(),
            epoch: 0,
        }),
        position: Some(Point { x, y: 0.0 }),
        width: Some(width),
        height: None,
    };
    for bad in [bounds(f64::NAN, 10.0), bounds(0.0, f64::NAN)] {
        let status = windows.set_window_bounds(bad).await.unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
    }
    windows.set_window_bounds(bounds(0.0, 10.0)).await.unwrap();
}

/// One participant's odd intervals must not take presence down for all.
#[tokio::test]
async fn extreme_presence_intervals_are_bounded() {
    let server = server().await;
    let mut client = PresenceServiceClient::new(server.channel.clone());
    let every = |seconds, nanos| Some(cua_proto::wkt::Duration { seconds, nanos });
    for (roster_interval, keepalive_interval) in [
        (every(i64::MAX, 0), None),
        (None, every(i64::MAX, 0)),
        (None, None),
    ] {
        let mut events = client
            .join(JoinRequest {
                roster_interval,
                keepalive_interval,
                ..JoinRequest::default()
            })
            .await
            .expect("joined")
            .into_inner();
        assert!(events.next().await.unwrap().is_ok());
    }

    let mut events = client
        .join(JoinRequest {
            keepalive_interval: every(0, 1),
            ..JoinRequest::default()
        })
        .await
        .unwrap()
        .into_inner();
    let mut keepalives = 0;
    let _ = tokio::time::timeout(Duration::from_millis(1500), async {
        while let Some(Ok(event)) = events.next().await {
            keepalives += usize::from(matches!(
                event.event,
                Some(join_response::Event::Keepalive(_))
            ));
        }
    })
    .await;
    assert!(keepalives <= 2, "{keepalives} keepalives in 1.5 s");
}

/// Everyone's participant id is in the roster; it is not a permission.
#[tokio::test]
async fn an_authenticated_caller_cannot_move_or_remove_another_participant() {
    use cua_proto::env::v1::presence_service_server::PresenceService as _;
    use cua_proto::env::v1::LeaveRequest;
    let server = server().await;
    let presence = super::presence::Presence(server.provider.state.clone());
    let (alice, _, _receiver) = server
        .provider
        .presence()
        .join(principal("alice", PrincipalKind::Human));
    fn by<T>(message: T, id: &str) -> tonic::Request<T> {
        let mut request = tonic::Request::new(message);
        request
            .extensions_mut()
            .insert(cua_spacesd_server::CallerIdentity {
                principal: Some(principal(id, PrincipalKind::Human)),
                asserted: true,
                ..Default::default()
            });
        request
    }
    let update = || UpdateCursorRequest {
        participant_id: alice.participant_id.clone(),
        cursor: Some(CursorPosition::default()),
    };
    let leave = || LeaveRequest {
        participant_id: alice.participant_id.clone(),
    };
    let denied = |status: tonic::Status| status.code() == tonic::Code::PermissionDenied;
    let moved = presence.update_cursor(by(update(), "bob")).await;
    assert!(moved.is_err_and(denied));
    let left = presence.leave(by(leave(), "bob")).await;
    assert!(left.is_err_and(denied));
    presence.update_cursor(by(update(), "alice")).await.unwrap();
    presence.leave(by(leave(), "alice")).await.unwrap();
}

/// A viewer that stops reading must give its place in the session back.
#[tokio::test]
async fn a_media_viewer_that_stops_reading_is_dropped() {
    let server = server().await;
    let opened = StreamServiceClient::new(server.channel.clone())
        .open_media(OpenMediaRequest {
            target: Some(MediaTarget {
                target: Some(media_target::Target::DisplayId("primary".into())),
            }),
            codecs: vec![MediaCodec::Bgra as i32],
            ..OpenMediaRequest::default()
        })
        .await
        .unwrap()
        .into_inner();
    let url = format!(
        "ws://{}{}?ticket={}",
        server.address,
        cua_proto::metadata::MEDIA_WS_PATH,
        opened.ticket
    );
    let (_unread, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    let session = server
        .provider
        .media_runtime()
        .session(&opened.media_session_id)
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut attached = false;
    while std::time::Instant::now() < deadline {
        attached |= session.viewer_count() == 1;
        if attached && session.viewer_count() == 0 {
            return;
        }
        server.capture.emit();
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("the viewer still holds its place (attached: {attached})");
}

/// A client that ends its stream but keeps the connection open is let go.
#[tokio::test]
async fn a_finished_quic_media_session_ends_its_connection() {
    let server = server().await;
    let quic = server
        .provider
        .start_quic("127.0.0.1:0".parse().unwrap())
        .unwrap();
    let opened = StreamServiceClient::new(server.channel.clone())
        .open_media(OpenMediaRequest {
            target: Some(MediaTarget {
                target: Some(media_target::Target::DisplayId("primary".into())),
            }),
            codecs: vec![MediaCodec::Bgra as i32],
            prefer_quic: true,
            ..OpenMediaRequest::default()
        })
        .await
        .unwrap()
        .into_inner();
    let connection = quic_connect(quic.port, &quic.certificate_sha256)
        .await
        .unwrap();
    let (mut send, mut receive) = connection.open_bi().await.unwrap();
    let ticket = opened.ticket;
    quic_send(
        &mut send,
        &cua_media_protocol::v2::ClientMessage::Ticket { ticket },
    )
    .await;
    quic_read_control(&mut receive).await;
    send.finish().unwrap();
    tokio::time::timeout(Duration::from_secs(5), connection.closed())
        .await
        .expect("the connection outlived its session");
}
