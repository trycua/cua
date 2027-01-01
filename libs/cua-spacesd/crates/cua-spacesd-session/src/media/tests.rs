// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Media plane tests with fake providers (no platform code, host-safe).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cua_media_protocol::v2::{
    AudioCodecName, AudioTrackStateKind, ClientMessage, ErrorCode, FrameAck, MediaTargetRef,
    ServerMessage,
};
use cua_media_protocol::{
    ActionCapability, ActionDeliveryGuarantee, InputKeyState, InteractiveInputBatch,
    InteractiveInputEvent, SessionPolicy, SurfaceGeometry, TargetEpoch, TargetGrant, TargetHandle,
    VideoCodec, WindowDescriptor, WindowGeometryControl, WindowLifecycleEvent, WindowSessionId,
};
use cua_media_transport::audio::decode_audio_packet;
use cua_spacesd_provider_api::*;

use super::audio::*;
use super::leases::InputLeases;
use super::*;

const KEYFRAME: &[u8] = &[
    0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 3,
];
const DELTA: &[u8] = &[0, 0, 0, 1, 0x41, 4];

#[derive(Default)]
struct FakeCapture {
    sinks: Mutex<Vec<Arc<dyn CaptureSink>>>,
    sink_ready: tokio::sync::Notify,
    keyframe_requests: AtomicU64,
    bitrate: AtomicU64,
    /// Last `set_paused` value (0 never called, 1 paused, 2 resumed).
    paused: AtomicU64,
    /// Runs inside the next `stop`, as a native capture drains its callbacks.
    on_stop: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Runs inside the next `start`, before it registers its sink.
    on_start: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Runs inside the next `request_keyframe`, which the session calls with
    /// its capture locked.
    on_keyframe: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// `start` fails, as for a window the system stopped sharing.
    refuses: std::sync::atomic::AtomicBool,
    /// Which of `sinks` were stopped.
    stopped: Mutex<Vec<usize>>,
}

impl FakeCapture {
    fn emit(&self, keyframe: bool, width: u32, height: u32, epoch: u64) {
        let sink = self.sinks.lock().unwrap().last().cloned();
        if let Some(sink) = sink {
            sink.on_event(CaptureEvent::Frame(OwnedFrame {
                bytes: Arc::from(if keyframe { KEYFRAME } else { DELTA }),
                format: PixelFormat::H264AnnexB,
                width_px: width,
                height_px: height,
                bytes_per_row: None,
                capture_timestamp_us: clock::now_us(),
                encode_duration_us: Some(100),
                codec_epoch: epoch,
                keyframe,
            }));
        }
    }

    fn event(&self, event: CaptureEvent) {
        let sink = self.sinks.lock().unwrap().last().cloned();
        if let Some(sink) = sink {
            sink.on_event(event);
        }
    }
}

struct FakeLease(Arc<FakeCapture>, usize);

impl CaptureLease for FakeLease {
    fn request_keyframe(&self) {
        self.0.keyframe_requests.fetch_add(1, Ordering::SeqCst);
        let on_keyframe = self.0.on_keyframe.lock().unwrap().take();
        if let Some(on_keyframe) = on_keyframe {
            on_keyframe();
        }
    }

    fn stop(&self) {
        self.0.stopped.lock().unwrap().push(self.1);
        let on_stop = self.0.on_stop.lock().unwrap().take();
        if let Some(on_stop) = on_stop {
            on_stop();
        }
    }

    fn set_target_bitrate_kbps(&self, kbps: u32) {
        self.0.bitrate.store(u64::from(kbps), Ordering::SeqCst);
    }

    fn set_paused(&self, paused: bool) {
        self.0
            .paused
            .store(if paused { 1 } else { 2 }, Ordering::SeqCst);
    }

    fn encoder_name(&self) -> Option<String> {
        Some("fake".into())
    }
}

struct CaptureProviderImpl(Arc<FakeCapture>);

impl CaptureProvider for CaptureProviderImpl {
    fn formats(&self, _: &ProviderTargetId) -> Result<Vec<PixelFormat>, ProviderError> {
        Ok(vec![PixelFormat::H264AnnexB, PixelFormat::Bgra8])
    }

    fn start(
        &self,
        _: &ProviderTargetId,
        _: &CaptureConfig,
        sink: Arc<dyn CaptureSink>,
    ) -> Result<Arc<dyn CaptureLease>, ProviderError> {
        let on_start = self.0.on_start.lock().unwrap().take();
        if let Some(on_start) = on_start {
            on_start();
        }
        if self.0.refuses.load(Ordering::SeqCst) {
            return Err(ProviderError::new(ProviderErrorCode::Internal, "refused"));
        }
        let index = {
            let mut sinks = self.0.sinks.lock().unwrap();
            sinks.push(sink);
            sinks.len() - 1
        };
        self.0.sink_ready.notify_waiters();
        Ok(Arc::new(FakeLease(self.0.clone(), index)))
    }
}

fn window_target() -> ProviderTarget {
    ProviderTarget {
        id: ProviderTargetId {
            key: BackendTargetKey::new("fake:window"),
            epoch: TargetEpoch(1),
        },
        descriptor: WindowDescriptor {
            window: TargetHandle("w1".into()),
            target_epoch: TargetEpoch(1),
            app_name: "Fixture".into(),
            title: "Fixture".into(),
            geometry: SurfaceGeometry {
                width_px: 320,
                height_px: 200,
                scale_factor: 1.0,
            },
            visible: true,
        },
        grant: Some(TargetGrant("g".into())),
    }
}

struct Targets;

impl TargetProvider for Targets {
    fn enumerate(&self, _: &TargetQuery) -> Result<Vec<ProviderTarget>, ProviderError> {
        Ok(vec![window_target()])
    }

    fn pick(&self, _: &PickTargetRequest) -> Result<ProviderTarget, ProviderError> {
        Ok(window_target())
    }

    fn restore(&self, _: &TargetGrant) -> Result<ProviderTarget, ProviderError> {
        Ok(window_target())
    }

    fn resolve(
        &self,
        handle: &TargetHandle,
        epoch: TargetEpoch,
    ) -> Result<ProviderTarget, ProviderError> {
        if handle.0 == "w1" && epoch == TargetEpoch(1) {
            Ok(window_target())
        } else {
            Err(ProviderError::new(ProviderErrorCode::StaleTarget, "stale"))
        }
    }
}

struct Displays;

impl DisplayProvider for Displays {
    fn displays(&self) -> Result<Vec<ProviderDisplay>, ProviderError> {
        Ok(vec![ProviderDisplay {
            id: "0".into(),
            name: "fake".into(),
            primary: true,
            bounds: (0.0, 0.0, 640.0, 480.0),
            native_width_px: 640,
            native_height_px: 480,
            scale_factor: 1.0,
            refresh_rate_hz: 0,
        }])
    }

    fn display_target(&self, display_id: &str) -> Result<ProviderTarget, ProviderError> {
        let mut target = window_target();
        target.id.key = BackendTargetKey::new(format!("display:{display_id}"));
        target.descriptor.window = TargetHandle(format!("display-{display_id}"));
        target.descriptor.geometry = SurfaceGeometry {
            width_px: 640,
            height_px: 480,
            scale_factor: 1.0,
        };
        Ok(target)
    }
}

/// Actions finish only when `finish` has permits.
struct Actions {
    finish: Arc<tokio::sync::Semaphore>,
    running: Arc<AtomicU64>,
}

impl ActionProvider for Actions {
    fn capabilities(&self, _: &ProviderTargetId) -> Result<Vec<ActionCapability>, ProviderError> {
        Ok(vec![ActionCapability {
            action: "click".into(),
            guarantee: ActionDeliveryGuarantee::Background,
        }])
    }

    fn perform<'a>(
        &'a self,
        _: &'a ProviderTargetId,
        _: ActionInvocation,
        _: SessionPolicy,
    ) -> ProviderFuture<'a, Result<ActionOutcome, ProviderError>> {
        self.running.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            drop(self.finish.acquire().await);
            self.running.fetch_sub(1, Ordering::SeqCst);
            Ok(ActionOutcome {
                delivered: true,
                detail: None,
            })
        })
    }
}

struct Accessibility;

impl AccessibilityProvider for Accessibility {
    fn snapshot<'a>(
        &'a self,
        _: &'a ProviderTargetId,
    ) -> ProviderFuture<'a, Result<AccessibilitySnapshot, ProviderError>> {
        Box::pin(async {
            Ok(AccessibilitySnapshot {
                snapshot_id: cua_media_protocol::AccessibilitySnapshotId(1),
                state: cua_media_protocol::Value::Null,
            })
        })
    }
}

struct Geometry;

impl WindowGeometryProvider for Geometry {
    fn supports(&self, _: &ProviderTargetId) -> Result<bool, ProviderError> {
        Ok(true)
    }

    fn resize<'a>(
        &'a self,
        _: &'a ProviderTargetId,
        width_points: u32,
        height_points: u32,
    ) -> ProviderFuture<'a, Result<AppliedWindowGeometry, ProviderError>> {
        Box::pin(async move {
            Ok(AppliedWindowGeometry {
                width_points,
                height_points,
            })
        })
    }
}

#[derive(Default)]
struct RecordingInput {
    batches: Mutex<Vec<InteractiveInputBatch>>,
    released: AtomicU64,
    /// How many batches were delivered before each `release_all`.
    released_after: Mutex<Vec<usize>>,
    /// Whose lease each `release_all` was for.
    released_by: Mutex<Vec<String>>,
    /// How long each dispatch takes (a tool-backed Hyprland lease on an
    /// emulated guest takes seconds).
    dispatch_ms: AtomicU64,
    /// Deliveries wait (up to 30 s) while this is set.
    stuck: AtomicBool,
}

struct InputLeaseImpl(Arc<RecordingInput>, String);

impl InteractiveInputLease for InputLeaseImpl {
    fn dispatch(
        &self,
        batch: &InteractiveInputBatch,
    ) -> Result<InteractiveInputOutcome, ProviderError> {
        std::thread::sleep(Duration::from_millis(
            self.0.dispatch_ms.load(Ordering::SeqCst),
        ));
        for _ in 0..30_000 {
            if !self.0.stuck.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        self.0.batches.lock().unwrap().push(batch.clone());
        Ok(InteractiveInputOutcome {
            through_sequence: batch.first_sequence + batch.events.len() as u64 - 1,
            event_count: batch.events.len(),
            dispatch_micros: 5,
        })
    }

    fn release_all(&self) {
        let delivered = self.0.batches.lock().unwrap().len();
        self.0.released_after.lock().unwrap().push(delivered);
        self.0.released_by.lock().unwrap().push(self.1.clone());
        self.0.released.fetch_add(1, Ordering::SeqCst);
    }
}

struct Inputs(Arc<RecordingInput>);

impl InteractiveInputProvider for Inputs {
    fn open(
        &self,
        _: &ProviderTargetId,
        policy: SessionPolicy,
    ) -> Result<Option<Arc<dyn InteractiveInputLease>>, ProviderError> {
        if policy == SessionPolicy::ViewOnly {
            return Ok(None);
        }
        Ok(Some(Arc::new(InputLeaseImpl(
            self.0.clone(),
            String::new(),
        ))))
    }

    fn open_as(
        &self,
        _: &ProviderTargetId,
        policy: SessionPolicy,
        owner: &cua_spacesd_provider_api::InputOwner,
    ) -> Result<Option<Arc<dyn InteractiveInputLease>>, ProviderError> {
        if policy == SessionPolicy::ViewOnly {
            return Ok(None);
        }
        Ok(Some(Arc::new(InputLeaseImpl(
            self.0.clone(),
            owner.id.clone(),
        ))))
    }
}

#[derive(Default)]
struct FakeAudio {
    sinks: Mutex<Vec<Arc<dyn AudioFrameSink>>>,
    /// `start` fails, as capture does with no reachable sound server.
    unavailable: std::sync::atomic::AtomicBool,
    /// Media times of the microphone packets that got through.
    heard: Arc<Mutex<Vec<u64>>>,
}

struct FakeMicrophone(Arc<Mutex<Vec<u64>>>);

impl AudioUplinkSink for FakeMicrophone {
    fn on_frame(&self, frame: AudioFrame) {
        self.0.lock().unwrap().push(frame.pts_us);
    }

    fn set_muted(&self, _: bool) {}

    fn close(&self) {}
}

struct FakeAudioLease;

impl AudioTrackLease for FakeAudioLease {
    fn stop(&self) {}
}

struct AudioProviderImpl(Arc<FakeAudio>);

impl AudioProvider for AudioProviderImpl {
    fn sources(&self) -> Vec<AudioSourceInfo> {
        vec![AudioSourceInfo {
            source_id: "desktop".into(),
            kind: AudioSourceKind::Desktop,
            name: "Desktop audio".into(),
            pid: None,
            available: true,
            limitation: None,
            desktop_fallback: false,
        }]
    }

    fn codecs(&self) -> Vec<AudioCodecName> {
        vec![AudioCodecName::PcmS16le]
    }

    fn start(
        &self,
        _: &AudioTrackConfig,
        sink: Arc<dyn AudioFrameSink>,
    ) -> Result<Arc<dyn AudioTrackLease>, ProviderError> {
        if self.0.unavailable.load(Ordering::Relaxed) {
            return Err(ProviderError::new(
                ProviderErrorCode::Internal,
                "audio: pa_simple_new(@DEFAULT_MONITOR@): Connection refused",
            ));
        }
        self.0.sinks.lock().unwrap().push(sink);
        Ok(Arc::new(FakeAudioLease))
    }

    fn open_uplink(
        &self,
        _: &AudioTrackConfig,
        _: &str,
    ) -> Result<Option<Arc<dyn AudioUplinkSink>>, ProviderError> {
        Ok(Some(Arc::new(FakeMicrophone(self.0.heard.clone()))))
    }
}

struct Fixture {
    runtime: Arc<MediaRuntime>,
    capture: Arc<FakeCapture>,
    input: Arc<RecordingInput>,
    audio: Arc<FakeAudio>,
    actions_finish: Arc<tokio::sync::Semaphore>,
    actions_running: Arc<AtomicU64>,
}

fn fixture() -> Fixture {
    fixture_with(InputLeases::default())
}

fn fixture_with(leases: InputLeases) -> Fixture {
    let capture = Arc::new(FakeCapture::default());
    let input = Arc::new(RecordingInput::default());
    let audio = Arc::new(FakeAudio::default());
    let actions_finish = Arc::new(tokio::sync::Semaphore::new(1));
    let actions_running = Arc::new(AtomicU64::new(0));
    let runtime = MediaRuntime::new(
        MediaProviders {
            targets: Arc::new(Targets),
            displays: Arc::new(Displays),
            captures: Arc::new(CaptureProviderImpl(capture.clone())),
            actions: Arc::new(Actions {
                finish: actions_finish.clone(),
                running: actions_running.clone(),
            }),
            accessibility: Arc::new(Accessibility),
            geometry: Arc::new(Geometry),
            inputs: Arc::new(Inputs(input.clone())),
            audio: Some(Arc::new(AudioProviderImpl(audio.clone()))),
        },
        Arc::new(leases),
    );
    Fixture {
        runtime,
        capture,
        input,
        audio,
        actions_finish,
        actions_running,
    }
}

fn params(target: MediaTargetSpec) -> OpenMediaParams {
    OpenMediaParams {
        target,
        codecs: vec![VideoCodec::H264],
        max_fps: 30,
        max_dimension: 0,
        bitrate_kbps: None,
        policy: SessionPolicy::BackgroundOnly,
        geometry_control: WindowGeometryControl::ObserveOnly,
        principal: MediaPrincipal {
            id: "alice".into(),
            name: "Alice".into(),
            color: "#ff0000".into(),
            agent: false,
        },
        disable_video: false,
        audio: None,
        quic: false,
        attach_deadline: tokio::time::Instant::now().into_std() + Duration::from_secs(60),
    }
}

fn window() -> MediaTargetSpec {
    MediaTargetSpec::Window {
        handle: TargetHandle("w1".into()),
        epoch: TargetEpoch(1),
    }
}

fn display() -> MediaTargetSpec {
    MediaTargetSpec::Display {
        display_id: "primary".into(),
    }
}

/// Open on a blocking thread (open waits for the first frame) while the
/// fake produces one. Waits on `sink_ready` instead of sleeping so paused-time
/// tests do not stall behind `spawn_blocking`'s auto-advance guard and loaded
/// runners cannot emit before capture registers its sink.
async fn open(fixture: &Fixture, params: OpenMediaParams) -> OpenedMedia {
    let runtime = fixture.runtime.clone();
    let capture = fixture.capture.clone();
    let before = capture.sinks.lock().unwrap().len();
    let opening = tokio::task::spawn_blocking(move || runtime.open(params));
    tokio::pin!(opening);
    loop {
        let notified = capture.sink_ready.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if capture.sinks.lock().unwrap().len() > before {
            break;
        }
        tokio::select! {
            result = &mut opening => return result.unwrap().unwrap(),
            () = notified => {}
        }
    }
    capture.emit(true, 640, 480, 1);
    let opened = opening.await.unwrap().unwrap();
    // Let the maintenance task spawned by `open` arm its interval at the
    // current instant before the caller advances virtual time.
    tokio::task::yield_now().await;
    opened
}

/// Hard bounds for draining a viewer: a runaway producer fails the test
/// instead of growing memory.
const MAX_DRAIN_ITEMS: usize = 10_000;
const MAX_DRAIN_BYTES: usize = 64 * 1024 * 1024;

fn drain(viewer: &Viewer) -> Vec<Outbound> {
    let mut items = Vec::new();
    let mut bytes = 0usize;
    for _ in 0..MAX_DRAIN_ITEMS {
        let Some(item) = viewer.try_next_outbound() else {
            return items;
        };
        bytes += match &item {
            Outbound::Video(packet) => packet.payload.len(),
            Outbound::Audio(packet) => packet.len(),
            _ => 64,
        };
        assert!(
            bytes <= MAX_DRAIN_BYTES,
            "drain exceeded {MAX_DRAIN_BYTES} bytes"
        );
        items.push(item);
    }
    panic!("drain exceeded {MAX_DRAIN_ITEMS} items: the viewer never ran dry");
}

fn videos(items: &[Outbound]) -> Vec<Arc<VideoPacket>> {
    items
        .iter()
        .filter_map(|item| match item {
            Outbound::Video(packet) => Some(packet.clone()),
            _ => None,
        })
        .collect()
}

/// At least `count` control replies, waiting (bounded) for the input
/// worker to deliver them.
async fn controls_eventually(viewer: &Viewer, count: usize) -> Vec<ServerMessage> {
    let mut replies = Vec::new();
    for _ in 0..200 {
        replies.extend(controls(&drain(viewer)));
        if replies.len() >= count {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    replies
}

fn controls(items: &[Outbound]) -> Vec<ServerMessage> {
    items
        .iter()
        .filter_map(|item| match item {
            Outbound::Control(message) => Some(message.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn display_session_greets_server_first_and_starts_on_a_keyframe() {
    let fixture = fixture();
    let opened = open(&fixture, params(display())).await;
    assert_eq!(
        opened.opened.target,
        MediaTargetRef::Display {
            display_id: "0".into()
        }
    );
    assert_eq!(opened.opened.geometry.width_px, 640);
    fixture.capture.emit(false, 640, 480, 1);
    let viewer = opened.session.attach().unwrap();
    let items = drain(&viewer);
    let control = controls(&items);
    assert!(matches!(control[0], ServerMessage::Hello(ref hello) if hello.selected_version == 2));
    assert!(
        matches!(control[1], ServerMessage::SessionOpened(ref opened) if opened.session_id.0 == opened.session_id.0)
    );
    // Control first, then video; the first video packet is a keyframe.
    let first_video = items
        .iter()
        .position(|item| matches!(item, Outbound::Video(_)))
        .unwrap();
    assert!(items[..first_video]
        .iter()
        .all(|item| matches!(item, Outbound::Control(_))));
    let video = videos(&items);
    assert!(video[0].keyframe);
    assert_eq!(video.len(), 2, "short GOP is replayed on attach");
    assert!(video[1].sequence() > video[0].sequence());
    // Sequences start at an arbitrary (non-zero, not one) value.
    assert!(video[0].sequence() > 1);
}

#[tokio::test]
async fn capture_pauses_with_no_socket_and_resumes_on_a_fresh_idr() {
    let fixture = fixture();
    let opened = open(&fixture, params(display())).await;
    fixture.capture.emit(true, 640, 480, 1);
    let viewer = opened.session.attach().unwrap();
    assert_eq!(
        fixture.capture.paused.load(Ordering::SeqCst),
        0,
        "a first attach does not resume"
    );
    drop(viewer);
    assert_eq!(
        fixture.capture.paused.load(Ordering::SeqCst),
        1,
        "the last socket left: paused"
    );
    let before = fixture.capture.keyframe_requests.load(Ordering::SeqCst);
    let again = opened.session.attach().unwrap();
    assert_eq!(
        fixture.capture.paused.load(Ordering::SeqCst),
        2,
        "resumed on attach"
    );
    assert!(
        fixture.capture.keyframe_requests.load(Ordering::SeqCst) > before,
        "a stale GOP is not replayed after a pause; a fresh IDR is asked for"
    );
    assert!(
        videos(&drain(&again)).is_empty(),
        "nothing stale before the new keyframe"
    );
}

// Keep the maintenance ticker and idle-refresh timestamps on the same virtual
// clock, independent of host load. Uses `sleep` (auto-advance) rather than a
// single `advance` jump so every 100 ms tick runs instead of being collapsed by
// `MissedTickBehavior::Skip`.
#[tokio::test(start_paused = true)]
async fn idle_session_refreshes_with_a_periodic_idr_and_active_one_does_not() {
    let fixture = fixture();
    fixture
        .runtime
        .set_idle_keyframe_interval(Some(Duration::from_millis(400)));
    let opened = open(&fixture, params(window())).await;
    let _viewer = opened.session.attach().unwrap();
    // Active: frames every 100 ms (t = 0..=700 ms), no idle refresh.
    let base = fixture.capture.keyframe_requests.load(Ordering::SeqCst);
    for _ in 0..8 {
        fixture.capture.emit(false, 640, 480, 1);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(opened.session.video.lock().unwrap().idle_keyframes, 0);
    // Idle from t = 800 ms to t = 1_850 ms (last frame at t = 700 ms):
    // refreshes fire at 1_100 ms and 1_500 ms; the third is due at 1_900 ms.
    tokio::time::sleep(Duration::from_millis(1_050)).await;
    let refreshes = opened.session.video.lock().unwrap().idle_keyframes;
    assert_eq!(refreshes, 2, "{refreshes} refreshes in 1.05 s at 400 ms");
    assert_eq!(
        fixture.capture.keyframe_requests.load(Ordering::SeqCst),
        base + refreshes
    );
}

#[tokio::test(start_paused = true)]
async fn idle_refresh_can_be_disabled() {
    let fixture = fixture();
    fixture.runtime.set_idle_keyframe_interval(None);
    let opened = open(&fixture, params(window())).await;
    let _viewer = opened.session.attach().unwrap();
    tokio::time::sleep(session::DEFAULT_IDLE_KEYFRAME_INTERVAL + Duration::from_secs(1)).await;
    assert_eq!(opened.session.video.lock().unwrap().idle_keyframes, 0);
}

#[tokio::test]
async fn late_viewer_without_cached_gop_gets_a_forced_idr_and_no_deltas_before_it() {
    let fixture = fixture();
    let opened = open(&fixture, params(window())).await;
    for _ in 0..200 {
        fixture.capture.emit(false, 640, 480, 1);
    }
    let before = fixture.capture.keyframe_requests.load(Ordering::SeqCst);
    let viewer = opened.session.attach().unwrap();
    assert!(fixture.capture.keyframe_requests.load(Ordering::SeqCst) > before);
    fixture.capture.emit(false, 640, 480, 1);
    assert!(
        videos(&drain(&viewer)).is_empty(),
        "deltas before the IDR are discarded"
    );
    fixture.capture.emit(true, 640, 480, 1);
    let video = videos(&drain(&viewer));
    assert_eq!(video.len(), 1);
    assert!(video[0].keyframe);
}

#[tokio::test]
async fn slow_viewer_drops_to_next_keyframe_without_affecting_a_fast_viewer() {
    let fixture = fixture();
    let opened = open(&fixture, params(display())).await;
    let slow = opened.session.attach().unwrap();
    let fast = opened.session.attach().unwrap();
    drain(&slow);
    drain(&fast);
    // A 4 MiB budget: push big deltas without draining the slow viewer.
    let big = Arc::<[u8]>::from({
        let mut bytes = DELTA.to_vec();
        bytes.resize(512 * 1024, 7);
        bytes
    });
    let sink = fixture
        .capture
        .sinks
        .lock()
        .unwrap()
        .last()
        .cloned()
        .unwrap();
    let mut fast_received = 0;
    for _ in 0..12 {
        sink.on_event(CaptureEvent::Frame(OwnedFrame {
            bytes: big.clone(),
            format: PixelFormat::H264AnnexB,
            width_px: 640,
            height_px: 480,
            bytes_per_row: None,
            capture_timestamp_us: clock::now_us(),
            encode_duration_us: None,
            codec_epoch: 1,
            keyframe: false,
        }));
        fast_received += videos(&drain(&fast)).len();
    }
    assert_eq!(fast_received, 12);
    let stats = slow.stats();
    assert!(stats.frames_dropped > 0);
    assert!(videos(&drain(&slow)).len() < 12);
    fixture.capture.emit(false, 640, 480, 1);
    assert!(
        videos(&drain(&slow)).is_empty(),
        "slow viewer waits for a keyframe"
    );
    fixture.capture.emit(true, 640, 480, 1);
    let recovered = videos(&drain(&slow));
    assert!(recovered[0].keyframe);
}

#[tokio::test]
async fn resize_advances_the_geometry_epoch_before_the_new_frame() {
    let fixture = fixture();
    let opened = open(&fixture, params(display())).await;
    let viewer = opened.session.attach().unwrap();
    drain(&viewer);
    let epoch = opened.opened.geometry_epoch.0;
    fixture.capture.emit(true, 800, 600, 2);
    let items = drain(&viewer);
    let lifecycle = items
        .iter()
        .position(|item| {
            matches!(
                item,
                Outbound::Control(ServerMessage::Lifecycle {
                    event: WindowLifecycleEvent::GeometryChanged { .. },
                    ..
                })
            )
        })
        .unwrap();
    let frame = items
        .iter()
        .position(|item| matches!(item, Outbound::Video(_)))
        .unwrap();
    assert!(lifecycle < frame);
    let video = videos(&items);
    assert_eq!(video[0].descriptor.geometry_epoch.0, epoch + 1);
    assert!(video[0].keyframe);
    assert!(video[0].descriptor.codec_epoch.0 > opened.opened.codec_epoch.0);
    assert_eq!(opened.session.session_opened().geometry.width_px, 800);
}

fn key_batch(first_sequence: u64) -> ClientMessage {
    ClientMessage::InteractiveInput(InteractiveInputBatch {
        session_id: WindowSessionId(String::new()),
        first_sequence,
        events: vec![
            InteractiveInputEvent::Key {
                key: "a".into(),
                state: InputKeyState::Down,
                modifiers: vec![],
                repeat: false,
            },
            InteractiveInputEvent::Key {
                key: "a".into(),
                state: InputKeyState::Up,
                modifiers: vec![],
                repeat: false,
            },
        ],
    })
}

#[tokio::test]
async fn input_adopts_the_first_sequence_and_reports_gaps_with_the_expected_value() {
    let fixture = fixture();
    let opened = open(&fixture, params(window())).await;
    let mut viewer = opened.session.attach().unwrap();
    drain(&viewer);
    // Acknowledgements come from the input worker; wait for each so the
    // order below is the order of the batches (another test's delivery can
    // hold the process-wide input lock past the reply budget).
    let mut control = Vec::new();
    for first in [1000, 1002] {
        viewer.handle(key_batch(first)).await;
        control.extend(controls_eventually(&viewer, 1).await);
    }
    viewer.handle(key_batch(1010)).await;
    control.extend(controls(&drain(&viewer)));
    assert!(matches!(
        control[0],
        ServerMessage::InteractiveInputAcknowledgement(ref ack) if ack.delivered && ack.through_sequence == 1001
    ));
    assert!(matches!(
        control[1],
        ServerMessage::InteractiveInputAcknowledgement(ref ack) if ack.delivered && ack.through_sequence == 1003
    ));
    assert!(matches!(
        control[2],
        ServerMessage::Error {
            code: ErrorCode::InputSequenceGap,
            expected_sequence: Some(1004),
            ..
        }
    ));
    assert_eq!(fixture.input.batches.lock().unwrap().len(), 2);
    // A second socket adopts its own base.
    let mut other = opened.session.attach().unwrap();
    drain(&other);
    other.handle(key_batch(7)).await;
    assert!(matches!(
        controls_eventually(&other, 1).await[0],
        ServerMessage::InteractiveInputAcknowledgement(ref ack) if ack.delivered
    ));
}

/// A slow native delivery must not hold the socket: its frames, pings and
/// other replies keep flowing, and batches are still delivered and
/// acknowledged in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_input_delivery_does_not_block_the_socket_and_stays_ordered() {
    let fixture = fixture();
    fixture.input.dispatch_ms.store(1500, Ordering::SeqCst);
    let opened = open(&fixture, params(window())).await;
    let mut viewer = opened.session.attach().unwrap();
    drain(&viewer);
    let started = Instant::now();
    viewer.handle(key_batch(1)).await;
    viewer.handle(key_batch(3)).await;
    viewer
        .handle(ClientMessage::RequestKeyframe {
            session_id: WindowSessionId(String::new()),
        })
        .await;
    assert!(
        started.elapsed() < Duration::from_millis(1400),
        "handling waited for the delivery: {:?}",
        started.elapsed()
    );
    let mut replies = controls(&drain(&viewer));
    assert!(matches!(
        replies.first(),
        Some(ServerMessage::KeyframeRequested { .. })
    ));
    for _ in 0..100 {
        if replies
            .iter()
            .filter(|reply| matches!(reply, ServerMessage::InteractiveInputAcknowledgement(_)))
            .count()
            == 2
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        replies.extend(controls(&drain(&viewer)));
    }
    let acks: Vec<u64> = replies
        .iter()
        .filter_map(|reply| match reply {
            ServerMessage::InteractiveInputAcknowledgement(ack) if ack.delivered => {
                Some(ack.through_sequence)
            }
            _ => None,
        })
        .collect();
    assert_eq!(acks, vec![2, 4]);
    let delivered: Vec<u64> = fixture
        .input
        .batches
        .lock()
        .unwrap()
        .iter()
        .map(|batch| batch.first_sequence)
        .collect();
    assert_eq!(delivered, vec![1, 3]);
}

/// A delivery that is stuck fills the socket's queue. The batches past it are
/// refused at once, those before it are still delivered in order, and what
/// they left held is let go where the gap is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_past_a_full_queue_is_refused_and_held_keys_are_released() {
    const QUEUED: u64 = 64;
    let fixture = fixture();
    fixture.input.stuck.store(true, Ordering::SeqCst);
    let opened = open(&fixture, params(window())).await;
    let mut viewer = opened.session.attach().unwrap();
    drain(&viewer);
    // The first reaches the worker, the others wait behind it. `handle` gives
    // each some time to be delivered, which none will be.
    viewer.handle(key_batch(1)).await;
    let mut first = 3;
    for _ in 0..QUEUED {
        let queued = viewer.handle(key_batch(first));
        let waited = tokio::time::timeout(Duration::from_millis(1), queued).await;
        assert!(waited.is_err(), "batch {first} was answered");
        first += 2;
    }
    assert!(controls(&drain(&viewer)).is_empty());
    for _ in 0..3 {
        viewer.handle(key_batch(first)).await;
        let replies = controls(&drain(&viewer));
        let [ServerMessage::InteractiveInputAcknowledgement(ack)] = &replies[..] else {
            panic!("unexpected {replies:?}");
        };
        assert!(!ack.delivered);
        assert_eq!(ack.through_sequence, first + 1);
        assert_eq!(
            ack.error.as_ref().unwrap().code,
            cua_media_protocol::ActionErrorCode::RateLimited
        );
        first += 2;
    }

    fixture.input.stuck.store(false, Ordering::SeqCst);
    let mut acks = controls_eventually(&viewer, QUEUED as usize + 1).await;
    // There is room again, and no sequence gap.
    viewer.handle(key_batch(first)).await;
    acks.extend(controls_eventually(&viewer, 1).await);
    let delivered: Vec<u64> = acks
        .iter()
        .map(|reply| match reply {
            ServerMessage::InteractiveInputAcknowledgement(ack) if ack.delivered => {
                ack.through_sequence
            }
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    let mut expected: Vec<u64> = (1..=QUEUED + 1).map(|batch| batch * 2).collect();
    expected.push(first + 1);
    assert_eq!(delivered, expected);
    // Once, for the three batches refused in a row.
    assert_eq!(
        *fixture.input.released_after.lock().unwrap(),
        [QUEUED as usize + 1]
    );
}

#[tokio::test]
async fn a_second_principal_is_refused_while_the_window_lease_is_held() {
    let fixture = fixture();
    let alice = open(&fixture, params(window())).await;
    let mut bob_params = params(window());
    bob_params.principal.id = "bob".into();
    bob_params.principal.name = "Bob".into();
    let bob = open(&fixture, bob_params).await;
    let mut alice_viewer = alice.session.attach().unwrap();
    let mut bob_viewer = bob.session.attach().unwrap();
    drain(&alice_viewer);
    drain(&bob_viewer);
    alice_viewer.handle(key_batch(1)).await;
    bob_viewer.handle(key_batch(1)).await;
    let ack = controls(&drain(&bob_viewer));
    match &ack[0] {
        ServerMessage::InteractiveInputAcknowledgement(ack) => {
            assert!(!ack.delivered);
            let error = ack.error.as_ref().expect("undelivered acks carry an error");
            assert!(error.message.contains("Alice"));
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn view_only_sessions_refuse_input_with_an_error() {
    let fixture = fixture();
    let mut view_only = params(window());
    view_only.policy = SessionPolicy::ViewOnly;
    let opened = open(&fixture, view_only).await;
    let mut viewer = opened.session.attach().unwrap();
    drain(&viewer);
    viewer.handle(key_batch(1)).await;
    match &controls(&drain(&viewer))[0] {
        ServerMessage::InteractiveInputAcknowledgement(ack) => {
            assert!(!ack.delivered && ack.error.is_some())
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn v1_messages_get_unsupported_operation() {
    let fixture = fixture();
    let opened = open(&fixture, params(window())).await;
    let mut viewer = opened.session.attach().unwrap();
    drain(&viewer);
    viewer.handle(ClientMessage::Unsupported).await;
    viewer.handle(ClientMessage::Ping { nonce: 9 }).await;
    let control = controls(&drain(&viewer));
    assert!(matches!(
        control[0],
        ServerMessage::Error {
            code: ErrorCode::UnsupportedOperation,
            ..
        }
    ));
    assert!(matches!(control[1], ServerMessage::Pong { nonce: 9 }));
}

#[tokio::test]
async fn socket_limit_and_close_codes() {
    let fixture = fixture();
    let opened = open(&fixture, params(display())).await;
    let viewers: Vec<Viewer> = (0..8).map(|_| opened.session.attach().unwrap()).collect();
    assert_eq!(opened.session.attach().unwrap_err(), 4429);
    let id = opened.session.id().to_owned();
    assert!(fixture.runtime.close(&id, 4404));
    for viewer in &viewers {
        assert!(drain(viewer)
            .iter()
            .any(|item| matches!(item, Outbound::Close(4404))));
    }
    assert_eq!(opened.session.attach().unwrap_err(), 4404);
    assert!(fixture.runtime.session(&id).is_none());
}

#[tokio::test]
async fn target_closed_sends_lifecycle_then_4410() {
    let fixture = fixture();
    let opened = open(&fixture, params(window())).await;
    let viewer = opened.session.attach().unwrap();
    drain(&viewer);
    fixture
        .capture
        .event(CaptureEvent::TitleChanged("renamed".into()));
    fixture.capture.event(CaptureEvent::Closed);
    let items = drain(&viewer);
    let control = controls(&items);
    assert!(control.iter().any(|message| matches!(
        message,
        ServerMessage::Lifecycle {
            event: WindowLifecycleEvent::TitleChanged { .. },
            ..
        }
    )));
    assert!(control.iter().any(|message| matches!(
        message,
        ServerMessage::Lifecycle {
            event: WindowLifecycleEvent::Closed,
            ..
        }
    )));
    assert!(matches!(items.last(), Some(Outbound::Close(4410))));
}

#[tokio::test]
async fn acking_clients_are_held_to_an_ack_window() {
    let fixture = fixture();
    let opened = open(&fixture, params(display())).await;
    let mut viewer = opened.session.attach().unwrap();
    let first = videos(&drain(&viewer));
    viewer
        .handle(ClientMessage::FrameAck(FrameAck {
            session_id: WindowSessionId(String::new()),
            sequence: first[0].sequence(),
            decode_us: Some(100),
            decode_queue: None,
        }))
        .await;
    let mut sent = 0;
    for _ in 0..200 {
        fixture.capture.emit(false, 640, 480, 1);
        sent += videos(&drain(&viewer)).len();
    }
    assert!((8..200).contains(&sent), "sent {sent}");
    assert!(viewer.stats().frames_dropped > 0);
}

/// Emit deltas every 100 ms for `duration`, so the stream stays active and
/// idle refresh never fires.
async fn keep_streaming(fixture: &Fixture, duration: Duration) {
    let until = tokio::time::Instant::now() + duration;
    while tokio::time::Instant::now() < until {
        fixture.capture.emit(false, 640, 480, 1);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_viewer_dropped_by_the_ack_window_gets_a_keyframe_requested() {
    let fixture = fixture();
    fixture.runtime.set_idle_keyframe_interval(None);
    let opened = open(&fixture, params(display())).await;
    let mut viewer = opened.session.attach().unwrap();
    let first = videos(&drain(&viewer));
    viewer
        .handle(ClientMessage::FrameAck(FrameAck {
            session_id: WindowSessionId(String::new()),
            sequence: first[0].sequence(),
            decode_us: Some(100),
            decode_queue: None,
        }))
        .await;
    let mut last_sent = first[0].sequence();
    for _ in 0..200 {
        fixture.capture.emit(false, 640, 480, 1);
        if let Some(packet) = videos(&drain(&viewer)).last() {
            last_sent = packet.sequence();
        }
    }
    assert!(
        viewer.stats().frames_dropped > 0,
        "the ack window overflowed"
    );
    // The client catches up: everything it was sent is acknowledged.
    viewer
        .handle(ClientMessage::FrameAck(FrameAck {
            session_id: WindowSessionId(String::new()),
            sequence: last_sent,
            decode_us: Some(100),
            decode_queue: None,
        }))
        .await;
    let before = fixture.capture.keyframe_requests.load(Ordering::SeqCst);
    keep_streaming(&fixture, Duration::from_millis(1_500)).await;
    assert!(
        fixture.capture.keyframe_requests.load(Ordering::SeqCst) > before,
        "a viewer waiting for a keyframe asks the encoder for one"
    );
    fixture.capture.emit(true, 640, 480, 1);
    let recovered = videos(&drain(&viewer));
    assert!(recovered[0].keyframe);
}

#[tokio::test(start_paused = true)]
async fn a_rate_limited_keyframe_request_is_retried_while_a_viewer_waits() {
    let fixture = fixture();
    fixture.runtime.set_idle_keyframe_interval(None);
    let opened = open(&fixture, params(display())).await;
    let slow = opened.session.attach().unwrap();
    drain(&slow);
    let sink = fixture
        .capture
        .sinks
        .lock()
        .unwrap()
        .last()
        .cloned()
        .unwrap();
    let big = Arc::<[u8]>::from({
        let mut bytes = DELTA.to_vec();
        bytes.resize(512 * 1024, 7);
        bytes
    });
    let overflow = || {
        for _ in 0..12 {
            sink.on_event(CaptureEvent::Frame(OwnedFrame {
                bytes: big.clone(),
                format: PixelFormat::H264AnnexB,
                width_px: 640,
                height_px: 480,
                bytes_per_row: None,
                capture_timestamp_us: clock::now_us(),
                encode_duration_us: None,
                codec_epoch: 1,
                keyframe: false,
            }));
        }
    };
    // First overflow: answered by an IDR right away.
    overflow();
    fixture.capture.emit(true, 640, 480, 1);
    assert!(videos(&drain(&slow)).iter().any(|packet| packet.keyframe));
    // Second overflow inside the rate limit: the immediate request is
    // suppressed, so the session must ask again once the limit allows.
    overflow();
    let before = fixture.capture.keyframe_requests.load(Ordering::SeqCst);
    keep_streaming(&fixture, Duration::from_millis(1_500)).await;
    assert!(
        fixture.capture.keyframe_requests.load(Ordering::SeqCst) > before,
        "the suppressed request is retried"
    );
    fixture.capture.emit(true, 640, 480, 1);
    let recovered = videos(&drain(&slow));
    assert!(recovered[0].keyframe);
}

#[tokio::test(start_paused = true)]
async fn concurrent_limited_keyframe_requests_reach_the_encoder_once() {
    let fixture = fixture();
    let opened = open(&fixture, params(display())).await;
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    let before = fixture.capture.keyframe_requests.load(Ordering::SeqCst);
    let handle = tokio::runtime::Handle::current();
    let start = Arc::new(std::sync::Barrier::new(8));
    let callers: Vec<_> = (0..8)
        .map(|_| {
            let session = opened.session.clone();
            let handle = handle.clone();
            let start = start.clone();
            std::thread::spawn(move || {
                let _guard = handle.enter();
                start.wait();
                session.request_keyframe_limited();
            })
        })
        .collect();
    for caller in callers {
        caller.join().unwrap();
    }
    assert_eq!(
        fixture.capture.keyframe_requests.load(Ordering::SeqCst),
        before + 1
    );
}

fn desktop_audio(source_ids: Vec<String>) -> AudioRequest {
    AudioRequest {
        downlink: true,
        source_ids,
        config: AudioTrackConfig {
            source_id: String::new(),
            codec: AudioCodecName::PcmS16le,
            sample_rate_hz: 48_000,
            channels: 2,
            frame_ms: 20,
            bitrate_kbps: 0,
            fec: false,
            dtx: false,
            expected_loss_percent: 0,
        },
        uplink: None,
    }
}

#[tokio::test]
async fn video_opens_without_audio_when_the_default_source_cannot_start() {
    let fixture = fixture();
    fixture.audio.unavailable.store(true, Ordering::Relaxed);
    let mut with_audio = params(display());
    with_audio.audio = Some(desktop_audio(vec![]));
    let opened = open(&fixture, with_audio).await;
    assert!(opened.audio.as_ref().unwrap().tracks.is_empty());
    assert!(!opened.session.audio_enabled());
    let viewer = opened.session.attach().unwrap();
    fixture.capture.emit(true, 640, 480, 2);
    assert!(drain(&viewer)
        .iter()
        .any(|item| matches!(item, Outbound::Video(_))));

    // A source the client asked for by id still fails the open.
    let mut named = params(display());
    named.audio = Some(desktop_audio(vec!["desktop".into()]));
    let runtime = fixture.runtime.clone();
    let failed = tokio::task::spawn_blocking(move || runtime.open(named))
        .await
        .unwrap();
    assert!(matches!(failed, Err(MediaError::Provider(_))));

    // So does an audio-only session: without audio it has nothing to send.
    let mut audio_only = params(display());
    audio_only.disable_video = true;
    audio_only.audio = Some(desktop_audio(vec![]));
    let runtime = fixture.runtime.clone();
    let failed = tokio::task::spawn_blocking(move || runtime.open(audio_only))
        .await
        .unwrap();
    assert!(failed.is_err());
}

#[tokio::test]
async fn audio_tracks_follow_session_opened_and_take_priority_over_video() {
    let fixture = fixture();
    let mut audio_params = params(display());
    audio_params.audio = Some(AudioRequest {
        downlink: true,
        source_ids: vec![],
        config: AudioTrackConfig {
            source_id: String::new(),
            codec: AudioCodecName::PcmS16le,
            sample_rate_hz: 48_000,
            channels: 2,
            frame_ms: 20,
            bitrate_kbps: 0,
            fec: false,
            dtx: false,
            expected_loss_percent: 0,
        },
        uplink: None,
    });
    let opened = open(&fixture, audio_params).await;
    let audio = opened.audio.as_ref().unwrap();
    assert_eq!(audio.tracks.len(), 1);
    assert_eq!(audio.tracks[0].track_id, 1);
    let mut viewer = opened.session.attach().unwrap();
    let greeting = controls(&drain(&viewer));
    assert!(
        matches!(greeting[2], ServerMessage::AudioConfig(ref config) if config.track_id == 1 && config.sample_rate_hz == 48_000)
    );
    let sink = fixture.audio.sinks.lock().unwrap()[0].clone();
    fixture.capture.emit(true, 640, 480, 1);
    let mut pts = clock::now_us();
    for _ in 0..3 {
        sink.on_frame(AudioFrame {
            pts_us: pts,
            frame_samples: 960,
            payload: vec![0; 960 * 4],
            dtx: false,
        });
        pts += 20_000;
    }
    let items = drain(&viewer);
    let first_audio = items
        .iter()
        .position(|item| matches!(item, Outbound::Audio(_)))
        .unwrap();
    let first_video = items
        .iter()
        .position(|item| matches!(item, Outbound::Video(_)))
        .unwrap();
    assert!(
        first_audio < first_video,
        "audio goes out before queued video"
    );
    let packets: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            Outbound::Audio(bytes) => Some(decode_audio_packet(bytes).unwrap().0),
            _ => None,
        })
        .collect();
    assert_eq!(packets.len(), 3);
    assert_eq!(packets[1].sequence, packets[0].sequence.wrapping_add(1));
    assert_eq!(packets[1].pts_us - packets[0].pts_us, 20_000);
    // Overflow past 200 ms drops the oldest and flags a discontinuity.
    for _ in 0..15 {
        sink.on_frame(AudioFrame {
            pts_us: pts,
            frame_samples: 960,
            payload: vec![0; 16],
            dtx: false,
        });
        pts += 20_000;
    }
    let overflowed: Vec<_> = drain(&viewer)
        .iter()
        .filter_map(|item| match item {
            Outbound::Audio(bytes) => Some(decode_audio_packet(bytes).unwrap().0),
            _ => None,
        })
        .collect();
    assert_eq!(overflowed.len(), 10);
    assert!(overflowed[0].discontinuity);
    assert!(!overflowed[1].discontinuity);
    // Pause via preferences.
    opened.session.set_audio_preferences(AudioPreferenceUpdate {
        enabled: Some(false),
        ..AudioPreferenceUpdate::default()
    });
    assert!(controls(&drain(&viewer)).iter().any(|message| matches!(message, ServerMessage::AudioTrackState(state) if state.state == AudioTrackStateKind::Paused)));
    // Uplink packets without a grant are refused once.
    viewer.handle_binary(&cua_media_transport::audio::encode_audio_packet(
        &cua_media_transport::audio::AudioPacketHeader {
            discontinuity: false,
            dtx: false,
            track_id: 9,
            sequence: 1,
            pts_us: 0,
            frame_samples: 960,
            config_epoch: 1,
        },
        &[],
    ));
    viewer.handle_binary(b"RAU2");
    let denied: Vec<_> = controls(&drain(&viewer))
        .into_iter()
        .filter(|message| {
            matches!(
                message,
                ServerMessage::Error {
                    code: ErrorCode::AudioUplinkDenied,
                    ..
                }
            )
        })
        .collect();
    assert_eq!(denied.len(), 1);
}

/// Opens a session with a microphone and returns it with its uplink track id.
async fn open_with_microphone(fixture: &Fixture) -> (OpenedMedia, u16) {
    let mut request = desktop_audio(vec![]);
    request.uplink = Some(UplinkRequest {
        config: request.config.clone(),
        virtual_source_name: "Microphone".into(),
        permitted: Ok(()),
    });
    let mut with_microphone = params(display());
    with_microphone.audio = Some(request);
    let opened = open(fixture, with_microphone).await;
    let uplink = opened.audio.as_ref().unwrap().uplink.clone().unwrap();
    assert!(uplink.granted, "{:?}", uplink.denied_reason);
    (opened, uplink.track_id)
}

fn microphone_packet(track_id: u16, sequence: u32, pts_us: u64) -> Vec<u8> {
    cua_media_transport::audio::encode_audio_packet(
        &cua_media_transport::audio::AudioPacketHeader {
            discontinuity: false,
            dtx: false,
            track_id,
            sequence,
            pts_us,
            frame_samples: 960,
            config_epoch: 1,
        },
        &[0; 960 * 4],
    )
}

/// The web client numbers its packets from a random start each time the
/// microphone is switched on, often behind where it left off.
#[tokio::test]
async fn a_microphone_switched_on_again_is_heard() {
    let fixture = fixture();
    let (opened, track_id) = open_with_microphone(&fixture).await;
    let mut viewer = opened.session.attach().unwrap();
    viewer.handle_binary(&microphone_packet(track_id, 3_000_000_000, 20_000));
    for muted in [true, false] {
        viewer
            .handle(ClientMessage::AudioUplinkState { track_id, muted })
            .await;
    }
    viewer.handle_binary(&microphone_packet(track_id, 1_000_000_000, 40_000));
    viewer.handle_binary(&microphone_packet(track_id, 1_000_000_001, 60_000));
    // Late and repeated packets are still dropped.
    viewer.handle_binary(&microphone_packet(track_id, 1_000_000_000, 40_000));
    viewer.handle_binary(&microphone_packet(track_id, 1_000_000_001, 60_000));
    assert_eq!(
        *fixture.audio.heard.lock().unwrap(),
        [20_000, 40_000, 60_000]
    );
    let stats = viewer.stats().audio_tracks;
    let uplink = stats.iter().find(|track| track.track_id == track_id);
    let uplink = uplink.unwrap();
    assert_eq!((uplink.packets_lost, uplink.packets_late), (0, 2));
}

/// The session outlives its socket. The page that comes back may be a new one,
/// with a new sequence and a new clock.
#[tokio::test]
async fn a_microphone_is_heard_after_a_reconnect() {
    let fixture = fixture();
    let (opened, track_id) = open_with_microphone(&fixture).await;
    let mut viewer = opened.session.attach().unwrap();
    viewer.handle_binary(&microphone_packet(track_id, 3_000_000_000, 90_000_000));
    drop(viewer);
    let mut viewer = opened.session.attach().unwrap();
    viewer.handle_binary(&microphone_packet(track_id, 1_000_000_000, 20_000));
    assert_eq!(*fixture.audio.heard.lock().unwrap(), [90_000_000, 20_000]);
}

/// Streams for `duration` to a viewer whose acknowledgements take `rtt`.
async fn stream_acked(fixture: &Fixture, viewer: &mut Viewer, rtt: Duration, duration: Duration) {
    let until = tokio::time::Instant::now() + duration;
    while tokio::time::Instant::now() < until {
        fixture.capture.emit(true, 640, 480, 1);
        let sent = videos(&drain(viewer));
        tokio::time::sleep(rtt).await;
        if let Some(packet) = sent.last() {
            viewer
                .handle(ClientMessage::FrameAck(FrameAck {
                    session_id: WindowSessionId(String::new()),
                    sequence: packet.sequence(),
                    decode_us: None,
                    decode_queue: None,
                }))
                .await;
        }
    }
}

/// A path that became longer (another network, a relay) is not a full one.
#[tokio::test(start_paused = true)]
async fn the_bitrate_recovers_after_the_round_trip_grew_for_good() {
    let fixture = fixture();
    let opened = open(&fixture, params(display())).await;
    let mut viewer = opened.session.attach().unwrap();
    let (near, far) = (Duration::from_millis(10), Duration::from_millis(400));
    stream_acked(&fixture, &mut viewer, near, Duration::from_secs(5)).await;
    let before = viewer.stats().encoder_bitrate_kbps.unwrap();
    stream_acked(&fixture, &mut viewer, far, Duration::from_secs(12)).await;
    let cut = viewer.stats().encoder_bitrate_kbps.unwrap();
    assert!(cut < before, "a jump counts as congestion at first");
    stream_acked(&fixture, &mut viewer, far, Duration::from_secs(180)).await;
    let after = viewer.stats().encoder_bitrate_kbps.unwrap();
    assert!(after > cut, "{before} -> {cut} -> {after} kbit/s");
}

#[tokio::test]
async fn stats_report_health_fields() {
    let fixture = fixture();
    let opened = open(&fixture, params(display())).await;
    let mut viewer = opened.session.attach().unwrap();
    drain(&viewer);
    viewer
        .handle(ClientMessage::GetStats {
            session_id: WindowSessionId(opened.session.id().into()),
        })
        .await;
    let control = controls(&drain(&viewer));
    match &control[0] {
        ServerMessage::Stats(stats) => {
            assert_eq!(stats.frames_since_attach, 1);
            assert!(stats.last_frame_age_ms.is_some());
            assert_eq!(stats.encoder.as_deref(), Some("fake"));
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn bidirectional_geometry_is_exclusive_per_window() {
    let fixture = fixture();
    let mut first = params(window());
    first.geometry_control = WindowGeometryControl::Bidirectional;
    let opened = open(&fixture, first.clone()).await;
    let second = fixture.runtime.open(first.clone());
    assert!(matches!(second, Err(MediaError::FailedPrecondition(_))));
    fixture.runtime.close(opened.session.id(), 4404);
    let mut display_bidirectional = params(display());
    display_bidirectional.geometry_control = WindowGeometryControl::Bidirectional;
    assert!(matches!(
        fixture.runtime.open(display_bidirectional),
        Err(MediaError::InvalidArgument(_))
    ));
}

#[tokio::test]
async fn close_is_terminal_and_emitted_exactly_once() {
    let fixture = fixture();
    let opened = open(&fixture, params(display())).await;
    let viewer = opened.session.attach().unwrap();
    drain(&viewer);
    fixture.runtime.close(opened.session.id(), 4404);
    // Producers after close are ignored.
    fixture.capture.emit(true, 640, 480, 1);
    let mut closes = 0;
    let mut polls = 0;
    while let Some(item) = viewer.try_next_outbound() {
        polls += 1;
        assert!(polls < 100, "viewer kept yielding after close");
        if matches!(item, Outbound::Close(_)) {
            closes += 1;
        }
    }
    assert_eq!(closes, 1);
    assert!(viewer.try_next_outbound().is_none());
    assert!(
        drain(&viewer).is_empty(),
        "a drain after close terminates empty"
    );
}

/// #5376: a native lease's `stop` waits for an in-flight capture callback,
/// and that callback can reach the session's capture lease (an H.264 viewer
/// asking for a keyframe). Teardown must not hold the lease lock while it
/// stops, or the two wait on each other forever.
#[tokio::test]
async fn closing_does_not_hold_the_capture_lease_while_it_stops() {
    let fixture = fixture();
    let opened = open(&fixture, params(display())).await;
    let session = opened.session.clone();
    let (callback_done, callback_returned) = std::sync::mpsc::channel();
    let (stop_done, stop_returned) = std::sync::mpsc::channel();
    *fixture.capture.on_stop.lock().unwrap() = Some(Box::new(move || {
        std::thread::spawn(move || {
            session.request_keyframe_now();
            let _ = callback_done.send(());
        });
        let _ = stop_done.send(
            callback_returned
                .recv_timeout(Duration::from_secs(2))
                .is_ok(),
        );
    }));
    fixture.runtime.close(opened.session.id(), 4404);
    assert_eq!(
        stop_returned.recv_timeout(Duration::from_secs(5)),
        Ok(true),
        "a capture callback blocked on the lease lock while the lease stopped"
    );
}

#[tokio::test]
async fn control_overflow_closes_once_instead_of_growing() {
    let fixture = fixture();
    let opened = open(&fixture, params(display())).await;
    let mut viewer = opened.session.attach().unwrap();
    for nonce in 0..1_000 {
        viewer.handle(ClientMessage::Ping { nonce }).await;
    }
    let items = drain(&viewer);
    assert!(
        items.len() <= 300,
        "control queue is bounded: {}",
        items.len()
    );
    assert_eq!(
        items
            .iter()
            .filter(|item| matches!(item, Outbound::Close(4500)))
            .count(),
        1
    );
    assert!(viewer.try_next_outbound().is_none());
}

fn controlling() -> OpenMediaParams {
    OpenMediaParams {
        geometry_control: WindowGeometryControl::Bidirectional,
        ..params(window())
    }
}

#[tokio::test]
async fn a_failed_open_leaves_nothing_behind() {
    let fixture = fixture();
    // The capture starts, then the audio cannot.
    let failed = fixture.runtime.open(OpenMediaParams {
        audio: Some(desktop_audio(vec!["missing".into()])),
        ..controlling()
    });
    assert!(matches!(failed, Err(MediaError::NotFound(_))));
    assert_eq!(*fixture.capture.stopped.lock().unwrap(), [0]);
    fixture.capture.refuses.store(true, Ordering::SeqCst);
    let failed = fixture.runtime.open(controlling());
    assert!(matches!(failed, Err(MediaError::Provider(_))));
    assert_eq!(fixture.runtime.session_count(), 0);
    // The window's geometry is free again.
    fixture.capture.refuses.store(false, Ordering::SeqCst);
    let opened = open(&fixture, controlling()).await;
    assert_eq!(
        opened.opened.geometry_control,
        WindowGeometryControl::Bidirectional
    );
}

#[test]
fn sessions_opened_at_once_stay_within_the_limit() {
    let fixture = fixture();
    let limit = cua_media_protocol::v2::MAX_MEDIA_SESSIONS;
    let opened = std::thread::scope(|scope| {
        let opening: Vec<_> = (0..limit + 8)
            .map(|_| scope.spawn(|| fixture.runtime.open(params(window())).is_ok()))
            .collect();
        opening
            .into_iter()
            .map(|open| usize::from(open.join().unwrap()))
            .sum::<usize>()
    });
    assert_eq!(opened, limit);
    assert_eq!(fixture.runtime.session_count(), limit);
}

/// A rotated token closes every session; one that was still opening went on
/// streaming to whoever opened it.
#[tokio::test]
async fn a_session_closed_while_it_opens_does_not_survive() {
    let fixture = fixture();
    let runtime = fixture.runtime.clone();
    let opening = tokio::task::spawn_blocking(move || runtime.open(params(window())).map(drop));
    while fixture.capture.sinks.lock().unwrap().is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Its capture runs and `open` waits for the first frame.
    tokio::time::sleep(Duration::from_millis(50)).await;
    fixture.runtime.close_all(4401);
    assert!(matches!(
        opening.await.unwrap(),
        Err(MediaError::Unavailable(_))
    ));
    assert_eq!(fixture.runtime.session_count(), 0);
    assert_eq!(*fixture.capture.stopped.lock().unwrap(), [0]);
}

fn frames_emitted(session: &MediaSession) -> u64 {
    session.video.lock().unwrap().frames_emitted
}

#[tokio::test]
async fn a_resize_that_cannot_start_keeps_the_running_capture() {
    let fixture = fixture();
    let opened = open(&fixture, params(window())).await;
    let session = opened.session;
    let size = session.set_preferences(0, 0, 0).unwrap().1;
    fixture.capture.refuses.store(true, Ordering::SeqCst);
    assert!(session.set_preferences(0, 720, 0).is_err());
    let before = frames_emitted(&session);
    fixture.capture.emit(true, 640, 480, 1);
    assert_eq!(frames_emitted(&session), before + 1, "the stream froze");
    assert_eq!(session.set_preferences(0, 0, 0).unwrap().1, size);
    // Asking for the same size again tries again.
    fixture.capture.refuses.store(false, Ordering::SeqCst);
    session.set_preferences(0, 720, 0).unwrap();
    assert_eq!(fixture.capture.sinks.lock().unwrap().len(), 2);
}

/// The window goes away while its stream is resized, which is also why the
/// new capture cannot start. Only the running one reports it, and only once.
#[tokio::test]
async fn a_window_that_closes_while_a_resize_fails_ends_its_session() {
    let fixture = fixture();
    let opened = open(&fixture, params(window())).await;
    let viewer = opened.session.attach().unwrap();
    drain(&viewer);
    let capture = fixture.capture.clone();
    *fixture.capture.on_start.lock().unwrap() =
        Some(Box::new(move || capture.event(CaptureEvent::Closed)));
    fixture.capture.refuses.store(true, Ordering::SeqCst);
    assert!(opened.session.set_preferences(0, 720, 0).is_err());
    assert!(
        matches!(drain(&viewer).last(), Some(Outbound::Close(4410))),
        "the viewer kept a frozen picture"
    );
    assert_eq!(fixture.runtime.session_count(), 0);
}

/// Later frames of the running capture build on the ones it sends while the
/// new one fails to start.
#[tokio::test]
async fn a_resize_that_cannot_start_loses_no_frame() {
    let fixture = fixture();
    let opened = open(&fixture, params(window())).await;
    let viewer = opened.session.attach().unwrap();
    assert_eq!(videos(&drain(&viewer)).len(), 1);
    let capture = fixture.capture.clone();
    *fixture.capture.on_start.lock().unwrap() =
        Some(Box::new(move || capture.emit(false, 640, 480, 1)));
    fixture.capture.refuses.store(true, Ordering::SeqCst);
    assert!(opened.session.set_preferences(0, 720, 0).is_err());
    fixture.capture.emit(false, 640, 480, 1);
    assert_eq!(videos(&drain(&viewer)).len(), 2, "a frame was lost");
}

#[tokio::test]
async fn resizes_at_the_same_time_leave_the_newest_capture_running() {
    let fixture = fixture();
    let opened = open(&fixture, params(window())).await;
    let session = opened.session;
    let (entered_tx, entered) = std::sync::mpsc::channel();
    *fixture.capture.on_start.lock().unwrap() = Some(Box::new(move || {
        let _ = entered_tx.send(());
        std::thread::sleep(Duration::from_millis(500));
    }));
    std::thread::scope(|scope| {
        scope.spawn(|| session.set_preferences(0, 720, 0).unwrap());
        entered.recv().unwrap();
        scope.spawn(|| session.set_preferences(0, 1080, 0).unwrap());
    });
    let stopped = fixture.capture.stopped.lock().unwrap().clone();
    let sinks = fixture.capture.sinks.lock().unwrap().clone();
    let running: Vec<_> = (0..sinks.len()).filter(|i| !stopped.contains(i)).collect();
    assert_eq!(running.len(), 1);
    let before = frames_emitted(&session);
    // `emit` uses the newest sink.
    fixture
        .capture
        .sinks
        .lock()
        .unwrap()
        .push(sinks[running[0]].clone());
    fixture.capture.emit(true, 640, 480, 1);
    assert_eq!(frames_emitted(&session), before + 1, "the stream froze");
}

#[tokio::test]
async fn a_resize_with_nobody_watching_stays_paused() {
    let fixture = fixture();
    let opened = open(&fixture, params(window())).await;
    drop(opened.session.attach().unwrap());
    assert_eq!(fixture.capture.paused.swap(0, Ordering::SeqCst), 1);
    opened.session.set_preferences(0, 720, 0).unwrap();
    assert_eq!(fixture.capture.paused.load(Ordering::SeqCst), 1);
}

fn resize(revision: u64, width_points: u32, height_points: u32) -> ClientMessage {
    ClientMessage::SetWindowGeometry(cua_media_protocol::WindowGeometryRequest {
        session_id: WindowSessionId(String::new()),
        revision,
        width_points,
        height_points,
    })
}

fn resized(viewer: &Viewer) -> bool {
    match controls(&drain(viewer)).last() {
        Some(ServerMessage::WindowGeometryResult(result)) => result.applied,
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn a_view_only_session_does_not_control_the_window() {
    let fixture = fixture();
    let opened = open(
        &fixture,
        OpenMediaParams {
            policy: SessionPolicy::ViewOnly,
            ..controlling()
        },
    )
    .await;
    assert_eq!(
        opened.opened.geometry_control,
        WindowGeometryControl::ObserveOnly
    );
    let mut viewer = opened.session.attach().unwrap();
    viewer.handle(resize(1, 800, 600)).await;
    assert!(!resized(&viewer));
}

#[tokio::test]
async fn a_window_is_resized_within_bounds_only() {
    let fixture = fixture();
    let opened = open(&fixture, controlling()).await;
    let mut viewer = opened.session.attach().unwrap();
    for (width, height) in [(0, 600), (800, 63), (8_193, 600), (800, u32::MAX)] {
        viewer.handle(resize(9, width, height)).await;
        assert!(!resized(&viewer), "{width}x{height}");
    }
    // A refused size does not use up its revision.
    viewer.handle(resize(1, 800, 600)).await;
    assert!(resized(&viewer));
}

#[tokio::test]
async fn keys_are_released_when_the_last_socket_that_typed_goes_away() {
    let fixture = fixture();
    let opened = open(&fixture, params(window())).await;
    let mut first = opened.session.attach().unwrap();
    let mut second = opened.session.attach().unwrap();
    first.handle(key_batch(1)).await;
    second.handle(key_batch(1)).await;
    drop(first);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(fixture.input.released.load(Ordering::SeqCst), 0);
    drop(second);
    // Slow deliveries of other tests hold the process-wide pointer lock.
    for _ in 0..1000 {
        if fixture.input.released.load(Ordering::SeqCst) == 1 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the held keys were never released");
}

#[tokio::test]
async fn one_socket_cannot_pile_up_actions() {
    let fixture = fixture();
    let opened = open(&fixture, params(window())).await;
    let mut viewer = opened.session.attach().unwrap();
    drain(&viewer);
    let action = |id: u32| {
        ClientMessage::Action(cua_media_protocol::ActionRequest {
            action_id: format!("a{id}"),
            session_id: WindowSessionId(String::new()),
            tool: "click".into(),
            arguments: cua_media_protocol::Value::Null,
            basis: cua_media_protocol::ActionBasis::None,
        })
    };
    let permit = fixture.actions_finish.clone().acquire_owned().await;
    for id in 0..100 {
        viewer.handle(action(id)).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fixture.actions_running.load(Ordering::SeqCst), 64);
    let refused = controls(&drain(&viewer));
    assert_eq!(refused.len(), 36);
    for reply in refused {
        let ServerMessage::ActionResult(result) = reply else {
            panic!("unexpected {reply:?}");
        };
        assert_eq!(
            result.error.unwrap().code,
            cua_media_protocol::ActionErrorCode::RateLimited
        );
    }
    // Finished ones make room.
    drop(permit);
    assert_eq!(controls_eventually(&viewer, 64).await.len(), 64);
    viewer.handle(action(100)).await;
    match controls_eventually(&viewer, 1).await.first() {
        Some(ServerMessage::ActionResult(result)) => assert!(result.delivered),
        other => panic!("unexpected {other:?}"),
    }
}

fn as_bob(mut params: OpenMediaParams) -> OpenMediaParams {
    params.principal.id = "bob".into();
    params.principal.name = "Bob".into();
    params
}

#[tokio::test]
async fn a_view_only_viewer_does_not_take_the_window_from_its_driver() {
    let fixture = fixture();
    let mut view_only = as_bob(params(window()));
    view_only.policy = SessionPolicy::ViewOnly;
    let bob = open(&fixture, view_only).await;
    let alice = open(&fixture, params(window())).await;
    let mut bob_viewer = bob.session.attach().unwrap();
    let mut alice_viewer = alice.session.attach().unwrap();
    drain(&bob_viewer);
    drain(&alice_viewer);
    bob_viewer.handle(key_batch(1)).await;
    alice_viewer.handle(key_batch(1)).await;
    match controls_eventually(&alice_viewer, 1).await.first() {
        Some(ServerMessage::InteractiveInputAcknowledgement(ack)) => {
            assert!(ack.delivered, "{ack:?}")
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn taking_over_a_window_releases_what_its_last_driver_held() {
    let fixture = fixture_with(InputLeases::new(Duration::from_millis(50)));
    let alice = open(&fixture, params(window())).await;
    let bob = open(&fixture, as_bob(params(window()))).await;
    let mut alice_viewer = alice.session.attach().unwrap();
    let mut bob_viewer = bob.session.attach().unwrap();
    drain(&alice_viewer);
    drain(&bob_viewer);
    alice_viewer.handle(key_batch(1)).await;
    controls_eventually(&alice_viewer, 1).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    bob_viewer.handle(key_batch(1)).await;
    controls_eventually(&bob_viewer, 1).await;
    assert_eq!(*fixture.input.released_by.lock().unwrap(), ["alice"]);
}

/// Batches wait behind a slow delivery; closing the session (its ticket was
/// revoked, say) must stop the ones that have not started.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_still_queued_when_the_session_closes_is_not_delivered() {
    let fixture = fixture();
    fixture.input.dispatch_ms.store(2000, Ordering::SeqCst);
    let opened = open(&fixture, params(window())).await;
    let mut viewer = opened.session.attach().unwrap();
    for first in [1, 3, 5] {
        viewer.handle(key_batch(first)).await;
    }
    assert!(fixture.runtime.close(&opened.session.id, 4401));
    drop(viewer);
    for _ in 0..1000 {
        if opened.session.input_workers.load(Ordering::SeqCst) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(opened.session.input_workers.load(Ordering::SeqCst), 0);
    assert!(fixture.input.batches.lock().unwrap().len() <= 1);
}

/// The last socket leaves and waits to pause a busy capture; the next one
/// attaches as the capture comes free. Whichever gets it first, the capture
/// must end up running. Repeated, since either may.
#[tokio::test]
async fn a_socket_attaching_as_another_leaves_is_not_left_on_a_paused_capture() {
    let fixture = fixture();
    let opened = open(&fixture, params(display())).await;
    let mut viewer = opened.session.attach().unwrap();
    for round in 0..300 {
        let busy = Arc::new(std::sync::Barrier::new(2));
        let held = busy.clone();
        *fixture.capture.on_keyframe.lock().unwrap() = Some(Box::new(move || {
            held.wait();
            std::thread::sleep(Duration::from_millis(3));
        }));
        let next = std::thread::scope(|scope| {
            let leaving = viewer;
            scope.spawn(move || {
                busy.wait();
                drop(leaving);
            });
            opened.session.force_keyframe();
            opened.session.attach().unwrap()
        });
        assert_ne!(
            fixture.capture.paused.load(Ordering::SeqCst),
            1,
            "round {round}: a socket is attached but the capture is paused"
        );
        viewer = next;
    }
}

#[tokio::test]
async fn an_audio_source_named_twice_is_captured_once() {
    let fixture = fixture();
    let mut with_audio = params(display());
    with_audio.audio = Some(desktop_audio(vec!["desktop".into(); 100]));
    let opened = open(&fixture, with_audio).await;
    assert_eq!(opened.audio.as_ref().unwrap().tracks.len(), 1);
    assert_eq!(fixture.audio.sinks.lock().unwrap().len(), 1);
}

/// The only viewer of a session, as its capture thread sees it.
fn only_viewer(opened: &OpenedMedia) -> Arc<super::viewer::ViewerShared> {
    let viewers = opened.session.viewers.lock().unwrap();
    assert_eq!(viewers.len(), 1);
    viewers[0].clone()
}

/// A frame is cached for replay before it is handed to the viewers, so a
/// socket that attaches in between has it already when it comes.
#[tokio::test]
async fn a_frame_that_was_replayed_on_attach_is_not_sent_again() {
    let fixture = fixture();
    let opened = open(&fixture, params(display())).await;
    fixture.capture.emit(false, 640, 480, 1);
    let viewer = opened.session.attach().unwrap();
    let replayed = videos(&drain(&viewer));
    assert_eq!(replayed.len(), 2);
    only_viewer(&opened).push_video(&replayed[1], false);
    assert!(videos(&drain(&viewer)).is_empty(), "the frame came twice");
    fixture.capture.emit(false, 640, 480, 1);
    let next = videos(&drain(&viewer));
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].sequence(), replayed[1].sequence() + 1);
}

/// The other way around: the frame came before the replay that lacks it.
#[tokio::test]
async fn nothing_that_depends_on_a_missed_frame_is_sent() {
    let fixture = fixture();
    let opened = open(&fixture, params(display())).await;
    let viewer = opened.session.attach().unwrap();
    assert_eq!(videos(&drain(&viewer)).len(), 1);
    let missed = std::mem::take(&mut *opened.session.viewers.lock().unwrap());
    fixture.capture.emit(false, 640, 480, 1);
    *opened.session.viewers.lock().unwrap() = missed;
    let before = fixture.capture.keyframe_requests.load(Ordering::SeqCst);
    fixture.capture.emit(false, 640, 480, 1);
    assert!(
        videos(&drain(&viewer)).is_empty(),
        "a frame was sent without the one it depends on"
    );
    assert!(fixture.capture.keyframe_requests.load(Ordering::SeqCst) > before);
    fixture.capture.emit(true, 640, 480, 1);
    fixture.capture.emit(false, 640, 480, 1);
    let recovered = videos(&drain(&viewer));
    assert_eq!(recovered.len(), 2);
    assert!(recovered[0].keyframe);
}

#[tokio::test(start_paused = true)]
async fn a_client_cannot_flood_the_shared_encoder_with_keyframe_requests() {
    let fixture = fixture();
    fixture.runtime.set_idle_keyframe_interval(None);
    let opened = open(&fixture, params(display())).await;
    let mut viewer = opened.session.attach().unwrap();
    drain(&viewer);
    let before = fixture.capture.keyframe_requests.load(Ordering::SeqCst);
    for _ in 0..100 {
        viewer
            .handle(ClientMessage::RequestKeyframe {
                session_id: WindowSessionId(String::new()),
            })
            .await;
    }
    // Every request is answered, and the first one is served at once.
    assert_eq!(controls(&drain(&viewer)).len(), 100);
    assert_eq!(
        fixture.capture.keyframe_requests.load(Ordering::SeqCst),
        before + 1
    );
    // The IDR may have been under way when the others were made: they get one.
    fixture.capture.emit(true, 640, 480, 1);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        fixture.capture.keyframe_requests.load(Ordering::SeqCst),
        before + 2
    );
}

/// The socket reads on until it has written the close, so what a revoked
/// client had already sent still arrives.
#[tokio::test]
async fn a_revoked_session_performs_no_actions() {
    let fixture = fixture();
    let opened = open(&fixture, params(window())).await;
    let mut viewer = opened.session.attach().unwrap();
    drain(&viewer);
    let _permit = fixture.actions_finish.clone().acquire_owned().await;
    fixture.runtime.close_all(4401);
    viewer
        .handle(ClientMessage::Action(cua_media_protocol::ActionRequest {
            action_id: "late".into(),
            session_id: WindowSessionId(String::new()),
            tool: "click".into(),
            arguments: cua_media_protocol::Value::Null,
            basis: cua_media_protocol::ActionBasis::None,
        }))
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fixture.actions_running.load(Ordering::SeqCst), 0);
    assert!(matches!(drain(&viewer).as_slice(), [Outbound::Close(4401)]));
}
