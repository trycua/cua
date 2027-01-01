// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Low-latency H.264 encoding through macOS VideoToolbox.
//!
//! ScreenCaptureKit frames enter through a one-slot replaceable mailbox so
//! encoder work never blocks its capture callback. Output is Annex B, and
//! every IDR is prefixed with SPS/PPS so each codec epoch is independently
//! decodable.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cua_spacesd_provider_api::{
    CaptureEvent, CaptureSink, OwnedFrame, PixelFormat, ProviderError, ProviderErrorCode,
};
use screencapturekit::cm::CMSampleBuffer;
use screencapturekit::cv::CVPixelBuffer;

const PIXEL_FORMAT_BGRA: u32 = u32::from_be_bytes(*b"BGRA");
const CODEC_H264: u32 = u32::from_be_bytes(*b"avc1");
const CM_TIME_VALID: u32 = 1;
const CF_NUMBER_SINT32: isize = 3;
/// `kVTEncodeInfo_FrameDropped`: the encoder skipped the frame to keep up.
const VT_ENCODE_INFO_FRAME_DROPPED: u32 = 1 << 1;
// From VideoToolbox/VTErrors.h: property or profile value unsupported by the
// selected encoder (for example, macOS VM encoders rejecting
// ConstrainedBaseline_AutoLevel).
const VT_PROPERTY_NOT_SUPPORTED_ERR: i32 = -12900;
const VT_PARAMETER_ERR: i32 = -12902;

#[repr(C, packed(4))]
#[derive(Clone, Copy)]
struct CMTimeRaw {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

impl CMTimeRaw {
    const INVALID: Self = Self {
        value: 0,
        timescale: 0,
        flags: 0,
        epoch: 0,
    };

    const fn new(value: i64, timescale: i32) -> Self {
        Self {
            value,
            timescale,
            flags: CM_TIME_VALID,
            epoch: 0,
        }
    }
}

type OutputCallback = unsafe extern "C" fn(
    output_refcon: *mut c_void,
    source_refcon: *mut c_void,
    status: i32,
    info_flags: u32,
    sample_buffer: *mut c_void,
);

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    fn VTCompressionSessionCreate(
        allocator: *const c_void,
        width: i32,
        height: i32,
        codec_type: u32,
        encoder_specification: *const c_void,
        source_image_buffer_attributes: *const c_void,
        compressed_data_allocator: *const c_void,
        output_callback: Option<OutputCallback>,
        output_callback_refcon: *mut c_void,
        compression_session_out: *mut *mut c_void,
    ) -> i32;
    fn VTCompressionSessionPrepareToEncodeFrames(session: *mut c_void) -> i32;
    fn VTCompressionSessionEncodeFrame(
        session: *mut c_void,
        image_buffer: *mut c_void,
        presentation_timestamp: CMTimeRaw,
        duration: CMTimeRaw,
        frame_properties: *const c_void,
        source_frame_refcon: *mut c_void,
        info_flags_out: *mut u32,
    ) -> i32;
    fn VTCompressionSessionCompleteFrames(
        session: *mut c_void,
        complete_until_presentation_timestamp: CMTimeRaw,
    ) -> i32;
    fn VTCompressionSessionInvalidate(session: *mut c_void);
    fn VTSessionSetProperty(
        session: *mut c_void,
        property_key: *const c_void,
        property_value: *const c_void,
    ) -> i32;

    static kVTCompressionPropertyKey_RealTime: *const c_void;
    static kVTCompressionPropertyKey_AllowFrameReordering: *const c_void;
    static kVTCompressionPropertyKey_ExpectedFrameRate: *const c_void;
    static kVTCompressionPropertyKey_AverageBitRate: *const c_void;
    static kVTCompressionPropertyKey_MaxKeyFrameInterval: *const c_void;
    static kVTCompressionPropertyKey_ProfileLevel: *const c_void;
    static kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel: *const c_void;
    static kVTProfileLevel_H264_Baseline_AutoLevel: *const c_void;
    static kVTProfileLevel_H264_Main_AutoLevel: *const c_void;
    static kVTEncodeFrameOptionKey_ForceKeyFrame: *const c_void;
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        video_description: *mut c_void,
        parameter_set_index: usize,
        parameter_set_pointer_out: *mut *const u8,
        parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFNumberCreate(
        allocator: *const c_void,
        number_type: isize,
        value_ptr: *const c_void,
    ) -> *const c_void;
    fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        count: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> *const c_void;
    fn CFRelease(value: *const c_void);
    static kCFBooleanTrue: *const c_void;
    static kCFBooleanFalse: *const c_void;
}

#[derive(Debug, Clone)]
enum EncoderInput {
    Owned(OwnedFrame),
    PixelBuffer {
        buffer: CVPixelBuffer,
        width_px: u32,
        height_px: u32,
        capture_timestamp_us: u64,
    },
}

impl EncoderInput {
    const fn dimensions(&self) -> (u32, u32) {
        match self {
            Self::Owned(frame) => (frame.width_px, frame.height_px),
            Self::PixelBuffer {
                width_px,
                height_px,
                ..
            } => (*width_px, *height_px),
        }
    }

    const fn capture_timestamp_us(&self) -> u64 {
        match self {
            Self::Owned(frame) => frame.capture_timestamp_us,
            Self::PixelBuffer {
                capture_timestamp_us,
                ..
            } => *capture_timestamp_us,
        }
    }
}

#[derive(Default)]
struct EncoderQueue {
    latest: Option<EncoderInput>,
    last_submitted: Option<EncoderInput>,
    force_keyframe: bool,
    closed: bool,
    replaced_frames: u64,
}

struct EncoderMailbox {
    state: Mutex<EncoderQueue>,
    ready: Condvar,
}

impl EncoderMailbox {
    fn new() -> Self {
        Self {
            state: Mutex::new(EncoderQueue::default()),
            ready: Condvar::new(),
        }
    }

    fn submit(&self, frame: EncoderInput) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closed {
            return;
        }
        state.last_submitted = Some(frame.clone());
        if state.latest.replace(frame).is_some() {
            state.replaced_frames = state.replaced_frames.saturating_add(1);
            state.force_keyframe = true;
        }
        self.ready.notify_one();
    }

    fn request_keyframe(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.force_keyframe = true;
        if state.latest.is_none() {
            state.latest = state.last_submitted.clone();
        }
        self.ready.notify_one();
    }

    fn take(&self) -> Option<(EncoderInput, bool)> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while state.latest.is_none() && !state.closed {
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        let frame = state.latest.take()?;
        let force = std::mem::take(&mut state.force_keyframe);
        Some((frame, force))
    }

    /// Puts back a frame that produced no output, after `delay` or as soon as
    /// a newer frame takes its place. Without this a static screen, which
    /// submits nothing more, would stay on its previous picture.
    fn retry(&self, frame: EncoderInput, force_keyframe: bool, delay: Duration) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.force_keyframe |= force_keyframe;
        let (mut state, _) = self
            .ready
            .wait_timeout_while(state, delay, |state| {
                state.latest.is_none() && !state.closed
            })
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.latest.is_none() && !state.closed {
            state.latest = Some(frame);
        }
    }

    fn close(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.closed = true;
        state.latest = None;
        state.last_submitted = None;
        self.ready.notify_one();
    }
}

pub(super) struct MacosH264Encoder {
    sink: Arc<dyn CaptureSink>,
    mailbox: Arc<EncoderMailbox>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl MacosH264Encoder {
    pub(super) fn start(
        max_fps: u16,
        target_bitrate_kbps: Option<u32>,
        sink: Arc<dyn CaptureSink>,
    ) -> Result<Arc<Self>, ProviderError> {
        let mailbox = Arc::new(EncoderMailbox::new());
        let worker_mailbox = mailbox.clone();
        let worker_sink = sink.clone();
        let worker = std::thread::Builder::new()
            .name("rcdp-macos-h264".into())
            .spawn(move || {
                encoder_loop(max_fps, &worker_sink, &worker_mailbox, |width, height| {
                    NativeEncoder::new(
                        width,
                        height,
                        max_fps,
                        target_bitrate_kbps,
                        worker_sink.clone(),
                    )
                })
            })
            .map_err(|error| {
                ProviderError::new(
                    ProviderErrorCode::CaptureFailed,
                    format!("failed to start VideoToolbox worker: {error}"),
                )
            })?;
        Ok(Arc::new(Self {
            sink,
            mailbox,
            worker: Mutex::new(Some(worker)),
        }))
    }

    pub(super) fn request_keyframe(&self) {
        self.mailbox.request_keyframe();
    }

    pub(super) fn submit_pixel_buffer(
        &self,
        buffer: CVPixelBuffer,
        capture_timestamp_us: u64,
    ) -> Result<(), ProviderError> {
        let width_px = u32::try_from(buffer.width()).map_err(|_| {
            ProviderError::new(
                ProviderErrorCode::CaptureFailed,
                "ScreenCaptureKit frame width exceeds u32",
            )
        })?;
        let height_px = u32::try_from(buffer.height()).map_err(|_| {
            ProviderError::new(
                ProviderErrorCode::CaptureFailed,
                "ScreenCaptureKit frame height exceeds u32",
            )
        })?;
        if width_px == 0 || height_px == 0 || buffer.pixel_format() != PIXEL_FORMAT_BGRA {
            return Err(ProviderError::new(
                ProviderErrorCode::CaptureFailed,
                "ScreenCaptureKit emitted an invalid non-BGRA pixel buffer",
            ));
        }
        self.mailbox.submit(EncoderInput::PixelBuffer {
            buffer,
            width_px,
            height_px,
            capture_timestamp_us,
        });
        Ok(())
    }

    pub(super) fn stop(&self) {
        self.mailbox.close();
        if let Some(worker) = self
            .worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = worker.join();
        }
    }
}

impl CaptureSink for MacosH264Encoder {
    fn on_event(&self, event: CaptureEvent) {
        match event {
            CaptureEvent::Frame(frame) if frame.format == PixelFormat::Bgra8 => {
                self.mailbox.submit(EncoderInput::Owned(frame));
            }
            CaptureEvent::Frame(_) => self.sink.on_event(CaptureEvent::Suspended(
                "VideoToolbox received a non-BGRA source frame".into(),
            )),
            other => self.sink.on_event(other),
        }
    }
}

impl Drop for MacosH264Encoder {
    fn drop(&mut self) {
        self.stop();
    }
}

/// What became of a frame the encoder accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Encoded {
    Emitted,
    /// Skipped by the encoder: no output, and nothing wrong with the session.
    Dropped,
}

/// One encoder session for one frame size.
trait SessionEncoder {
    fn dimensions(&self) -> (u32, u32);
    fn encode(
        &mut self,
        frame: &EncoderInput,
        metadata: FrameMetadata,
        force_keyframe: bool,
        fps: u16,
    ) -> Result<Encoded, String>;
}

/// The pause before a frame without output is encoded again: `first`, doubling
/// to at most 2 s.
fn retry_delay(first: Duration, attempts: u32) -> Duration {
    first
        .saturating_mul(1 << attempts.min(6))
        .min(Duration::from_secs(2))
}

fn encoder_loop<E: SessionEncoder>(
    max_fps: u16,
    sink: &Arc<dyn CaptureSink>,
    mailbox: &EncoderMailbox,
    mut create: impl FnMut(u32, u32) -> Result<E, String>,
) {
    let frame_interval = Duration::from_secs(1) / u32::from(max_fps.max(1));
    let mut session: Option<E> = None;
    let mut codec_epoch = 0u64;
    let mut last_presentation_timestamp_us = 0u64;
    // Attempts in a row that gave no output, and the frame that last failed:
    // its retries fail quietly.
    let mut attempts = 0u32;
    let mut reported: Option<u64> = None;
    while let Some((frame, mut force_keyframe)) = mailbox.take() {
        let dimensions = frame.dimensions();
        let capture_timestamp_us = frame.capture_timestamp_us();
        if session.as_ref().map(E::dimensions) != Some(dimensions) {
            session = None;
            codec_epoch = codec_epoch.saturating_add(1);
            force_keyframe = true;
        }
        let result = match session.as_mut() {
            Some(session) => Ok(session),
            None => create(dimensions.0, dimensions.1)
                .map(|created| session.insert(created))
                .map_err(|error| {
                    format!(
                        "VideoToolbox encoder creation failed for a {}x{} frame: {error}",
                        dimensions.0, dimensions.1
                    )
                }),
        }
        .and_then(|session| {
            let presentation_timestamp_us =
                capture_timestamp_us.max(last_presentation_timestamp_us.saturating_add(1));
            last_presentation_timestamp_us = presentation_timestamp_us;
            let metadata = FrameMetadata {
                codec_epoch,
                width_px: dimensions.0,
                height_px: dimensions.1,
                capture_timestamp_us,
                presentation_timestamp_us,
                encode_started_at: Instant::now(),
            };
            session
                .encode(&frame, metadata, force_keyframe, max_fps)
                .map_err(|error| format!("VideoToolbox frame submission failed: {error}"))
        });
        let first_delay = match result {
            Ok(Encoded::Emitted) => {
                attempts = 0;
                reported = None;
                continue;
            }
            Ok(Encoded::Dropped) => frame_interval,
            Err(error) => {
                session = None;
                if reported.replace(capture_timestamp_us) != Some(capture_timestamp_us) {
                    sink.on_event(CaptureEvent::Suspended(error));
                }
                Duration::from_millis(100)
            }
        };
        mailbox.retry(frame, force_keyframe, retry_delay(first_delay, attempts));
        attempts = attempts.saturating_add(1);
    }
}

struct CallbackContext {
    sink: Arc<dyn CaptureSink>,
    /// The outcome of the submitted frame, unless it was emitted.
    outcome: Mutex<Option<Result<Encoded, String>>>,
}

impl CallbackContext {
    fn new(sink: Arc<dyn CaptureSink>) -> Self {
        Self {
            sink,
            outcome: Mutex::new(None),
        }
    }

    fn set(&self, outcome: Result<Encoded, String>) {
        *self
            .outcome
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(outcome);
    }

    fn take(&self) -> Result<Encoded, String> {
        self.outcome
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .unwrap_or(Ok(Encoded::Emitted))
    }
}

struct FrameMetadata {
    codec_epoch: u64,
    width_px: u32,
    height_px: u32,
    capture_timestamp_us: u64,
    presentation_timestamp_us: u64,
    encode_started_at: Instant,
}

struct NativeEncoder {
    session: NonNull<c_void>,
    context: Box<CallbackContext>,
    width: u32,
    height: u32,
}

impl NativeEncoder {
    fn new(
        width: u32,
        height: u32,
        max_fps: u16,
        target_bitrate_kbps: Option<u32>,
        sink: Arc<dyn CaptureSink>,
    ) -> Result<Self, String> {
        let mut encoder = Self::create(width, height, sink)?;
        encoder.configure(max_fps, target_bitrate_kbps)?;
        Ok(encoder)
    }

    fn create(width: u32, height: u32, sink: Arc<dyn CaptureSink>) -> Result<Self, String> {
        let mut context = Box::new(CallbackContext::new(sink));
        let mut session = std::ptr::null_mut();
        let status = unsafe {
            VTCompressionSessionCreate(
                std::ptr::null(),
                width as i32,
                height as i32,
                CODEC_H264,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                Some(compression_output_callback),
                (&mut *context as *mut CallbackContext).cast(),
                &mut session,
            )
        };
        let session = NonNull::new(session)
            .filter(|_| status == 0)
            .ok_or_else(|| format!("VTCompressionSessionCreate returned {status}"))?;
        Ok(Self {
            session,
            context,
            width,
            height,
        })
    }

    fn configure(&mut self, fps: u16, target_bitrate_kbps: Option<u32>) -> Result<(), String> {
        self.configure_common(fps, target_bitrate_kbps)?;
        self.configure_profile_level()?;
        self.prepare()
    }

    fn configure_common(&self, fps: u16, target_bitrate_kbps: Option<u32>) -> Result<(), String> {
        self.set_property_bool(unsafe { kVTCompressionPropertyKey_RealTime }, true)?;
        self.set_property_bool(
            unsafe { kVTCompressionPropertyKey_AllowFrameReordering },
            false,
        )?;
        self.set_property_i32(
            unsafe { kVTCompressionPropertyKey_ExpectedFrameRate },
            i32::from(fps),
        )?;
        let bitrate = target_bitrate_kbps.map_or_else(
            || {
                ((u64::from(self.width) * u64::from(self.height) * u64::from(fps) * 12) / 100)
                    .clamp(500_000, 8_000_000)
            },
            |kilobits| u64::from(kilobits).saturating_mul(1_000),
        );
        let bitrate = i32::try_from(bitrate).unwrap_or(i32::MAX);
        self.set_property_i32(unsafe { kVTCompressionPropertyKey_AverageBitRate }, bitrate)?;
        self.set_property_i32(
            unsafe { kVTCompressionPropertyKey_MaxKeyFrameInterval },
            i32::from(fps).saturating_mul(2),
        )
    }

    fn prepare(&self) -> Result<(), String> {
        let status = unsafe { VTCompressionSessionPrepareToEncodeFrames(self.session.as_ptr()) };
        (status == 0)
            .then_some(())
            .ok_or_else(|| format!("VTCompressionSessionPrepareToEncodeFrames returned {status}"))
    }

    fn configure_profile_level(&self) -> Result<(), String> {
        let key = unsafe { kVTCompressionPropertyKey_ProfileLevel };
        let selection = select_profile_level(|profile| unsafe {
            VTSessionSetProperty(self.session.as_ptr(), key, profile.as_cf_value())
        })?;
        match selection.selected {
            Some(H264ProfileLevel::ConstrainedBaseline) => {}
            Some(profile) => {
                tracing::warn!(
                    selected = profile.name(),
                    rejected = %format_rejected_profiles(&selection.rejected),
                    "VideoToolbox rejected preferred H.264 profile; using fallback"
                );
            }
            None => {
                tracing::warn!(
                    rejected = %format_rejected_profiles(&selection.rejected),
                    "VideoToolbox rejected all explicit H.264 profiles; using encoder default"
                );
            }
        }
        Ok(())
    }

    fn set_property_bool(&self, key: *const c_void, value: bool) -> Result<(), String> {
        self.set_property_raw(key, unsafe {
            if value {
                kCFBooleanTrue
            } else {
                kCFBooleanFalse
            }
        })
    }

    fn set_property_i32(&self, key: *const c_void, value: i32) -> Result<(), String> {
        let number = unsafe {
            CFNumberCreate(
                std::ptr::null(),
                CF_NUMBER_SINT32,
                (&value as *const i32).cast(),
            )
        };
        let Some(number) = NonNull::new(number.cast_mut()) else {
            return Err("CFNumberCreate returned null".into());
        };
        let result = self.set_property_raw(key, number.as_ptr());
        unsafe { CFRelease(number.as_ptr()) };
        result
    }

    fn set_property_raw(&self, key: *const c_void, value: *const c_void) -> Result<(), String> {
        let status = unsafe { VTSessionSetProperty(self.session.as_ptr(), key, value) };
        (status == 0)
            .then_some(())
            .ok_or_else(|| format!("VTSessionSetProperty returned {status}"))
    }

    fn encode_bgra(
        &mut self,
        bytes: &[u8],
        source_stride: u32,
        metadata: FrameMetadata,
        force_keyframe: bool,
        fps: u16,
    ) -> Result<Encoded, String> {
        let packed_stride = self.width as usize * 4;
        let source_stride = source_stride as usize;
        let needed = source_stride.saturating_mul(self.height as usize);
        if source_stride < packed_stride || bytes.len() < needed {
            return Err("BGRA payload is smaller than its declared geometry".into());
        }
        let pixel_buffer =
            CVPixelBuffer::create(self.width as usize, self.height as usize, PIXEL_FORMAT_BGRA)
                .map_err(|status| format!("CVPixelBuffer::create returned {status}"))?;
        {
            let mut guard = pixel_buffer
                .lock_read_write()
                .map_err(|status| format!("CVPixelBuffer lock returned {status}"))?;
            let destination_stride = guard.bytes_per_row();
            let destination = guard
                .as_slice_mut()
                .ok_or_else(|| "CVPixelBuffer had no writable base address".to_owned())?;
            for row in 0..self.height as usize {
                let source_start = row * source_stride;
                let destination_start = row * destination_stride;
                destination[destination_start..destination_start + packed_stride]
                    .copy_from_slice(&bytes[source_start..source_start + packed_stride]);
            }
        }

        self.encode_pixel_buffer(&pixel_buffer, metadata, force_keyframe, fps)
    }

    fn encode_pixel_buffer(
        &mut self,
        pixel_buffer: &CVPixelBuffer,
        metadata: FrameMetadata,
        force_keyframe: bool,
        fps: u16,
    ) -> Result<Encoded, String> {
        let dimensions = (
            u32::try_from(pixel_buffer.width()).map_err(|_| "pixel buffer width exceeds u32")?,
            u32::try_from(pixel_buffer.height()).map_err(|_| "pixel buffer height exceeds u32")?,
        );
        if dimensions != self.dimensions() || pixel_buffer.pixel_format() != PIXEL_FORMAT_BGRA {
            return Err("pixel buffer format or dimensions differ from encoder session".into());
        }
        let frame_properties = force_keyframe_dictionary(force_keyframe);
        let metadata = Box::into_raw(Box::new(metadata));
        let timestamp = CMTimeRaw::new(
            i64::try_from(unsafe { (*metadata).presentation_timestamp_us }).unwrap_or(i64::MAX),
            1_000_000,
        );
        let duration = CMTimeRaw::new(1, i32::from(fps.max(1)));
        let status = unsafe {
            VTCompressionSessionEncodeFrame(
                self.session.as_ptr(),
                pixel_buffer.as_ptr(),
                timestamp,
                duration,
                frame_properties.unwrap_or(std::ptr::null()),
                metadata.cast(),
                std::ptr::null_mut(),
            )
        };
        if let Some(dictionary) = frame_properties {
            unsafe { CFRelease(dictionary) };
        }
        if status != 0 {
            unsafe { drop(Box::from_raw(metadata)) };
            return Err(format!("VTCompressionSessionEncodeFrame returned {status}"));
        }
        // Wait for this frame's output before taking the next one. Left
        // asynchronous, a session that falls behind queues frames inside
        // VideoToolbox, each holding its own encoder surface, and the backlog
        // adds latency the mailbox was meant to drop.
        let status =
            unsafe { VTCompressionSessionCompleteFrames(self.session.as_ptr(), timestamp) };
        if status != 0 {
            return Err(format!(
                "VTCompressionSessionCompleteFrames returned {status}"
            ));
        }
        self.context.take()
    }
}

impl SessionEncoder for NativeEncoder {
    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn encode(
        &mut self,
        frame: &EncoderInput,
        metadata: FrameMetadata,
        force_keyframe: bool,
        fps: u16,
    ) -> Result<Encoded, String> {
        match frame {
            EncoderInput::Owned(frame) => self.encode_bgra(
                &frame.bytes,
                frame.bytes_per_row.unwrap_or_default(),
                metadata,
                force_keyframe,
                fps,
            ),
            EncoderInput::PixelBuffer { buffer, .. } => {
                self.encode_pixel_buffer(buffer, metadata, force_keyframe, fps)
            }
        }
    }
}

impl Drop for NativeEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = VTCompressionSessionCompleteFrames(self.session.as_ptr(), CMTimeRaw::INVALID);
            VTCompressionSessionInvalidate(self.session.as_ptr());
            CFRelease(self.session.as_ptr());
        }
        let _ = &self.context;
    }
}

/// Candidate H.264 profile levels ordered from widest decoder compatibility to
/// broadest VideoToolbox encoder support.
///
/// `kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel` (macOS 12+) is
/// rejected with `kVTParameterErr` (`-12902`) or `kVTPropertyNotSupportedErr`
/// (`-12900`) by some macOS VM encoders. Falling back to `Baseline_AutoLevel`
/// and then `Main_AutoLevel` (both macOS 10.9+), and finally leaving the
/// optional `ProfileLevel` property at VideoToolbox's default, restores stream
/// setup while `AllowFrameReordering = false` keeps output free of B-frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum H264ProfileLevel {
    ConstrainedBaseline,
    Baseline,
    Main,
}

impl H264ProfileLevel {
    const FALLBACK_ORDER: [Self; 3] = [Self::ConstrainedBaseline, Self::Baseline, Self::Main];

    const fn name(self) -> &'static str {
        match self {
            Self::ConstrainedBaseline => "H264_ConstrainedBaseline_AutoLevel",
            Self::Baseline => "H264_Baseline_AutoLevel",
            Self::Main => "H264_Main_AutoLevel",
        }
    }

    fn as_cf_value(self) -> *const c_void {
        unsafe {
            match self {
                Self::ConstrainedBaseline => kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel,
                Self::Baseline => kVTProfileLevel_H264_Baseline_AutoLevel,
                Self::Main => kVTProfileLevel_H264_Main_AutoLevel,
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProfileSelection {
    /// Accepted profile, or `None` when every candidate was rejected as
    /// unsupported/invalid parameter and VideoToolbox's default is left in
    /// place.
    selected: Option<H264ProfileLevel>,
    /// Earlier candidates rejected as unsupported/invalid parameter, in order.
    rejected: Vec<(H264ProfileLevel, i32)>,
}

const fn is_profile_rejection(status: i32) -> bool {
    matches!(status, VT_PROPERTY_NOT_SUPPORTED_ERR | VT_PARAMETER_ERR)
}

fn select_profile_level(
    mut try_set: impl FnMut(H264ProfileLevel) -> i32,
) -> Result<ProfileSelection, String> {
    let mut rejected = Vec::new();
    for profile in H264ProfileLevel::FALLBACK_ORDER {
        let status = try_set(profile);
        if status == 0 {
            return Ok(ProfileSelection {
                selected: Some(profile),
                rejected,
            });
        }
        if is_profile_rejection(status) {
            rejected.push((profile, status));
            continue;
        }
        let message = if rejected.is_empty() {
            format!(
                "VTSessionSetProperty(ProfileLevel={}) returned {status}",
                profile.name()
            )
        } else {
            format!(
                "VTSessionSetProperty(ProfileLevel={}) returned {status} (after rejecting {})",
                profile.name(),
                format_rejected_profiles(&rejected)
            )
        };
        return Err(message);
    }
    Ok(ProfileSelection {
        selected: None,
        rejected,
    })
}

fn format_rejected_profiles(rejected: &[(H264ProfileLevel, i32)]) -> String {
    rejected
        .iter()
        .map(|(profile, status)| format!("{} ({status})", profile.name()))
        .collect::<Vec<_>>()
        .join(", ")
}

fn force_keyframe_dictionary(force: bool) -> Option<*const c_void> {
    if !force {
        return None;
    }
    let keys = [unsafe { kVTEncodeFrameOptionKey_ForceKeyFrame }];
    let values = [unsafe { kCFBooleanTrue }];
    NonNull::new(unsafe {
        CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            1,
            std::ptr::null(),
            std::ptr::null(),
        )
        .cast_mut()
    })
    .map(|dictionary| dictionary.as_ptr().cast_const())
}

unsafe extern "C" fn compression_output_callback(
    output_refcon: *mut c_void,
    source_refcon: *mut c_void,
    status: i32,
    info_flags: u32,
    sample_buffer: *mut c_void,
) {
    let metadata = (!source_refcon.is_null())
        .then(|| unsafe { Box::from_raw(source_refcon.cast::<FrameMetadata>()) });
    let Some(metadata) = metadata else {
        return;
    };
    if output_refcon.is_null() {
        return;
    }
    let context = unsafe { &*output_refcon.cast::<CallbackContext>() };
    if status != 0 {
        context.set(Err(format!("the output callback got status {status}")));
        return;
    }
    if info_flags & VT_ENCODE_INFO_FRAME_DROPPED != 0 {
        context.set(Ok(Encoded::Dropped));
        return;
    }
    let sample = (!sample_buffer.is_null())
        .then(|| unsafe { CMSampleBuffer::from_raw_retained(sample_buffer) })
        .flatten();
    let Some(sample) = sample else {
        context.set(Err("the output callback got no sample".into()));
        return;
    };
    let Some((bytes, keyframe)) = encoded_annex_b(&sample) else {
        context.set(Err("the output is not a valid H.264 access unit".into()));
        return;
    };
    context.sink.on_event(CaptureEvent::Frame(OwnedFrame {
        bytes: bytes.into(),
        format: PixelFormat::H264AnnexB,
        width_px: metadata.width_px,
        height_px: metadata.height_px,
        bytes_per_row: None,
        capture_timestamp_us: metadata.capture_timestamp_us,
        encode_duration_us: Some(
            u32::try_from(metadata.encode_started_at.elapsed().as_micros()).unwrap_or(u32::MAX),
        ),
        codec_epoch: metadata.codec_epoch,
        keyframe,
    }));
}

fn encoded_annex_b(sample: &CMSampleBuffer) -> Option<(Vec<u8>, bool)> {
    let format = sample.format_description()?;
    let mut first_parameter_set = std::ptr::null();
    let mut first_parameter_set_size = 0usize;
    let mut parameter_set_count = 0usize;
    let mut nal_header_length = 0i32;
    let status = unsafe {
        CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            format.as_ptr(),
            0,
            &mut first_parameter_set,
            &mut first_parameter_set_size,
            &mut parameter_set_count,
            &mut nal_header_length,
        )
    };
    if status != 0 || !(1..=4).contains(&nal_header_length) {
        return None;
    }
    let block = sample.data_buffer()?;
    let avcc = block.copy_data_bytes(0, block.data_length())?;
    let (mut annex_b, keyframe) = avcc_to_annex_b(&avcc, nal_header_length as usize)?;
    if keyframe {
        let mut config = Vec::new();
        for index in 0..parameter_set_count {
            let mut pointer = std::ptr::null();
            let mut size = 0usize;
            let parameter_status = unsafe {
                CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    format.as_ptr(),
                    index,
                    &mut pointer,
                    &mut size,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if parameter_status != 0 || pointer.is_null() || size == 0 {
                return None;
            }
            config.extend_from_slice(&[0, 0, 0, 1]);
            // VideoToolbox's SPS has no VUI, so it never says that this
            // session does not reorder; see h264_low_latency_sps.
            let parameter_set = unsafe { std::slice::from_raw_parts(pointer, size) };
            config.extend_from_slice(&cua_media_codec::bitstream::h264_low_latency_sps(
                parameter_set,
            ));
        }
        config.append(&mut annex_b);
        annex_b = config;
    }
    Some((annex_b, keyframe))
}

fn avcc_to_annex_b(avcc: &[u8], nal_header_length: usize) -> Option<(Vec<u8>, bool)> {
    if !(1..=4).contains(&nal_header_length) {
        return None;
    }
    let mut offset = 0usize;
    let mut output = Vec::with_capacity(avcc.len().saturating_add(16));
    let mut keyframe = false;
    while offset < avcc.len() {
        let header_end = offset.checked_add(nal_header_length)?;
        let header = avcc.get(offset..header_end)?;
        let length = header
            .iter()
            .fold(0usize, |value, byte| (value << 8) | usize::from(*byte));
        offset = header_end;
        let end = offset.checked_add(length)?;
        let nal = avcc.get(offset..end)?;
        if nal.is_empty() {
            return None;
        }
        keyframe |= nal[0] & 0x1f == 5;
        output.extend_from_slice(&[0, 0, 0, 1]);
        output.extend_from_slice(nal);
        offset = end;
    }
    (!output.is_empty()).then_some((output, keyframe))
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn profile_selection_keeps_constrained_baseline_when_accepted() {
        let mut tried = Vec::new();
        let selection = select_profile_level(|profile| {
            tried.push(profile);
            0
        })
        .unwrap();
        assert_eq!(tried, [H264ProfileLevel::ConstrainedBaseline]);
        assert_eq!(
            selection,
            ProfileSelection {
                selected: Some(H264ProfileLevel::ConstrainedBaseline),
                rejected: Vec::new(),
            }
        );
    }

    #[test]
    fn profile_selection_falls_back_to_baseline_on_parameter_error() {
        let mut tried = Vec::new();
        let selection = select_profile_level(|profile| {
            tried.push(profile);
            match profile {
                H264ProfileLevel::ConstrainedBaseline => VT_PARAMETER_ERR,
                H264ProfileLevel::Baseline => 0,
                H264ProfileLevel::Main => unreachable!("should stop once Baseline succeeds"),
            }
        })
        .unwrap();
        assert_eq!(
            tried,
            [
                H264ProfileLevel::ConstrainedBaseline,
                H264ProfileLevel::Baseline,
            ]
        );
        assert_eq!(
            selection,
            ProfileSelection {
                selected: Some(H264ProfileLevel::Baseline),
                rejected: vec![(H264ProfileLevel::ConstrainedBaseline, VT_PARAMETER_ERR)],
            }
        );
    }

    #[test]
    fn profile_selection_falls_back_to_main_after_parameter_and_unsupported_errors() {
        let mut tried = Vec::new();
        let selection = select_profile_level(|profile| {
            tried.push(profile);
            match profile {
                H264ProfileLevel::ConstrainedBaseline => VT_PARAMETER_ERR,
                H264ProfileLevel::Baseline => VT_PROPERTY_NOT_SUPPORTED_ERR,
                H264ProfileLevel::Main => 0,
            }
        })
        .unwrap();
        assert_eq!(tried, H264ProfileLevel::FALLBACK_ORDER);
        assert_eq!(
            selection,
            ProfileSelection {
                selected: Some(H264ProfileLevel::Main),
                rejected: vec![
                    (H264ProfileLevel::ConstrainedBaseline, VT_PARAMETER_ERR),
                    (H264ProfileLevel::Baseline, VT_PROPERTY_NOT_SUPPORTED_ERR),
                ],
            }
        );
    }

    #[test]
    fn profile_selection_uses_default_when_all_candidates_are_rejected() {
        let mut tried = Vec::new();
        let selection = select_profile_level(|profile| {
            tried.push(profile);
            match profile {
                H264ProfileLevel::ConstrainedBaseline => VT_PARAMETER_ERR,
                H264ProfileLevel::Baseline => VT_PROPERTY_NOT_SUPPORTED_ERR,
                H264ProfileLevel::Main => VT_PARAMETER_ERR,
            }
        })
        .unwrap();
        assert_eq!(tried, H264ProfileLevel::FALLBACK_ORDER);
        assert_eq!(
            selection,
            ProfileSelection {
                selected: None,
                rejected: vec![
                    (H264ProfileLevel::ConstrainedBaseline, VT_PARAMETER_ERR),
                    (H264ProfileLevel::Baseline, VT_PROPERTY_NOT_SUPPORTED_ERR),
                    (H264ProfileLevel::Main, VT_PARAMETER_ERR),
                ],
            }
        );
    }

    #[test]
    fn profile_selection_fails_immediately_on_fatal_error() {
        for fatal in [-12901, -12903, -12911, -12912] {
            let mut tried = Vec::new();
            let error = select_profile_level(|profile| {
                tried.push(profile);
                fatal
            })
            .unwrap_err();
            assert_eq!(tried, [H264ProfileLevel::ConstrainedBaseline]);
            assert!(
                error.contains(&fatal.to_string()),
                "error {error:?} omitted status {fatal}"
            );
            assert!(
                error.contains(H264ProfileLevel::ConstrainedBaseline.name()),
                "error {error:?} omitted profile name"
            );
        }

        // Fatal failure after an earlier rejection reports both and stops before Main.
        let mut tried = Vec::new();
        let error = select_profile_level(|profile| {
            tried.push(profile);
            match profile {
                H264ProfileLevel::ConstrainedBaseline => VT_PARAMETER_ERR,
                H264ProfileLevel::Baseline => -12911,
                H264ProfileLevel::Main => unreachable!("must not swallow fatal Baseline error"),
            }
        })
        .unwrap_err();
        assert_eq!(
            tried,
            [
                H264ProfileLevel::ConstrainedBaseline,
                H264ProfileLevel::Baseline,
            ]
        );
        assert!(error.contains("-12911"), "error: {error}");
        assert!(error.contains("-12902"), "error: {error}");
        assert!(error.contains("H264_Baseline_AutoLevel"), "error: {error}");
        assert!(
            error.contains("H264_ConstrainedBaseline_AutoLevel"),
            "error: {error}"
        );
    }

    #[test]
    fn low_latency_sps_rewrites_baseline_and_main_profiles() {
        // Valid VideoToolbox SPS layouts without VUI (1920x1080) and with
        // BT.709 VUI (320x240, bitstream_restriction_flag = 0). Per H.264
        // 7.3.2.1.1, Baseline (66 = 0x42) and Main (77 = 0x4d) share the same
        // syntax after profile_idc and constraint_flags.
        const NO_VUI: [u8; 11] = [
            0x27, 0x42, 0xc0, 0x28, 0xab, 0x40, 0x3c, 0x01, 0x13, 0xf2, 0xa0,
        ];
        const WITH_VUI: [u8; 13] = [
            0x27, 0x42, 0xc0, 0x0d, 0xab, 0x40, 0xa0, 0xfd, 0x35, 0x01, 0x01, 0x01, 0x02,
        ];
        for (label, profile_idc, constraints) in [
            ("Baseline (0x00)", 0x42, 0x00),
            ("Baseline (0x80)", 0x42, 0x80),
            ("Main (0x00)", 0x4d, 0x00),
            ("Main (0x40)", 0x4d, 0x40),
        ] {
            for (kind, template) in [
                ("no-vui", NO_VUI.as_slice()),
                ("with-vui", WITH_VUI.as_slice()),
            ] {
                let mut sps = template.to_vec();
                sps[1] = profile_idc;
                sps[2] = constraints;
                assert_eq!(
                    cua_media_codec::bitstream::h264_sps_max_num_reorder_frames(&sps),
                    None,
                    "{label} {kind}"
                );
                let patched = cua_media_codec::bitstream::h264_low_latency_sps(&sps);
                assert!(
                    matches!(patched, Cow::Owned(_)),
                    "{label} {kind}: expected SPS rewrite"
                );
                assert_eq!(
                    &patched[..4],
                    &sps[..4],
                    "{label} {kind}: profile/constraint/level header changed"
                );
                assert_eq!(
                    cua_media_codec::bitstream::h264_sps_max_num_reorder_frames(&patched),
                    Some(0),
                    "{label} {kind}"
                );
                assert!(
                    matches!(
                        cua_media_codec::bitstream::h264_low_latency_sps(&patched),
                        Cow::Borrowed(_)
                    ),
                    "{label} {kind}: rewrite should be idempotent"
                );
            }
        }
    }

    #[test]
    fn avcc_conversion_marks_idr_and_rejects_truncation() {
        let input = [0, 0, 0, 2, 0x65, 0xaa, 0, 0, 0, 2, 0x41, 0xbb];
        let (output, keyframe) = avcc_to_annex_b(&input, 4).unwrap();
        assert!(keyframe);
        assert_eq!(output, [0, 0, 0, 1, 0x65, 0xaa, 0, 0, 0, 1, 0x41, 0xbb]);
        assert!(avcc_to_annex_b(&input[..5], 4).is_none());
    }

    #[test]
    fn mailbox_replaces_obsolete_frames_and_forces_recovery() {
        let mailbox = EncoderMailbox::new();
        mailbox.submit(EncoderInput::Owned(frame(1, 64, 64)));
        mailbox.submit(EncoderInput::Owned(frame(2, 64, 64)));
        let (latest, force) = mailbox.take().unwrap();
        assert_eq!(latest.capture_timestamp_us(), 2);
        assert!(force);
        assert_eq!(
            mailbox
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .replaced_frames,
            1
        );
    }

    #[test]
    fn mailbox_retains_the_native_pixel_buffer_without_copying() {
        let mailbox = EncoderMailbox::new();
        let buffer = CVPixelBuffer::create(64, 64, PIXEL_FORMAT_BGRA).unwrap();
        let expected = buffer.as_ptr();
        mailbox.submit(EncoderInput::PixelBuffer {
            buffer,
            width_px: 64,
            height_px: 64,
            capture_timestamp_us: 7,
        });

        let (latest, force) = mailbox.take().unwrap();

        let EncoderInput::PixelBuffer { buffer, .. } = latest else {
            panic!("expected a native pixel buffer");
        };
        assert_eq!(buffer.as_ptr(), expected);
        assert!(!force);
    }

    #[test]
    fn keyframe_request_replays_the_last_static_frame() {
        let mailbox = EncoderMailbox::new();
        mailbox.submit(EncoderInput::Owned(frame(7, 64, 64)));
        let (initial, force) = mailbox.take().unwrap();
        assert_eq!(initial.capture_timestamp_us(), 7);
        assert!(!force);

        mailbox.request_keyframe();
        let (replayed, force) = mailbox.take().unwrap();
        assert_eq!(replayed.capture_timestamp_us(), 7);
        assert!(force);
    }

    /// What VideoToolbox reports for a frame it skipped is not a failure.
    #[test]
    fn a_dropped_frame_is_told_apart_from_a_failed_one() {
        let events = Arc::new(Events::default());
        let context = CallbackContext::new(events.clone());
        let output = |status, info_flags| {
            let metadata = Box::new(FrameMetadata {
                codec_epoch: 1,
                width_px: 64,
                height_px: 64,
                capture_timestamp_us: 1,
                presentation_timestamp_us: 1,
                encode_started_at: Instant::now(),
            });
            // SAFETY: the callback takes back the boxed metadata and only
            // borrows the context, which outlives the call.
            unsafe {
                compression_output_callback(
                    std::ptr::from_ref(&context).cast_mut().cast(),
                    Box::into_raw(metadata).cast(),
                    status,
                    info_flags,
                    std::ptr::null_mut(),
                );
            }
            context.take()
        };
        assert_eq!(
            output(0, VT_ENCODE_INFO_FRAME_DROPPED),
            Ok(Encoded::Dropped)
        );
        assert!(output(0, 0).is_err());
        assert!(output(-12_903, 0).unwrap_err().contains("-12903"));
        assert!(events.0.lock().unwrap().is_empty());
    }

    #[derive(Default)]
    struct Events(Mutex<Vec<CaptureEvent>>);

    impl CaptureSink for Events {
        fn on_event(&self, event: CaptureEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    /// Answers each encode with the next scripted outcome, and closes the
    /// mailbox after the last one.
    struct ScriptedEncoder<'a> {
        outcomes: &'a Mutex<std::collections::VecDeque<Result<Encoded, String>>>,
        /// The epoch, capture time and keyframe request of each encode.
        encoded: &'a Mutex<Vec<(u64, u64, bool)>>,
        mailbox: &'a EncoderMailbox,
    }

    impl SessionEncoder for ScriptedEncoder<'_> {
        fn dimensions(&self) -> (u32, u32) {
            (64, 64)
        }

        fn encode(
            &mut self,
            _: &EncoderInput,
            metadata: FrameMetadata,
            force_keyframe: bool,
            _: u16,
        ) -> Result<Encoded, String> {
            self.encoded.lock().unwrap().push((
                metadata.codec_epoch,
                metadata.capture_timestamp_us,
                force_keyframe,
            ));
            let mut outcomes = self.outcomes.lock().unwrap();
            let outcome = outcomes.pop_front().expect("a scripted outcome");
            if outcomes.is_empty() {
                self.mailbox.close();
            }
            outcome
        }
    }

    /// Submit one frame, as a static screen does, and encode it with the
    /// scripted outcomes. Returns the encodes and the reported suspensions.
    fn encode_static_frame(
        outcomes: Vec<Result<Encoded, String>>,
    ) -> (Vec<(u64, u64, bool)>, usize) {
        let outcomes = Mutex::new(outcomes.into());
        let encoded = Mutex::new(Vec::new());
        let mailbox = EncoderMailbox::new();
        let events = Arc::new(Events::default());
        mailbox.submit(EncoderInput::Owned(frame(7, 64, 64)));
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let sink: Arc<dyn CaptureSink> = events.clone();
                encoder_loop(30, &sink, &mailbox, |_, _| {
                    Ok(ScriptedEncoder {
                        outcomes: &outcomes,
                        encoded: &encoded,
                        mailbox: &mailbox,
                    })
                });
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while !worker.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            mailbox.close();
        });
        let suspended = events.0.lock().unwrap().len();
        (encoded.into_inner().unwrap(), suspended)
    }

    /// A dropped frame is encoded again in the same session, still as the
    /// keyframe it had to be, and viewers are not told the capture failed.
    #[test]
    fn a_dropped_static_frame_is_encoded_again_as_the_keyframe_it_owed() {
        let (encoded, suspended) =
            encode_static_frame(vec![Ok(Encoded::Dropped), Ok(Encoded::Emitted)]);
        assert_eq!(encoded, [(1, 7, true), (1, 7, true)]);
        assert_eq!(suspended, 0);
    }

    /// A failed frame is encoded again in a new session, and its failure is
    /// reported once however often it repeats.
    #[test]
    fn a_failed_static_frame_is_encoded_again_in_a_new_session() {
        let (encoded, suspended) = encode_static_frame(vec![
            Err("one".into()),
            Err("two".into()),
            Ok(Encoded::Emitted),
        ]);
        assert_eq!(encoded, [(1, 7, true), (2, 7, true), (3, 7, true)]);
        assert_eq!(suspended, 1);
    }

    #[test]
    fn a_retry_gives_way_to_a_newer_frame_and_to_close() {
        let mailbox = EncoderMailbox::new();
        mailbox.submit(EncoderInput::Owned(frame(2, 64, 64)));
        let started = Instant::now();
        let retried = || EncoderInput::Owned(frame(1, 64, 64));
        mailbox.retry(retried(), true, Duration::from_secs(60));
        let (latest, force) = mailbox.take().unwrap();
        assert_eq!((latest.capture_timestamp_us(), force), (2, true));
        mailbox.close();
        mailbox.retry(retried(), true, Duration::from_secs(60));
        assert!(mailbox.take().is_none());
        assert!(started.elapsed() < Duration::from_secs(30));
        assert_eq!(
            retry_delay(Duration::from_millis(100), 40),
            Duration::from_secs(2)
        );
    }

    struct Sink(mpsc::Sender<OwnedFrame>);

    impl CaptureSink for Sink {
        fn on_event(&self, event: CaptureEvent) {
            if let CaptureEvent::Frame(frame) = event {
                let _ = self.0.send(frame);
            }
        }
    }

    #[test]
    fn videotoolbox_encodes_idr_recovery_and_new_codec_epochs() {
        let (tx, rx) = mpsc::channel();
        let encoder = MacosH264Encoder::start(15, None, Arc::new(Sink(tx))).unwrap();
        encoder.on_event(CaptureEvent::Frame(frame(1, 64, 64)));
        // A cold VideoToolbox session can take seconds to emit its first
        // frame while the rest of the suite loads the machine.
        let encoded = match rx.recv_timeout(std::time::Duration::from_secs(20)) {
            Ok(encoded) => encoded,
            Err(mpsc::RecvTimeoutError::Timeout) if std::env::var_os("CI").is_some() => {
                eprintln!(
                    "VideoToolbox produced no output on the headless CI runner; \
                     deterministic Annex B and mailbox tests still ran"
                );
                return;
            }
            Err(error) => panic!("VideoToolbox produced no output: {error:?}"),
        };
        assert_eq!(encoded.format, PixelFormat::H264AnnexB);
        assert!(encoded.keyframe);
        assert_eq!(encoded.codec_epoch, 1);
        assert!(encoded.bytes.starts_with(&[0, 0, 0, 1]));
        assert!(encoded.bytes.len() < 64 * 64 * 4);
        let nal_types = annex_b_nal_types(&encoded.bytes);
        assert!(nal_types.contains(&7), "keyframe omitted SPS");
        assert!(nal_types.contains(&8), "keyframe omitted PPS");
        assert!(nal_types.contains(&5), "keyframe omitted IDR");
        // The SPS carries VUI bitstream_restriction saying no frame is
        // reordered, so decoders that follow the spec output each frame at once.
        let sps_nals: Vec<&[u8]> = cua_media_codec::bitstream::annex_b_nals(&encoded.bytes)
            .into_iter()
            .filter(|nal| {
                cua_media_codec::bitstream::nal_type(cua_media_codec::VideoCodec::H264, nal)
                    == Some(7)
            })
            .collect();
        assert!(!sps_nals.is_empty(), "keyframe omitted SPS");
        for nal in sps_nals {
            assert_eq!(
                cua_media_codec::bitstream::h264_sps_max_num_reorder_frames(nal),
                Some(0),
                "keyframe SPS does not declare max_num_reorder_frames = 0"
            );
        }

        encoder.request_keyframe();
        let recovered = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("VideoToolbox did not replay the static recovery frame");
        assert!(recovered.keyframe);
        assert_eq!(recovered.codec_epoch, 1);

        encoder.on_event(CaptureEvent::Frame(frame(3, 32, 32)));
        let resized = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("VideoToolbox produced no resized frame");
        assert!(resized.keyframe);
        assert_eq!(resized.codec_epoch, 2);
    }

    /// Each submission completes before the next is taken, so VideoToolbox
    /// never holds a backlog of frames (each one an encoder surface) for a
    /// session that encodes slower than it captures.
    #[test]
    fn videotoolbox_emits_each_frame_before_the_next_is_submitted() {
        let (tx, rx) = mpsc::channel();
        let mut encoder = NativeEncoder::new(64, 64, 30, None, Arc::new(Sink(tx))).unwrap();
        for timestamp in 1..=3 {
            let input = frame(timestamp, 64, 64);
            let metadata = FrameMetadata {
                codec_epoch: 1,
                width_px: 64,
                height_px: 64,
                capture_timestamp_us: timestamp,
                presentation_timestamp_us: timestamp,
                encode_started_at: Instant::now(),
            };
            encoder
                .encode_bgra(&input.bytes, 256, metadata, timestamp == 1, 30)
                .unwrap();
            match rx.try_recv() {
                Ok(encoded) => assert_eq!(encoded.capture_timestamp_us, timestamp),
                Err(_) if std::env::var_os("CI").is_some() => {
                    eprintln!("VideoToolbox produced no output on the headless CI runner");
                    return;
                }
                Err(error) => panic!("frame {timestamp} still in flight: {error:?}"),
            }
        }
    }

    #[test]
    fn videotoolbox_candidate_profiles_link_and_emit_low_latency_sps() {
        let key = unsafe { kVTCompressionPropertyKey_ProfileLevel };
        assert!(!key.is_null());
        for profile in H264ProfileLevel::FALLBACK_ORDER {
            let value = profile.as_cf_value();
            assert!(!value.is_null(), "{} symbol was null", profile.name());
            let (tx, rx) = mpsc::channel();
            let mut encoder = NativeEncoder::create(64, 64, Arc::new(Sink(tx))).unwrap();
            encoder.configure_common(15, None).unwrap();
            let status = unsafe { VTSessionSetProperty(encoder.session.as_ptr(), key, value) };
            if is_profile_rejection(status) {
                continue;
            }
            assert_eq!(
                status,
                0,
                "{} returned unexpected status {status}",
                profile.name()
            );
            encoder.prepare().unwrap();
            let input = frame(1, 64, 64);
            let metadata = FrameMetadata {
                codec_epoch: 1,
                width_px: 64,
                height_px: 64,
                capture_timestamp_us: 1,
                presentation_timestamp_us: 1,
                encode_started_at: Instant::now(),
            };
            encoder
                .encode_bgra(&input.bytes, 256, metadata, true, 15)
                .unwrap();
            let encoded = match rx.try_recv() {
                Ok(encoded) => encoded,
                Err(_) if std::env::var_os("CI").is_some() => {
                    eprintln!(
                        "VideoToolbox produced no output for {} on the headless CI runner",
                        profile.name()
                    );
                    continue;
                }
                Err(error) => panic!("{} emitted no output: {error:?}", profile.name()),
            };
            assert!(encoded.keyframe, "{} did not emit IDR", profile.name());
            let sps_nals: Vec<&[u8]> = cua_media_codec::bitstream::annex_b_nals(&encoded.bytes)
                .into_iter()
                .filter(|nal| {
                    cua_media_codec::bitstream::nal_type(cua_media_codec::VideoCodec::H264, nal)
                        == Some(7)
                })
                .collect();
            assert!(!sps_nals.is_empty(), "{} omitted SPS", profile.name());
            for nal in sps_nals {
                assert_eq!(
                    cua_media_codec::bitstream::h264_sps_max_num_reorder_frames(nal),
                    Some(0),
                    "{} SPS did not declare max_num_reorder_frames = 0",
                    profile.name()
                );
            }
        }
    }

    fn frame(timestamp: u64, width: u32, height: u32) -> OwnedFrame {
        OwnedFrame {
            bytes: vec![0x80; width as usize * height as usize * 4].into(),
            format: PixelFormat::Bgra8,
            width_px: width,
            height_px: height,
            bytes_per_row: Some(width * 4),
            capture_timestamp_us: timestamp,
            encode_duration_us: None,
            codec_epoch: 1,
            keyframe: true,
        }
    }

    fn annex_b_nal_types(bytes: &[u8]) -> Vec<u8> {
        let mut types = Vec::new();
        let mut offset = 0usize;
        while offset + 3 < bytes.len() {
            let header = if bytes[offset..].starts_with(&[0, 0, 0, 1]) {
                Some(offset + 4)
            } else if bytes[offset..].starts_with(&[0, 0, 1]) {
                Some(offset + 3)
            } else {
                None
            };
            if let Some(header) = header {
                if let Some(byte) = bytes.get(header) {
                    types.push(byte & 0x1f);
                }
            }
            offset += 1;
        }
        types
    }
}
