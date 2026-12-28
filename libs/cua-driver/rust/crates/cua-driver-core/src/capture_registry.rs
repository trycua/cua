// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Bounded, immutable screenshot storage for later coordinate-bound actions.
//!
//! A session's SnapshotRing owns its captures. The registry retains the exact
//! delivered pixels and their mapping to one target. Authorization and live
//! geometry checks precede the atomic admission of a complete action.
//! Expired captures are pruned lazily on access and by `CaptureService::prune_expired`.

use image::{ImageDecoder, Limits};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::io::Cursor;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use thiserror::Error;
use uuid::Uuid;

pub(crate) const DEFAULT_MAX_CAPTURE_BYTES: usize = 64 * 1024 * 1024;

/// How many recently expired or evicted ids the registry remembers, so a late
/// lookup says "expired, take a fresh capture" instead of "unknown". An id is
/// 24 bytes, and a session that mints captures in a burst can turn over far
/// more than `max_captures` ids between two calls of an agent.
const EXPIRED_ID_MEMORY: usize = 1024;

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub struct CaptureId {
    namespace: [u8; 16],
    sequence: u64,
}

impl fmt::Debug for CaptureId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("CaptureId(")?;
        fmt::Display::fmt(self, formatter)?;
        formatter.write_str(")")
    }
}

impl fmt::Display for CaptureId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("capture_")?;
        for byte in self.namespace {
            write!(formatter, "{byte:02x}")?;
        }
        write!(formatter, "_{:016x}", self.sequence)
    }
}

#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
pub enum CaptureIdParseError {
    #[error("capture id has an invalid format")]
    InvalidFormat,
}

impl FromStr for CaptureId {
    type Err = CaptureIdParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let value = value
            .strip_prefix("capture_")
            .ok_or(CaptureIdParseError::InvalidFormat)?;
        let (namespace, sequence) = value
            .split_once('_')
            .ok_or(CaptureIdParseError::InvalidFormat)?;
        if namespace.len() != 32 || sequence.len() != 16 {
            return Err(CaptureIdParseError::InvalidFormat);
        }
        let mut namespace_bytes = [0_u8; 16];
        for (index, byte) in namespace_bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&namespace[index * 2..index * 2 + 2], 16)
                .map_err(|_| CaptureIdParseError::InvalidFormat)?;
        }
        let sequence =
            u64::from_str_radix(sequence, 16).map_err(|_| CaptureIdParseError::InvalidFormat)?;
        Ok(Self {
            namespace: namespace_bytes,
            sequence,
        })
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct ContentDigest([u8; 32]);

impl ContentDigest {
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn hex(&self) -> String {
        self.0.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

impl fmt::Debug for ContentDigest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("sha256:")?;
        for byte in self.0 {
            write!(formatter, "{byte:02x}")?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum CaptureTarget {
    Window {
        pid: u32,
        window_id: u64,
    },
    PrimaryDesktop,
    /// Viewport pixels never authorize native window or desktop input.
    BrowserTab {
        target_id: String,
        tab_id: String,
    },
}

impl CaptureTarget {
    fn validate(&self) -> Result<(), CaptureStoreError> {
        match self {
            Self::Window { pid, window_id } if *pid == 0 || *window_id == 0 => {
                Err(CaptureStoreError::InvalidTarget)
            }
            Self::BrowserTab { target_id, tab_id } if target_id.is_empty() || tab_id.is_empty() => {
                Err(CaptureStoreError::InvalidTarget)
            }
            _ => Ok(()),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EncodedScreenshotDimensions {
    width: u32,
    height: u32,
}

impl EncodedScreenshotDimensions {
    pub fn new(width: u32, height: u32) -> Result<Self, CaptureStoreError> {
        if width == 0 || height == 0 {
            return Err(CaptureStoreError::InvalidEncodedDimensions);
        }
        Ok(Self { width, height })
    }

    pub fn width(self) -> u32 {
        self.width
    }

    pub fn height(self) -> u32 {
        self.height
    }
}

/// Dimensions of the full-resolution native frame used by action coordinates.
///
/// These may differ from [`EncodedScreenshotDimensions`] when a screenshot is
/// downscaled. They are metadata for later integration; this inert registry
/// does not claim that the action frame matches the target's current bounds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativeActionDimensions {
    width: u32,
    height: u32,
}

impl NativeActionDimensions {
    pub fn new(width: u32, height: u32) -> Result<Self, CaptureStoreError> {
        if width == 0 || height == 0 {
            return Err(CaptureStoreError::InvalidNativeActionDimensions);
        }
        Ok(Self { width, height })
    }

    pub fn width(self) -> u32 {
        self.width
    }

    pub fn height(self) -> u32 {
        self.height
    }
}

/// Continuous affine mapping from screenshot pixels to action coordinates.
///
/// For a screenshot point `(x, y)`, the action point is:
/// `((m11*x) + (m12*y) + tx, (m21*x) + (m22*y) + ty)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScreenshotToActionTransform {
    m11: f64,
    m12: f64,
    m21: f64,
    m22: f64,
    tx: f64,
    ty: f64,
}

impl ScreenshotToActionTransform {
    pub fn new(
        m11: f64,
        m12: f64,
        m21: f64,
        m22: f64,
        tx: f64,
        ty: f64,
    ) -> Result<Self, CaptureStoreError> {
        let values = [m11, m12, m21, m22, tx, ty];
        let determinant = m11.mul_add(m22, -(m12 * m21));
        if values.iter().any(|value| !value.is_finite())
            || !determinant.is_finite()
            || determinant.abs() <= f64::EPSILON
        {
            return Err(CaptureStoreError::InvalidTransform);
        }
        Ok(Self {
            m11,
            m12,
            m21,
            m22,
            tx,
            ty,
        })
    }

    pub fn identity() -> Self {
        Self {
            m11: 1.0,
            m12: 0.0,
            m21: 0.0,
            m22: 1.0,
            tx: 0.0,
            ty: 0.0,
        }
    }

    pub fn apply(self, x: f64, y: f64) -> (f64, f64) {
        (
            self.m11.mul_add(x, self.m12.mul_add(y, self.tx)),
            self.m21.mul_add(x, self.m22.mul_add(y, self.ty)),
        )
    }

    pub fn coefficients(self) -> [f64; 6] {
        [self.m11, self.m12, self.m21, self.m22, self.tx, self.ty]
    }

    fn validate_extent(
        self,
        dimensions: EncodedScreenshotDimensions,
    ) -> Result<(), CaptureStoreError> {
        let max_x = f64::from(dimensions.width.saturating_sub(1));
        let max_y = f64::from(dimensions.height.saturating_sub(1));
        for (x, y) in [(0.0, 0.0), (max_x, 0.0), (0.0, max_y), (max_x, max_y)] {
            let (action_x, action_y) = self.apply(x, y);
            if !action_x.is_finite() || !action_y.is_finite() {
                return Err(CaptureStoreError::InvalidTransformExtent);
            }
        }
        Ok(())
    }

    /// Compose two mappings, applying `self` first and `next` second.
    pub fn then(self, next: Self) -> Result<Self, CaptureStoreError> {
        Self::new(
            next.m11.mul_add(self.m11, next.m12 * self.m21),
            next.m11.mul_add(self.m12, next.m12 * self.m22),
            next.m21.mul_add(self.m11, next.m22 * self.m21),
            next.m21.mul_add(self.m12, next.m22 * self.m22),
            next.m11
                .mul_add(self.tx, next.m12.mul_add(self.ty, next.tx)),
            next.m21
                .mul_add(self.tx, next.m22.mul_add(self.ty, next.ty)),
        )
    }
}

#[derive(Clone, Eq, Hash, PartialEq)]
pub struct CaptureBinding {
    runtime_generation: u64,
    session_id: Arc<str>,
    session_generation: u64,
}

impl fmt::Debug for CaptureBinding {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CaptureBinding")
            .field("runtime_generation", &self.runtime_generation)
            .field("session_id", &"[redacted]")
            .field("session_generation", &self.session_generation)
            .finish()
    }
}

impl CaptureBinding {
    pub fn new(
        runtime_generation: u64,
        session_id: impl Into<Arc<str>>,
        session_generation: u64,
    ) -> Result<Self, CaptureStoreError> {
        let session_id = session_id.into();
        if runtime_generation == 0 || session_generation == 0 || session_id.trim().is_empty() {
            return Err(CaptureStoreError::InvalidBinding);
        }
        Ok(Self {
            runtime_generation,
            session_id,
            session_generation,
        })
    }

    pub fn runtime_generation(&self) -> u64 {
        self.runtime_generation
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn session_generation(&self) -> u64 {
        self.session_generation
    }
}

pub trait MonotonicClock: Send + Sync + 'static {
    fn now(&self) -> Duration;
}

#[derive(Debug)]
pub struct SystemMonotonicClock {
    origin: Instant,
}

impl SystemMonotonicClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for SystemMonotonicClock {
    fn default() -> Self {
        Self::new()
    }
}

impl MonotonicClock for SystemMonotonicClock {
    fn now(&self) -> Duration {
        self.origin.elapsed()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CaptureRegistryConfig {
    pub max_captures: usize,
    pub max_total_bytes: usize,
    pub max_encoded_width: u32,
    pub max_encoded_height: u32,
    pub max_decoded_bytes: u64,
    pub ttl: Duration,
}

impl CaptureRegistryConfig {
    fn validate(self) -> Result<Self, CaptureStoreError> {
        if self.max_captures == 0
            || self.max_total_bytes == 0
            || self.max_encoded_width == 0
            || self.max_encoded_height == 0
            || self.max_decoded_bytes == 0
            || self.ttl.is_zero()
        {
            return Err(CaptureStoreError::InvalidConfig);
        }
        Ok(self)
    }
}

impl Default for CaptureRegistryConfig {
    fn default() -> Self {
        Self {
            max_captures: 32,
            max_total_bytes: DEFAULT_MAX_CAPTURE_BYTES,
            max_encoded_width: 16_384,
            max_encoded_height: 16_384,
            max_decoded_bytes: 512 * 1024 * 1024,
            ttl: Duration::from_secs(60),
        }
    }
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum CaptureStoreError {
    #[error("capture registry limits and ttl must be non-zero")]
    InvalidConfig,
    #[error("capture binding is invalid")]
    InvalidBinding,
    #[error("capture target is invalid")]
    InvalidTarget,
    #[error("encoded screenshot dimensions are invalid or do not match the PNG")]
    InvalidEncodedDimensions,
    #[error("native action dimensions are invalid")]
    InvalidNativeActionDimensions,
    #[error("screenshot-to-action transform is invalid")]
    InvalidTransform,
    #[error("screenshot-to-action transform is not finite across the encoded image extent")]
    InvalidTransformExtent,
    #[error("capture bytes are not a valid PNG")]
    InvalidPng,
    #[error("PNG dimensions or decoded allocation exceed registry limits")]
    PngDecodeLimitExceeded,
    #[error("capture exceeds the registry byte limit")]
    CaptureTooLarge,
    #[error("capture id space is exhausted")]
    IdExhausted,
    #[error("capture expiry cannot be represented")]
    ExpiryOverflow,
}

#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
pub enum CaptureLookupError {
    #[error("capture id is unknown")]
    Unknown,
    #[error("capture has expired")]
    Expired,
    #[error("capture belongs to another runtime or session generation")]
    GenerationMismatch,
    #[error("capture belongs to another target")]
    TargetMismatch,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PruneOutcome {
    pub captures_removed: usize,
    pub encoded_bytes_released: usize,
}

struct CaptureRegistration {
    png_bytes: Vec<u8>,
    target: CaptureTarget,
    encoded_dimensions: EncodedScreenshotDimensions,
    native_action_dimensions: NativeActionDimensions,
    screenshot_to_action: ScreenshotToActionTransform,
    binding: CaptureBinding,
}

pub struct CapturePublication {
    pub png_bytes: Vec<u8>,
    pub target: CaptureTarget,
    pub encoded_dimensions: EncodedScreenshotDimensions,
    pub native_action_dimensions: NativeActionDimensions,
    pub screenshot_to_action: ScreenshotToActionTransform,
    pub session_id: Arc<str>,
    pub session_generation: u64,
}

pub struct CaptureActionRequest {
    pub capture_id: CaptureId,
    pub binding: CaptureBinding,
    /// Target identity observed immediately before native dispatch.
    pub target: CaptureTarget,
    /// Native action frame observed immediately before native dispatch.
    pub current_native_action_dimensions: NativeActionDimensions,
    pub screenshot_x: f64,
    pub screenshot_y: f64,
}

#[derive(Debug)]
pub struct CaptureActionAdmission {
    pub(crate) transform: ScreenshotToActionTransform,
    pub capture_id: CaptureId,
    pub target: CaptureTarget,
    pub action_x: f64,
    pub action_y: f64,
    pub native_action_dimensions: NativeActionDimensions,
    png: Arc<StoredPng>,
}

impl CaptureActionAdmission {
    pub fn point(&self) -> (f64, f64) {
        (self.action_x, self.action_y)
    }
    pub fn digest(&self) -> ContentDigest {
        self.png.digest()
    }
}

#[derive(Clone, Copy, Debug, Error, PartialEq)]
pub enum CaptureActionError {
    #[error(transparent)]
    Lookup(#[from] CaptureLookupError),
    #[error("screenshot point must be finite and within the encoded capture")]
    InvalidScreenshotPoint,
    #[error("mapped action point is not finite")]
    InvalidMappedPoint,
    #[error("capture native action frame no longer matches the live target")]
    NativeActionFrameMismatch,
}

/// Wire code for a capture ID that does not parse.
pub const CAPTURE_ID_INVALID_CODE: &str = "capture_id_invalid";

/// Wire code for a capture-bound action refusal with no more specific cause.
pub const CAPTURE_ACTION_REFUSED_CODE: &str = "capture_action_refused";

impl CaptureIdParseError {
    /// Stable structured `code` reported by every platform adapter.
    pub const fn wire_code(&self) -> &'static str {
        CAPTURE_ID_INVALID_CODE
    }
}

impl CaptureLookupError {
    /// Stable structured `code` reported by every platform adapter.
    pub const fn wire_code(&self) -> &'static str {
        match self {
            Self::Unknown => "capture_not_found",
            Self::Expired => "capture_expired",
            Self::GenerationMismatch => "capture_generation_mismatch",
            Self::TargetMismatch => "capture_target_mismatch",
        }
    }
}

/// Recovery hint for a capture the caller's session cannot see. Captures
/// belong to the session that took them, an unnamed one-shot CLI call's
/// session ends with that call, and an admitted action spends its capture.
pub const CAPTURE_SESSION_HINT: &str =
    "Captures belong to the session that took them, and an unnamed one-shot CLI call's \
     session ends with that call, so pass the same \"session\" label to the capture read and \
     to this call. If both already share a label, take a fresh capture in that session.";

impl CaptureLookupError {
    /// Session recovery hint for misses a missing or mismatched `session`
    /// label explains; `None` when the session cannot be the cause.
    pub const fn session_hint(&self) -> Option<&'static str> {
        match self {
            Self::Unknown | Self::GenerationMismatch => Some(CAPTURE_SESSION_HINT),
            Self::Expired | Self::TargetMismatch => None,
        }
    }
}

impl CaptureActionError {
    /// Session recovery hint, when the refusal is a session-explained miss.
    pub const fn session_hint(&self) -> Option<&'static str> {
        match self {
            Self::Lookup(lookup) => lookup.session_hint(),
            _ => None,
        }
    }

    /// Stable structured `code` reported by every platform adapter when
    /// capture-bound action admission refuses. Adapters must not remap it.
    pub const fn wire_code(&self) -> &'static str {
        match self {
            Self::Lookup(lookup) => lookup.wire_code(),
            Self::InvalidScreenshotPoint | Self::InvalidMappedPoint => "capture_coordinate_invalid",
            Self::NativeActionFrameMismatch => "capture_frame_mismatch",
        }
    }
}

/// Maps an adapter's admission failure to its shared wire code. Parse and
/// admission errors keep their core code; any other failure is a generic
/// capture-bound action refusal.
pub fn admission_error_code(error: &anyhow::Error) -> &'static str {
    if let Some(parse) = error.downcast_ref::<CaptureIdParseError>() {
        return parse.wire_code();
    }
    error
        .downcast_ref::<CaptureActionError>()
        .map_or(CAPTURE_ACTION_REFUSED_CODE, CaptureActionError::wire_code)
}

/// Session recovery hint for an adapter's admission failure, if any.
pub fn admission_session_hint(error: &anyhow::Error) -> Option<&'static str> {
    error
        .downcast_ref::<CaptureActionError>()
        .and_then(CaptureActionError::session_hint)
}

/// Immutable PNG bytes, hashed the first time a reader asks for the digest.
/// Most captures are never read back, so publication does not pay for it.
struct StoredPng {
    bytes: Arc<[u8]>,
    digest: OnceLock<ContentDigest>,
}

impl StoredPng {
    fn digest(&self) -> ContentDigest {
        *self
            .digest
            .get_or_init(|| ContentDigest(Sha256::digest(&self.bytes).into()))
    }
}

impl fmt::Debug for StoredPng {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StoredPng")
            .field("byte_len", &self.bytes.len())
            .field("digest", &self.digest.get())
            .finish()
    }
}

#[derive(Clone)]
struct StoredCapture {
    id: CaptureId,
    png: Arc<StoredPng>,
    target: CaptureTarget,
    encoded_dimensions: EncodedScreenshotDimensions,
    native_action_dimensions: NativeActionDimensions,
    screenshot_to_action: ScreenshotToActionTransform,
    binding: CaptureBinding,
    created_at: Duration,
    expires_at: Duration,
}

impl fmt::Debug for StoredCapture {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StoredCapture")
            .field("id", &self.id)
            .field("png", &self.png)
            .field("target", &self.target)
            .field("encoded_dimensions", &self.encoded_dimensions)
            .field("native_action_dimensions", &self.native_action_dimensions)
            .field("screenshot_to_action", &self.screenshot_to_action)
            .field("binding", &self.binding)
            .field("created_at", &self.created_at)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct PerceptionCapture(StoredCapture);

impl PerceptionCapture {
    pub fn id(&self) -> CaptureId {
        self.0.id
    }

    pub fn png_bytes(&self) -> Arc<[u8]> {
        self.0.png.bytes.clone()
    }

    pub fn digest(&self) -> ContentDigest {
        self.0.png.digest()
    }

    pub fn target(&self) -> &CaptureTarget {
        &self.0.target
    }

    pub fn encoded_dimensions(&self) -> EncodedScreenshotDimensions {
        self.0.encoded_dimensions
    }

    pub(crate) fn native_size(&self) -> (u32, u32) {
        let size = self.0.native_action_dimensions;
        (size.width, size.height)
    }

    pub(crate) fn screenshot_to_action(&self) -> ScreenshotToActionTransform {
        self.0.screenshot_to_action
    }

    pub fn created_at(&self) -> Duration {
        self.0.created_at
    }

    pub fn expires_at(&self) -> Duration {
        self.0.expires_at
    }
}

#[derive(Clone, Copy)]
enum EvictionMetric {
    CaptureCount,
    TotalBytes,
}

struct RegistryInner {
    captures: HashMap<CaptureId, StoredCapture>,
    insertion_order: VecDeque<CaptureId>,
    expired_ids: HashSet<CaptureId>,
    expired_order: VecDeque<CaptureId>,
    total_bytes: usize,
    next_sequence: u64,
}

struct CaptureRegistry {
    config: CaptureRegistryConfig,
    clock: Arc<dyn MonotonicClock>,
    namespace: [u8; 16],
    inner: Mutex<RegistryInner>,
}

impl CaptureRegistry {
    fn with_clock(
        config: CaptureRegistryConfig,
        clock: Arc<dyn MonotonicClock>,
    ) -> Result<Self, CaptureStoreError> {
        let config = config.validate()?;
        Ok(Self {
            config,
            clock,
            namespace: *Uuid::new_v4().as_bytes(),
            inner: Mutex::new(RegistryInner {
                captures: HashMap::new(),
                insertion_order: VecDeque::new(),
                expired_ids: HashSet::new(),
                expired_order: VecDeque::new(),
                total_bytes: 0,
                next_sequence: 0,
            }),
        })
    }

    fn store(&self, registration: CaptureRegistration) -> Result<CaptureId, CaptureStoreError> {
        registration.target.validate()?;
        if registration.png_bytes.len() > self.config.max_total_bytes {
            return Err(CaptureStoreError::CaptureTooLarge);
        }
        self.check_png_header(&registration.png_bytes, registration.encoded_dimensions)?;
        registration
            .screenshot_to_action
            .validate_extent(registration.encoded_dimensions)?;
        if !has_complete_image_data(&registration.png_bytes) {
            return Err(CaptureStoreError::InvalidPng);
        }
        let png = Arc::new(StoredPng {
            bytes: registration.png_bytes.into(),
            digest: OnceLock::new(),
        });
        let byte_len = png.bytes.len();
        let created_at = self.clock.now();
        let expires_at = created_at
            .checked_add(self.config.ttl)
            .ok_or(CaptureStoreError::ExpiryOverflow)?;

        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.prune_expired_locked(&mut inner, created_at);
        if inner.next_sequence == u64::MAX {
            return Err(CaptureStoreError::IdExhausted);
        }
        while !inner.captures.is_empty() {
            let over_bytes =
                inner.total_bytes.saturating_add(byte_len) > self.config.max_total_bytes;
            let over_count = inner.captures.len() >= self.config.max_captures;
            if !over_bytes && !over_count {
                break;
            }
            let metric = if over_bytes {
                EvictionMetric::TotalBytes
            } else {
                EvictionMetric::CaptureCount
            };
            self.evict_oldest(&mut inner, metric);
        }
        if inner.captures.is_empty() {
            inner.total_bytes = 0;
            inner.insertion_order.clear();
        }
        let sequence = inner.next_sequence;
        inner.next_sequence += 1;
        let id = CaptureId {
            namespace: self.namespace,
            sequence,
        };
        let capture = StoredCapture {
            id,
            png,
            target: registration.target,
            encoded_dimensions: registration.encoded_dimensions,
            native_action_dimensions: registration.native_action_dimensions,
            screenshot_to_action: registration.screenshot_to_action,
            binding: registration.binding,
            created_at,
            expires_at,
        };
        inner.total_bytes += byte_len;
        inner.insertion_order.push_back(id);
        inner.captures.insert(id, capture);
        Ok(id)
    }

    /// Check the PNG's header against the declared dimensions and the registry
    /// limits. This never inflates the pixels: every publisher has just encoded
    /// them, and a full decode costs as much as the encode did.
    fn check_png_header(
        &self,
        png_bytes: &[u8],
        dimensions: EncodedScreenshotDimensions,
    ) -> Result<(), CaptureStoreError> {
        let mut limits = Limits::default();
        limits.max_image_width = Some(self.config.max_encoded_width);
        limits.max_image_height = Some(self.config.max_encoded_height);
        limits.max_alloc = Some(self.config.max_decoded_bytes);
        let decoder = image::codecs::png::PngDecoder::with_limits(Cursor::new(png_bytes), limits)
            .map_err(map_png_admission_error)?;
        if decoder.dimensions() != (dimensions.width, dimensions.height) {
            return Err(CaptureStoreError::InvalidEncodedDimensions);
        }
        if decoder.total_bytes() > self.config.max_decoded_bytes {
            return Err(CaptureStoreError::PngDecodeLimitExceeded);
        }
        Ok(())
    }

    /// Read immutable screenshot material without making it action-capable.
    fn read_for_perception(
        &self,
        id: CaptureId,
        binding: &CaptureBinding,
    ) -> Result<PerceptionCapture, CaptureLookupError> {
        let now = self.clock.now();
        let mut inner = self.lock_inner();
        self.resolve_locked(&mut inner, id, binding, now)
            .map(|capture| PerceptionCapture(capture.clone()))
    }

    fn admit_action(
        &self,
        request: CaptureActionRequest,
    ) -> Result<CaptureActionAdmission, CaptureActionError> {
        self.admit_action_with(request, true, &[])
    }

    /// Admission without spending the capture: the same checks and mapping,
    /// but the capture stays usable if the action is then refused.
    fn preview_action(
        &self,
        request: CaptureActionRequest,
    ) -> Result<CaptureActionAdmission, CaptureActionError> {
        self.admit_action_with(request, false, &[])
    }

    fn admit_action_with(
        &self,
        request: CaptureActionRequest,
        consume: bool,
        path: &[(f64, f64)],
    ) -> Result<CaptureActionAdmission, CaptureActionError> {
        let now = self.clock.now();
        let mut inner = self.lock_inner();
        let capture = self.resolve_locked(&mut inner, request.capture_id, &request.binding, now)?;
        if capture.target != request.target {
            return Err(CaptureLookupError::TargetMismatch.into());
        }
        if capture.native_action_dimensions != request.current_native_action_dimensions {
            return Err(CaptureActionError::NativeActionFrameMismatch);
        }
        let max_x = f64::from(capture.encoded_dimensions.width);
        let max_y = f64::from(capture.encoded_dimensions.height);
        // Validate the complete path under the same lock before consuming
        // the id. A bad middle waypoint must not send a partial gesture.
        let transform = capture.screenshot_to_action;
        let point = (request.screenshot_x, request.screenshot_y);
        for &(x, y) in std::iter::once(&point).chain(path) {
            if !(0.0..max_x).contains(&x) || !(0.0..max_y).contains(&y) {
                return Err(CaptureActionError::InvalidScreenshotPoint);
            }
            let (a, b) = transform.apply(x, y);
            if !a.is_finite() || !b.is_finite() {
                return Err(CaptureActionError::InvalidMappedPoint);
            }
        }
        let (action_x, action_y) = transform.apply(point.0, point.1);
        let admission = CaptureActionAdmission {
            transform,
            capture_id: capture.id,
            target: capture.target.clone(),
            action_x,
            action_y,
            native_action_dimensions: capture.native_action_dimensions,
            png: Arc::clone(&capture.png),
        };
        if consume {
            self.remove_capture(&mut inner, request.capture_id);
        }
        Ok(admission)
    }

    fn retire(&self, id: CaptureId, binding: &CaptureBinding) -> Result<(), CaptureLookupError> {
        let now = self.clock.now();
        let mut inner = self.lock_inner();
        self.resolve_locked(&mut inner, id, binding, now)?;
        self.remove_capture(&mut inner, id);
        Ok(())
    }

    /// The one lookup every read, admission, and retirement shares. Refusal
    /// order: an expired entry (tombstoned on first sight) or tombstone
    /// reports `Expired`, a missing entry `Unknown`, then a foreign binding
    /// `GenerationMismatch`.
    fn resolve_locked<'a>(
        &self,
        inner: &'a mut RegistryInner,
        id: CaptureId,
        binding: &CaptureBinding,
        now: Duration,
    ) -> Result<&'a StoredCapture, CaptureLookupError> {
        if inner
            .captures
            .get(&id)
            .is_some_and(|capture| capture.expires_at <= now)
        {
            self.remove_capture(inner, id);
            self.remember_expired(inner, id);
            return Err(CaptureLookupError::Expired);
        }
        let capture = inner.captures.get(&id).ok_or_else(|| {
            if inner.expired_ids.contains(&id) {
                CaptureLookupError::Expired
            } else {
                CaptureLookupError::Unknown
            }
        })?;
        if capture.binding != *binding {
            return Err(CaptureLookupError::GenerationMismatch);
        }
        Ok(capture)
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, RegistryInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn retire_session(&self, binding: &CaptureBinding) -> usize {
        self.retire_matching(|capture| capture.binding == *binding)
    }

    fn retire_runtime(&self, runtime_generation: u64) -> usize {
        self.retire_matching(|capture| capture.binding.runtime_generation == runtime_generation)
    }

    /// Drop all registry-owned references whose TTL has elapsed.
    ///
    /// Work is bounded by `max_captures`. The returned byte count is the sum of
    /// encoded PNG lengths removed from the registry; independently cloned
    /// perception results may keep their own immutable references alive.
    fn prune_expired(&self) -> PruneOutcome {
        let now = self.clock.now();
        let mut inner = self.lock_inner();
        self.prune_expired_locked(&mut inner, now)
    }

    fn retire_matching(&self, matches: impl Fn(&StoredCapture) -> bool) -> usize {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let ids = inner
            .insertion_order
            .iter()
            .copied()
            .filter(|id| inner.captures.get(id).is_some_and(&matches))
            .collect::<Vec<_>>();
        for id in &ids {
            self.remove_capture(&mut inner, *id);
        }
        ids.len()
    }

    fn prune_expired_locked(&self, inner: &mut RegistryInner, now: Duration) -> PruneOutcome {
        let expired = inner
            .insertion_order
            .iter()
            .copied()
            .filter(|id| {
                inner
                    .captures
                    .get(id)
                    .is_some_and(|capture| capture.expires_at <= now)
            })
            .collect::<Vec<_>>();
        let mut outcome = PruneOutcome::default();
        for id in expired {
            outcome.encoded_bytes_released += self.remove_capture(inner, id);
            outcome.captures_removed += 1;
            self.remember_expired(inner, id);
        }
        outcome
    }

    /// Make room for one capture. The runtime is shared by every session, so
    /// eviction targets the oldest capture of the heaviest session under the
    /// active limit: highest total bytes held when `max_total_bytes` is the
    /// bottleneck, and highest capture count when only `max_captures` is. That
    /// way a session holding a huge capture or minting captures in a burst
    /// evicts its own instead of a quieter session's captures. Ties break by
    /// oldest capture in deterministic insertion order. With one session this
    /// is plain oldest-first. An evicted id is remembered, so a later lookup
    /// reports `Expired` ("take a fresh capture") rather than the misleading
    /// `Unknown`.
    fn evict_oldest(&self, inner: &mut RegistryInner, metric: EvictionMetric) {
        let mut per_session: HashMap<&Arc<str>, usize> = HashMap::new();
        for capture in inner.captures.values() {
            let weight = match metric {
                EvictionMetric::CaptureCount => 1,
                EvictionMetric::TotalBytes => capture.png.bytes.len(),
            };
            let entry = per_session.entry(&capture.binding.session_id).or_default();
            *entry = entry.saturating_add(weight);
        }
        let heaviest = per_session.values().copied().max().unwrap_or(0);
        let victim = inner
            .insertion_order
            .iter()
            .copied()
            .find(|id| {
                inner
                    .captures
                    .get(id)
                    .is_some_and(|capture| per_session[&capture.binding.session_id] == heaviest)
            })
            .or_else(|| {
                inner
                    .captures
                    .values()
                    .min_by_key(|capture| {
                        (
                            std::cmp::Reverse(per_session[&capture.binding.session_id]),
                            capture.created_at,
                            capture.id.sequence,
                            capture.id.namespace,
                        )
                    })
                    .map(|capture| capture.id)
            });
        if let Some(id) = victim {
            self.remove_capture(inner, id);
            self.remember_expired(inner, id);
        }
    }

    fn remove_capture(&self, inner: &mut RegistryInner, id: CaptureId) -> usize {
        let mut removed_bytes = 0;
        if let Some(capture) = inner.captures.remove(&id) {
            removed_bytes = capture.png.bytes.len();
            inner.total_bytes = inner.total_bytes.saturating_sub(removed_bytes);
        }
        if let Some(index) = inner
            .insertion_order
            .iter()
            .position(|candidate| *candidate == id)
        {
            inner.insertion_order.remove(index);
        }
        removed_bytes
    }

    fn remember_expired(&self, inner: &mut RegistryInner, id: CaptureId) {
        if inner.expired_ids.insert(id) {
            inner.expired_order.push_back(id);
        }
        while inner.expired_order.len() > self.config.max_captures.max(EXPIRED_ID_MEMORY) {
            if let Some(oldest) = inner.expired_order.pop_front() {
                inner.expired_ids.remove(&oldest);
            }
        }
    }
}

static NEXT_RUNTIME_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Runtime-owned facade for immutable capture publication, perception reads,
/// and one-shot action admission.
pub struct CaptureService {
    runtime_generation: u64,
    registry: CaptureRegistry,
    session_generations: Mutex<HashMap<Arc<str>, u64>>,
}

impl CaptureService {
    pub fn new(config: CaptureRegistryConfig) -> Result<Self, CaptureStoreError> {
        Self::with_clock(config, Arc::new(SystemMonotonicClock::new()))
    }

    pub(crate) fn with_clock(
        config: CaptureRegistryConfig,
        clock: Arc<dyn MonotonicClock>,
    ) -> Result<Self, CaptureStoreError> {
        let runtime_generation = NEXT_RUNTIME_GENERATION
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                (current != 0 && current != u64::MAX).then_some(current + 1)
            })
            .map_err(|_| CaptureStoreError::IdExhausted)?;
        Ok(Self {
            runtime_generation,
            registry: CaptureRegistry::with_clock(config, clock)?,
            session_generations: Mutex::new(HashMap::new()),
        })
    }

    pub fn runtime_generation(&self) -> u64 {
        self.runtime_generation
    }

    pub fn binding(
        &self,
        session_id: impl Into<Arc<str>>,
        session_generation: u64,
    ) -> Result<CaptureBinding, CaptureStoreError> {
        CaptureBinding::new(self.runtime_generation, session_id, session_generation)
    }

    /// Return the current private generation for a runtime-scoped session.
    pub fn current_binding(
        &self,
        session_id: impl Into<Arc<str>>,
    ) -> Result<CaptureBinding, CaptureStoreError> {
        let session_id = session_id.into();
        if session_id.trim().is_empty() {
            return Err(CaptureStoreError::InvalidBinding);
        }
        let generation = *self
            .session_generations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(session_id.clone())
            .or_insert(1);
        self.binding(session_id, generation)
    }

    /// The current binding of the runtime session (`_session_id`) that the
    /// dispatch boundary put on a call. A public label is not a binding.
    pub fn session_binding(
        &self,
        session: Option<&str>,
    ) -> Result<CaptureBinding, CaptureStoreError> {
        self.current_binding(session.ok_or(CaptureStoreError::InvalidBinding)?)
    }

    pub fn publish(&self, publication: CapturePublication) -> Result<CaptureId, CaptureStoreError> {
        let binding = self.binding(publication.session_id, publication.session_generation)?;
        self.registry.store(CaptureRegistration {
            png_bytes: publication.png_bytes,
            target: publication.target,
            encoded_dimensions: publication.encoded_dimensions,
            native_action_dimensions: publication.native_action_dimensions,
            screenshot_to_action: publication.screenshot_to_action,
            binding,
        })
    }

    /// Register `png`, an image `encoded` pixels large of a `native` action
    /// frame, and return the id a later action names it by. The resizer rounds
    /// each side on its own, so the axes scale independently: a rounded height
    /// must not skew x.
    pub fn register(
        &self,
        session: Option<&str>,
        target: CaptureTarget,
        png: Vec<u8>,
        encoded: (u32, u32),
        native: (u32, u32),
    ) -> Result<String, CaptureStoreError> {
        self.register_region(session, target, png, encoded, native, None)
    }

    pub(crate) fn register_region(
        &self,
        session: Option<&str>,
        target: CaptureTarget,
        png: Vec<u8>,
        encoded: (u32, u32),
        native: (u32, u32),
        region: Option<crate::region::Region>,
    ) -> Result<String, CaptureStoreError> {
        let region = region.unwrap_or_else(|| crate::region::Region::full(native));
        let binding = self.session_binding(session)?;
        let encoded_dimensions = EncodedScreenshotDimensions::new(encoded.0, encoded.1)?;
        let native_action_dimensions = NativeActionDimensions::new(native.0, native.1)?;
        let id = self.publish(CapturePublication {
            png_bytes: png,
            target,
            encoded_dimensions,
            native_action_dimensions,
            screenshot_to_action: ScreenshotToActionTransform::new(
                region.width / f64::from(encoded.0),
                0.,
                0.,
                region.height / f64::from(encoded.1),
                region.x,
                region.y,
            )?,
            session_id: binding.session_id().into(),
            session_generation: binding.session_generation(),
        })?;
        Ok(id.to_string())
    }

    /// Bind one input to the owning session generation and the live target.
    /// A preview grants no additional authority and spends nothing.
    pub fn admit_pixels(
        &self,
        call: &crate::command::Call,
        window: Option<crate::os::WindowTarget>,
        native: (u32, u32),
        point: (f64, f64),
        path: &[(f64, f64)],
        preview: bool,
    ) -> Result<CaptureActionAdmission, crate::os::Refusal> {
        let admit = || -> anyhow::Result<_> {
            let id = call
                .capture_id
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("missing capture id"))?;
            let target = match window {
                Some(target) => CaptureTarget::Window {
                    pid: target.pid.0,
                    window_id: target.window.0,
                },
                None => CaptureTarget::PrimaryDesktop,
            };
            let request = CaptureActionRequest {
                binding: self.session_binding(call.session())?,
                capture_id: id.parse()?,
                target,
                current_native_action_dimensions: NativeActionDimensions::new(native.0, native.1)?,
                screenshot_x: point.0,
                screenshot_y: point.1,
            };
            Ok(self.registry.admit_action_with(request, !preview, path)?)
        };
        admit().map_err(|error| crate::os::Refusal::capture(&error))
    }

    pub fn parse_capture_id(&self, value: &str) -> Result<CaptureId, CaptureIdParseError> {
        value.parse()
    }

    pub fn read_for_perception(
        &self,
        id: CaptureId,
        binding: &CaptureBinding,
    ) -> Result<PerceptionCapture, CaptureLookupError> {
        self.registry.read_for_perception(id, binding)
    }

    pub fn admit_action(
        &self,
        request: CaptureActionRequest,
    ) -> Result<CaptureActionAdmission, CaptureActionError> {
        self.registry.admit_action(request)
    }

    /// [`Self::admit_action`] that leaves the capture unspent. For an action
    /// that may still be refused after its point is mapped (a background click
    /// that finds no accessible control): the caller spends the capture with
    /// `admit_action` only once the action is dispatched.
    pub fn preview_action(
        &self,
        request: CaptureActionRequest,
    ) -> Result<CaptureActionAdmission, CaptureActionError> {
        self.registry.preview_action(request)
    }

    /// Predict, without consuming anything, whether a capture-bound action
    /// with these trusted runtime arguments will be refused at admission.
    /// Returns the stable refusal wire code (`capture_id_invalid`,
    /// `capture_binding_failed`, `capture_not_found`, `capture_expired`,
    /// `capture_generation_mismatch`) or `None` when the capture is currently
    /// admissible or `args` carries no `capture_id`.
    ///
    /// This is advisory: admission in the platform adapter remains the only
    /// authority. Callers use it to avoid expensive work (for example
    /// recording evidence) for calls that cannot dispatch. The refusals it
    /// reports are monotonic: an unknown, expired, or superseded capture never
    /// becomes admissible again.
    #[cfg(test)]
    fn predict_action_refusal(&self, args: &serde_json::Value) -> Option<&'static str> {
        self.predict_for_session(args, args["session"].as_str())
    }
    pub(crate) fn predict_for_session(
        &self,
        args: &serde_json::Value,
        session: Option<&str>,
    ) -> Option<&'static str> {
        let capture_id = args.get("capture_id")?.as_str()?;
        let id = match capture_id.parse::<CaptureId>() {
            Ok(id) => id,
            Err(error) => return Some(error.wire_code()),
        };
        let Ok(binding) = self.session_binding(session) else {
            return Some("capture_binding_failed");
        };
        self.registry
            .read_for_perception(id, &binding)
            .err()
            .map(|error| error.wire_code())
    }

    pub fn retire_session(&self, binding: &CaptureBinding) -> usize {
        let removed = self.registry.retire_session(binding);
        if binding.runtime_generation == self.runtime_generation {
            let mut generations = self
                .session_generations
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let generation = generations
                .entry(binding.session_id.clone())
                .or_insert(binding.session_generation);
            if *generation == binding.session_generation {
                *generation = generation.saturating_add(1).max(1);
            }
        }
        removed
    }

    /// Retire one capture when its owning snapshot is superseded.
    pub fn retire_capture(
        &self,
        id: CaptureId,
        binding: &CaptureBinding,
    ) -> Result<(), CaptureLookupError> {
        self.registry.retire(id, binding)
    }

    pub fn retire_session_id(&self, session_id: &str) -> usize {
        let Ok(binding) = self.current_binding(Arc::<str>::from(session_id)) else {
            return 0;
        };
        self.retire_session(&binding)
    }

    pub fn retire_runtime(&self) -> usize {
        self.registry.retire_runtime(self.runtime_generation)
    }

    pub fn prune_expired(&self) -> PruneOutcome {
        self.registry.prune_expired()
    }
}

impl Default for CaptureService {
    fn default() -> Self {
        Self::new(CaptureRegistryConfig::default()).expect("default capture config is valid")
    }
}

impl Drop for CaptureService {
    fn drop(&mut self) {
        self.registry.retire_runtime(self.runtime_generation);
    }
}

fn map_png_admission_error(error: image::ImageError) -> CaptureStoreError {
    if matches!(error, image::ImageError::Limits(_)) {
        CaptureStoreError::PngDecodeLimitExceeded
    } else {
        CaptureStoreError::InvalidPng
    }
}

/// Whether every chunk through the end of the image data is present and followed
/// by another chunk, so a cut off file is refused without inflating it. Damage
/// inside the compressed data is left to whoever decodes the pixels.
fn has_complete_image_data(png: &[u8]) -> bool {
    const SIGNATURE_LEN: usize = 8;
    const CRC_LEN: usize = 4;
    let mut rest = png.get(SIGNATURE_LEN..).unwrap_or_default();
    let mut seen_data = false;
    while let Some((&[l0, l1, l2, l3, kind @ ..], body)) = rest.split_first_chunk::<8>() {
        let is_data = kind == *b"IDAT";
        if seen_data && !is_data {
            // Anything but a chunk type here means a length above was wrong.
            return kind.iter().all(u8::is_ascii_alphabetic);
        }
        let len = u32::from_be_bytes([l0, l1, l2, l3]) as usize;
        let Some(next) = len.checked_add(CRC_LEN).and_then(|end| body.get(end..)) else {
            return false;
        };
        seen_data |= is_data;
        rest = next;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image_utils::encode_rgba_to_png;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[derive(Default)]
    struct ManualClock(AtomicU64);

    impl ManualClock {
        fn advance(&self, duration: Duration) {
            self.0.fetch_add(
                u64::try_from(duration.as_millis()).expect("test duration fits"),
                Ordering::SeqCst,
            );
        }
    }

    impl MonotonicClock for ManualClock {
        fn now(&self) -> Duration {
            Duration::from_millis(self.0.load(Ordering::SeqCst))
        }
    }

    fn config(max_captures: usize, max_total_bytes: usize) -> CaptureRegistryConfig {
        CaptureRegistryConfig {
            max_captures,
            max_total_bytes,
            max_encoded_width: 4096,
            max_encoded_height: 4096,
            max_decoded_bytes: 64 * 1024 * 1024,
            ttl: Duration::from_secs(10),
        }
    }

    fn clocked(config: CaptureRegistryConfig) -> (CaptureService, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::default());
        (
            CaptureService::with_clock(config, clock.clone()).unwrap(),
            clock,
        )
    }

    fn binding(runtime: u64, session: &str, generation: u64) -> CaptureBinding {
        CaptureBinding::new(runtime, Arc::<str>::from(session), generation).unwrap()
    }

    fn png(width: u32, height: u32, value: u8) -> Vec<u8> {
        encode_rgba_to_png(
            &vec![value; usize::try_from(width * height * 4).unwrap()],
            width,
            height,
        )
        .unwrap()
    }

    /// A 2x2 identity-mapped capture published for `session` at `generation`.
    fn publication(
        png_bytes: Vec<u8>,
        target: CaptureTarget,
        session: &str,
        generation: u64,
    ) -> CapturePublication {
        CapturePublication {
            png_bytes,
            target,
            encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
            native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
            screenshot_to_action: ScreenshotToActionTransform::identity(),
            session_id: Arc::from(session),
            session_generation: generation,
        }
    }

    /// Registry-level registration, used only where a test needs captures
    /// owned by a runtime generation other than the service's own.
    fn registration(
        png_bytes: Vec<u8>,
        target: CaptureTarget,
        binding: CaptureBinding,
    ) -> CaptureRegistration {
        CaptureRegistration {
            png_bytes,
            target,
            encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
            native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
            screenshot_to_action: ScreenshotToActionTransform::identity(),
            binding,
        }
    }

    fn action_request(
        capture_id: CaptureId,
        binding: CaptureBinding,
        target: CaptureTarget,
        native: (u32, u32),
    ) -> CaptureActionRequest {
        CaptureActionRequest {
            capture_id,
            binding,
            target,
            current_native_action_dimensions: NativeActionDimensions::new(native.0, native.1)
                .unwrap(),
            screenshot_x: 0.5,
            screenshot_y: 0.5,
        }
    }

    fn unknown_id() -> CaptureId {
        CaptureId {
            namespace: [0; 16],
            sequence: 99,
        }
    }

    #[test]
    fn a_burst_from_one_session_never_evicts_another_sessions_capture() {
        let service = CaptureService::new(config(4, 100_000)).unwrap();
        let quiet = service.binding("quiet", 1).unwrap();
        let noisy = service.binding("noisy", 1).unwrap();
        let target = CaptureTarget::Window {
            pid: 7,
            window_id: 9,
        };
        let kept = service
            .publish(publication(png(2, 2, 1), target.clone(), "quiet", 1))
            .unwrap();
        let mut noisy_ids = Vec::new();
        for value in 0..20_u8 {
            noisy_ids.push(
                service
                    .publish(publication(
                        png(2, 2, 10 + value),
                        target.clone(),
                        "noisy",
                        1,
                    ))
                    .unwrap(),
            );
        }
        // The quiet session's only capture survives 20 captures from another
        // session; the noisy session lost its own oldest ones instead.
        assert!(service.read_for_perception(kept, &quiet).is_ok());
        assert!(service
            .read_for_perception(*noisy_ids.last().unwrap(), &noisy)
            .is_ok());
        assert_eq!(
            service.read_for_perception(noisy_ids[0], &noisy).err(),
            Some(CaptureLookupError::Expired),
            "an evicted capture reports Expired (take a fresh capture), not Unknown"
        );
    }

    #[test]
    fn a_single_session_still_evicts_oldest_first() {
        let service = CaptureService::new(config(2, 100_000)).unwrap();
        let owner = service.binding("only", 1).unwrap();
        let target = CaptureTarget::Window {
            pid: 7,
            window_id: 9,
        };
        let first = service
            .publish(publication(png(2, 2, 1), target.clone(), "only", 1))
            .unwrap();
        let second = service
            .publish(publication(png(2, 2, 2), target.clone(), "only", 1))
            .unwrap();
        let third = service
            .publish(publication(png(2, 2, 3), target, "only", 1))
            .unwrap();
        assert_eq!(
            service.read_for_perception(first, &owner).err(),
            Some(CaptureLookupError::Expired)
        );
        assert!(service.read_for_perception(second, &owner).is_ok());
        assert!(service.read_for_perception(third, &owner).is_ok());
    }

    #[test]
    fn byte_pressure_evicts_heaviest_session_by_bytes_while_count_pressure_uses_count() {
        let tiny_1 = png(2, 2, 1);
        let tiny_2 = png(2, 2, 2);
        let tiny_new = png(2, 2, 3);
        let mut noisy_rgba = vec![0_u8; 64 * 64 * 4];
        for (index, byte) in noisy_rgba.iter_mut().enumerate() {
            *byte = ((index.wrapping_mul(73)) ^ (index >> 3)) as u8;
        }
        let huge = encode_rgba_to_png(&noisy_rgba, 64, 64).unwrap();
        assert!(
            huge.len() > (tiny_1.len() + tiny_2.len()) * 4,
            "expected huge PNG ({}) to dwarf two tiny PNGs ({}, {})",
            huge.len(),
            tiny_1.len(),
            tiny_2.len()
        );
        let target = CaptureTarget::PrimaryDesktop;
        let publish_huge = |service: &CaptureService, session: &str| {
            service
                .publish(CapturePublication {
                    png_bytes: huge.clone(),
                    target: target.clone(),
                    encoded_dimensions: EncodedScreenshotDimensions::new(64, 64).unwrap(),
                    native_action_dimensions: NativeActionDimensions::new(64, 64).unwrap(),
                    screenshot_to_action: ScreenshotToActionTransform::identity(),
                    session_id: Arc::from(session),
                    session_generation: 1,
                })
                .unwrap()
        };

        // Under byte pressure (both alone and when count limit is reached on
        // the same insert), the session holding the most bytes loses its huge
        // capture rather than evicting the quiet session's two tiny captures.
        let exact_fit = tiny_1.len() + tiny_2.len() + huge.len();
        for max_captures in [10, 3] {
            let service = CaptureService::new(config(max_captures, exact_fit)).unwrap();
            let quiet = service.binding("quiet", 1).unwrap();
            let heavy = service.binding("heavy", 1).unwrap();
            let quiet_1 = service
                .publish(publication(tiny_1.clone(), target.clone(), "quiet", 1))
                .unwrap();
            let quiet_2 = service
                .publish(publication(tiny_2.clone(), target.clone(), "quiet", 1))
                .unwrap();
            let heavy_huge = publish_huge(&service, "heavy");
            let heavy_new = service
                .publish(publication(tiny_new.clone(), target.clone(), "heavy", 1))
                .unwrap();

            assert_eq!(
                service.read_for_perception(heavy_huge, &heavy).err(),
                Some(CaptureLookupError::Expired),
                "max_captures={max_captures}: byte pressure must evict heavy session's huge capture"
            );
            assert!(service.read_for_perception(quiet_1, &quiet).is_ok());
            assert!(service.read_for_perception(quiet_2, &quiet).is_ok());
            assert!(service.read_for_perception(heavy_new, &heavy).is_ok());
        }

        // Without byte pressure, max_captures still targets the session with
        // the highest capture count (quiet has 2 vs heavy's 1).
        let service = CaptureService::new(config(3, 1_000_000)).unwrap();
        let quiet = service.binding("quiet", 1).unwrap();
        let heavy = service.binding("heavy", 1).unwrap();
        let quiet_1 = service
            .publish(publication(tiny_1, target.clone(), "quiet", 1))
            .unwrap();
        let quiet_2 = service
            .publish(publication(tiny_2, target.clone(), "quiet", 1))
            .unwrap();
        let heavy_huge = publish_huge(&service, "heavy");
        let heavy_new = service
            .publish(publication(tiny_new, target, "heavy", 1))
            .unwrap();

        assert_eq!(
            service.read_for_perception(quiet_1, &quiet).err(),
            Some(CaptureLookupError::Expired),
            "count pressure without byte pressure must still evict the highest-count session"
        );
        assert!(service.read_for_perception(quiet_2, &quiet).is_ok());
        assert!(service.read_for_perception(heavy_huge, &heavy).is_ok());
        assert!(service.read_for_perception(heavy_new, &heavy).is_ok());
    }

    #[test]
    fn store_recovers_from_poisoned_mutex_with_stale_total_bytes_and_empty_captures() {
        let registry =
            CaptureRegistry::with_clock(config(4, 1_024), Arc::new(ManualClock::default()))
                .unwrap();
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut inner = registry.inner.lock().unwrap();
            inner.total_bytes = 10_000;
            assert!(inner.captures.is_empty());
            panic!("simulated panic leaving stale total_bytes");
        }));
        assert!(poisoned.is_err());

        let owner = binding(1, "session-a", 1);
        let sample = png(2, 2, 1);
        let sample_len = sample.len();
        let id = registry
            .store(registration(
                sample,
                CaptureTarget::PrimaryDesktop,
                owner.clone(),
            ))
            .expect("store must reset stale total_bytes instead of spinning forever");
        assert!(registry.read_for_perception(id, &owner).is_ok());
        assert_eq!(registry.lock_inner().total_bytes, sample_len);
    }

    #[test]
    fn stores_immutable_png_metadata_and_never_reuses_ids() {
        let service = CaptureService::new(config(2, 10_000)).unwrap();
        let owner = service.binding("session-a", 1).unwrap();
        let target = CaptureTarget::Window {
            pid: 7,
            window_id: 9,
        };
        let bytes = png(2, 2, 42);
        let expected_digest = Sha256::digest(&bytes);
        let first = service
            .publish(publication(bytes.clone(), target.clone(), "session-a", 1))
            .unwrap();
        let capture = service.read_for_perception(first, &owner).unwrap();
        assert_eq!(capture.png_bytes().as_ref(), bytes.as_slice());
        assert_eq!(capture.digest().as_bytes(), expected_digest.as_slice());
        assert_eq!(capture.target(), &target);
        assert_eq!(
            capture.encoded_dimensions(),
            EncodedScreenshotDimensions::new(2, 2).unwrap()
        );

        service.retire_capture(first, &owner).unwrap();
        let second = service
            .publish(publication(bytes, target, "session-a", 1))
            .unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn rejects_invalid_png_dimensions_target_and_transform_before_storage() {
        let service = CaptureService::new(config(4, 10_000)).unwrap();
        let target = CaptureTarget::PrimaryDesktop;
        assert_eq!(
            service.publish(publication(
                b"not a png".to_vec(),
                target.clone(),
                "session-a",
                1
            )),
            Err(CaptureStoreError::InvalidPng)
        );
        assert_eq!(
            service.publish(publication(png(3, 2, 1), target, "session-a", 1)),
            Err(CaptureStoreError::InvalidEncodedDimensions)
        );
        let invalid_target = CaptureTarget::Window {
            pid: 0,
            window_id: 9,
        };
        assert_eq!(
            service.publish(publication(png(2, 2, 1), invalid_target, "session-a", 1)),
            Err(CaptureStoreError::InvalidTarget)
        );
        assert_eq!(service.retire_runtime(), 0, "nothing was stored");
        assert_eq!(
            ScreenshotToActionTransform::new(f64::NAN, 0.0, 0.0, 1.0, 0.0, 0.0),
            Err(CaptureStoreError::InvalidTransform)
        );
        assert_eq!(
            ScreenshotToActionTransform::new(1.0, 2.0, 2.0, 4.0, 0.0, 0.0),
            Err(CaptureStoreError::InvalidTransform)
        );
    }

    /// The verdict of the full decode that publication used to run.
    fn fully_decodes(png: &[u8]) -> bool {
        image::load_from_memory_with_format(png, image::ImageFormat::Png).is_ok()
    }

    #[test]
    fn a_cut_off_png_is_refused_exactly_where_a_full_decode_refuses_it() {
        let service = CaptureService::new(config(4, 10_000)).unwrap();
        let publish = |bytes: &[u8]| {
            service.publish(publication(
                bytes.to_vec(),
                CaptureTarget::PrimaryDesktop,
                "session-a",
                1,
            ))
        };
        let whole = png(2, 2, 42);
        for len in 0..=whole.len() {
            let cut = &whole[..len];
            let stored = publish(cut);
            assert_eq!(stored.is_ok(), fully_decodes(cut), "cut to {len} bytes");
            if let Err(error) = stored {
                assert_eq!(error, CaptureStoreError::InvalidPng, "cut to {len} bytes");
            }
        }

        // Every damaged bit before the pixel data gets the same verdict too.
        let data = whole.windows(4).position(|kind| kind == b"IDAT").unwrap() + 4;
        for bit in 0..data * 8 {
            let mut damaged = whole.clone();
            damaged[bit / 8] ^= 1 << (bit % 8);
            assert_eq!(
                publish(&damaged).is_ok(),
                fully_decodes(&damaged),
                "bit {} of byte {}",
                bit % 8,
                bit / 8
            );
        }
        let mut trailing = whole;
        trailing.extend_from_slice(b"trailing bytes");
        assert_eq!(publish(&trailing).is_ok(), fully_decodes(&trailing));
    }

    #[test]
    fn a_multi_chunk_png_is_accepted_only_with_all_of_its_data() {
        let whole = png(2, 2, 42);
        let data = whole.windows(4).position(|kind| kind == b"IDAT").unwrap() - 4;
        let (head, tail) = whole.split_at(data);
        let mut empty_first = head.to_vec();
        // An empty IDAT, then the real one. The CRC is that of the bare type.
        empty_first.extend_from_slice(&[0, 0, 0, 0]);
        empty_first.extend_from_slice(b"IDAT");
        empty_first.extend_from_slice(&0x35AF_061E_u32.to_be_bytes());
        let first_chunk_end = empty_first.len();
        empty_first.extend_from_slice(tail);
        assert!(has_complete_image_data(&empty_first));
        assert!(fully_decodes(&empty_first));
        assert!(!has_complete_image_data(&empty_first[..first_chunk_end]));
        assert!(!has_complete_image_data(head), "no image data at all");
    }

    #[test]
    fn the_digest_is_computed_once_when_first_read() {
        let service = CaptureService::new(config(4, 10_000)).unwrap();
        let owner = service.binding("session-a", 1).unwrap();
        let bytes = png(2, 2, 42);
        let expected = Sha256::digest(&bytes);
        let id = service
            .publish(publication(
                bytes,
                CaptureTarget::PrimaryDesktop,
                "session-a",
                1,
            ))
            .unwrap();
        let first = service.read_for_perception(id, &owner).unwrap();
        assert!(first.0.png.digest.get().is_none(), "publication hashed it");
        assert_eq!(first.digest().as_bytes(), expected.as_slice());
        let second = service.read_for_perception(id, &owner).unwrap();
        assert!(
            second.0.png.digest.get().is_some(),
            "readers share the hash"
        );

        let admission = service
            .admit_action(action_request(
                id,
                owner,
                CaptureTarget::PrimaryDesktop,
                (2, 2),
            ))
            .unwrap();
        assert_eq!(admission.digest(), first.digest());
    }

    #[test]
    fn rejects_pngs_before_decode_when_dimensions_or_allocation_exceed_limits() {
        let bytes = png(2, 2, 1);
        let target = CaptureTarget::PrimaryDesktop;

        let mut dimension_config = config(2, 10_000);
        dimension_config.max_encoded_width = 1;
        let service = CaptureService::new(dimension_config).unwrap();
        assert_eq!(
            service.publish(publication(bytes.clone(), target.clone(), "session-a", 1)),
            Err(CaptureStoreError::PngDecodeLimitExceeded)
        );

        let mut allocation_config = config(2, 10_000);
        allocation_config.max_decoded_bytes = 8;
        let service = CaptureService::new(allocation_config).unwrap();
        assert_eq!(
            service.publish(publication(bytes, target, "session-a", 1)),
            Err(CaptureStoreError::PngDecodeLimitExceeded)
        );
    }

    /// The resizer rounds a 5x3 window to 3x2, so x and y scale differently.
    #[test]
    fn a_registered_image_keeps_its_bytes_and_scales_each_axis_by_itself() {
        let service = CaptureService::default();
        let target = CaptureTarget::Window {
            pid: 8,
            window_id: 13,
        };
        let bytes = png(3, 2, 0x33);
        let id = service.register(Some("axes"), target, bytes.clone(), (3, 2), (5, 3));
        let id = service.parse_capture_id(&id.unwrap()).unwrap();
        let binding = service.session_binding(Some("axes")).unwrap();
        let capture = service.read_for_perception(id, &binding).unwrap();
        assert_eq!(capture.png_bytes().as_ref(), bytes);
        let point = capture.screenshot_to_action().apply(1.0, 1.0);
        assert_eq!(point, (5.0 / 3.0, 1.5));
        // No session, no action to come.
        let anonymous =
            service.register(None, CaptureTarget::PrimaryDesktop, bytes, (3, 2), (3, 2));
        assert_eq!(anonymous, Err(CaptureStoreError::InvalidBinding));
    }

    #[test]
    fn transform_composition_preserves_continuous_coordinates() {
        let image_to_native =
            ScreenshotToActionTransform::new(2.0, 0.0, 0.0, 3.0, 4.0, 5.0).unwrap();
        let native_to_action =
            ScreenshotToActionTransform::new(1.0, 0.5, 0.0, 1.0, -2.0, 7.0).unwrap();
        let composed = image_to_native.then(native_to_action).unwrap();
        let intermediate = image_to_native.apply(1.25, 2.5);
        assert_eq!(
            composed.apply(1.25, 2.5),
            native_to_action.apply(intermediate.0, intermediate.1)
        );
    }

    #[test]
    fn downscaled_capture_keeps_encoded_and_native_action_dimensions_distinct() {
        let service = CaptureService::new(config(2, 10_000)).unwrap();
        let owner = service.binding("session-a", 1).unwrap();
        let target = CaptureTarget::PrimaryDesktop;
        let id = service
            .publish(CapturePublication {
                native_action_dimensions: NativeActionDimensions::new(4, 6).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::new(
                    2.0, 0.0, 0.0, 3.0, 0.0, 0.0,
                )
                .unwrap(),
                ..publication(png(2, 2, 1), target.clone(), "session-a", 1)
            })
            .unwrap();

        assert_eq!(
            service
                .read_for_perception(id, &owner)
                .unwrap()
                .encoded_dimensions(),
            EncodedScreenshotDimensions::new(2, 2).unwrap()
        );
        let mut request = action_request(id, owner, target, (4, 6));
        request.screenshot_x = 1.0;
        request.screenshot_y = 1.0;
        let admission = service.admit_action(request).unwrap();
        assert_eq!((admission.action_x, admission.action_y), (2.0, 3.0));
        assert_eq!(
            admission.native_action_dimensions,
            NativeActionDimensions::new(4, 6).unwrap()
        );
    }

    #[test]
    fn preview_leaves_the_capture_unspent_until_it_is_admitted() {
        let service = CaptureService::new(config(2, 10_000)).unwrap();
        let owner = service.binding("session-a", 1).unwrap();
        let target = CaptureTarget::PrimaryDesktop;
        let id = service
            .publish(publication(png(2, 2, 1), target.clone(), "session-a", 1))
            .unwrap();
        let request = || action_request(id, owner.clone(), target.clone(), (2, 2));
        // A previewed action that is then refused leaves the capture usable.
        let previewed = service.preview_action(request()).unwrap();
        service.preview_action(request()).unwrap();
        // Admission spends it, exactly once.
        let admitted = service.admit_action(request()).unwrap();
        assert_eq!(
            (previewed.action_x, previewed.action_y),
            (admitted.action_x, admitted.action_y)
        );
        assert!(service.admit_action(request()).is_err());
        assert!(service.preview_action(request()).is_err());
    }

    #[test]
    fn rejects_transform_that_overflows_across_encoded_extent() {
        let service = CaptureService::new(config(2, 10_000)).unwrap();
        let capture = CapturePublication {
            encoded_dimensions: EncodedScreenshotDimensions::new(3, 2).unwrap(),
            screenshot_to_action: ScreenshotToActionTransform::new(
                f64::MAX,
                0.0,
                0.0,
                1.0,
                0.0,
                0.0,
            )
            .unwrap(),
            ..publication(png(3, 2, 1), CaptureTarget::PrimaryDesktop, "session-a", 1)
        };
        assert_eq!(
            service.publish(capture),
            Err(CaptureStoreError::InvalidTransformExtent)
        );
    }

    #[test]
    fn perception_read_refusals_are_specific() {
        let service = CaptureService::new(config(4, 10_000)).unwrap();
        let owner = service.binding("session-a", 1).unwrap();
        let id = service
            .publish(publication(
                png(2, 2, 1),
                CaptureTarget::PrimaryDesktop,
                "session-a",
                1,
            ))
            .unwrap();
        assert_eq!(
            service
                .read_for_perception(unknown_id(), &owner)
                .unwrap_err(),
            CaptureLookupError::Unknown
        );
        assert_eq!(
            service
                .read_for_perception(id, &service.binding("session-a", 2).unwrap())
                .unwrap_err(),
            CaptureLookupError::GenerationMismatch
        );
        assert!(service.read_for_perception(id, &owner).is_ok());
    }

    #[test]
    fn unknown_expired_session_runtime_target_replacement_eviction_and_resize_refuse_dispatch() {
        let dispatched = AtomicU64::new(0);
        let attempt = |service: &CaptureService, request: CaptureActionRequest| {
            let result = service.admit_action(request);
            if result.is_ok() {
                dispatched.fetch_add(1, Ordering::SeqCst);
            }
            result
        };
        let target = CaptureTarget::Window {
            pid: 42,
            window_id: 7,
        };
        let publish = |service: &CaptureService, value: u8| {
            service
                .publish(publication(
                    png(2, 2, value),
                    target.clone(),
                    "session-a",
                    3,
                ))
                .unwrap()
        };

        let service = CaptureService::new(config(8, 100_000)).unwrap();
        let owner = service.binding("session-a", 3).unwrap();
        assert_eq!(
            attempt(
                &service,
                action_request(unknown_id(), owner.clone(), target.clone(), (2, 2))
            )
            .unwrap_err(),
            CaptureActionError::Lookup(CaptureLookupError::Unknown)
        );

        for wrong_binding in [
            service.binding("session-b", 3).unwrap(),
            binding(service.runtime_generation() + 1, "session-a", 3),
        ] {
            let id = publish(&service, 1);
            assert_eq!(
                attempt(
                    &service,
                    action_request(id, wrong_binding, target.clone(), (2, 2))
                )
                .unwrap_err(),
                CaptureActionError::Lookup(CaptureLookupError::GenerationMismatch)
            );
            service.retire_capture(id, &owner).unwrap();
        }

        let id = publish(&service, 2);
        assert_eq!(
            attempt(
                &service,
                action_request(id, owner.clone(), CaptureTarget::PrimaryDesktop, (2, 2))
            )
            .unwrap_err(),
            CaptureActionError::Lookup(CaptureLookupError::TargetMismatch)
        );
        service.retire_capture(id, &owner).unwrap();

        let replaced = publish(&service, 3);
        service.retire_capture(replaced, &owner).unwrap();
        let _replacement = publish(&service, 4);
        assert_eq!(
            attempt(
                &service,
                action_request(replaced, owner.clone(), target.clone(), (2, 2))
            )
            .unwrap_err(),
            CaptureActionError::Lookup(CaptureLookupError::Unknown)
        );

        let resized = publish(&service, 5);
        assert_eq!(
            attempt(
                &service,
                action_request(resized, owner.clone(), target.clone(), (3, 2))
            )
            .unwrap_err(),
            CaptureActionError::NativeActionFrameMismatch
        );

        let evicting = CaptureService::new(config(1, 100_000)).unwrap();
        let evicting_owner = evicting.binding("session-a", 3).unwrap();
        let evicted = publish(&evicting, 6);
        let _newest = publish(&evicting, 7);
        assert_eq!(
            attempt(
                &evicting,
                action_request(evicted, evicting_owner, target.clone(), (2, 2))
            )
            .unwrap_err(),
            CaptureActionError::Lookup(CaptureLookupError::Expired)
        );

        let (expiring, clock) = clocked(config(2, 100_000));
        let expiring_owner = expiring.binding("session-a", 3).unwrap();
        let expired = publish(&expiring, 8);
        clock.advance(Duration::from_secs(10));
        assert_eq!(
            attempt(
                &expiring,
                action_request(expired, expiring_owner, target.clone(), (2, 2))
            )
            .unwrap_err(),
            CaptureActionError::Lookup(CaptureLookupError::Expired)
        );
        assert_eq!(dispatched.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn refusal_precedence_when_several_conditions_fail() {
        let (service, clock) = clocked(config(8, 100_000));
        let owner = service.binding("owner", 1).unwrap();
        let stranger = service.binding("stranger", 1).unwrap();
        let target = CaptureTarget::Window {
            pid: 42,
            window_id: 7,
        };
        let publish = || {
            service
                .publish(publication(png(2, 2, 1), target.clone(), "owner", 1))
                .unwrap()
        };

        // Expired beats a foreign binding, both on first sight of the live
        // entry and afterwards from its tombstone.
        let read = publish();
        clock.advance(Duration::from_secs(10));
        for _ in 0..2 {
            assert_eq!(
                service.read_for_perception(read, &stranger).unwrap_err(),
                CaptureLookupError::Expired
            );
        }
        let retired = publish();
        clock.advance(Duration::from_secs(10));
        for _ in 0..2 {
            assert_eq!(
                service.retire_capture(retired, &stranger),
                Err(CaptureLookupError::Expired)
            );
        }
        let admitted = publish();
        clock.advance(Duration::from_secs(10));
        for _ in 0..2 {
            assert_eq!(
                service
                    .admit_action(action_request(
                        admitted,
                        stranger.clone(),
                        target.clone(),
                        (2, 2)
                    ))
                    .unwrap_err(),
                CaptureActionError::Lookup(CaptureLookupError::Expired)
            );
        }

        // Live capture: every refusal below leaves it readable by its owner.
        let id = publish();
        let still_live = || assert!(service.read_for_perception(id, &owner).is_ok());

        // Generation beats target.
        assert_eq!(
            service
                .admit_action(action_request(
                    id,
                    stranger.clone(),
                    CaptureTarget::PrimaryDesktop,
                    (2, 2)
                ))
                .unwrap_err(),
            CaptureActionError::Lookup(CaptureLookupError::GenerationMismatch)
        );
        still_live();

        // Target beats native frame.
        assert_eq!(
            service
                .admit_action(action_request(
                    id,
                    owner.clone(),
                    CaptureTarget::PrimaryDesktop,
                    (3, 2)
                ))
                .unwrap_err(),
            CaptureActionError::Lookup(CaptureLookupError::TargetMismatch)
        );
        still_live();

        // Native frame beats an out-of-bounds screenshot point.
        let mut request = action_request(id, owner.clone(), target.clone(), (3, 2));
        request.screenshot_x = 2.0;
        assert_eq!(
            service.admit_action(request).unwrap_err(),
            CaptureActionError::NativeActionFrameMismatch
        );
        still_live();

        // Retirement refuses a foreign binding without removing the capture.
        assert_eq!(
            service.retire_capture(id, &stranger),
            Err(CaptureLookupError::GenerationMismatch)
        );
        still_live();
    }

    #[test]
    fn mapped_point_overflow_refuses_without_consuming() {
        // Storage validates the transform only at the pixel-centre corners
        // (x <= width - 1), while admission accepts fractional points up to the
        // exclusive width. A huge finite scale passes storage yet overflows for
        // an admitted point between the last pixel centre and the edge.
        let service = CaptureService::new(config(2, 10_000)).unwrap();
        let owner = service.binding("session-a", 1).unwrap();
        let target = CaptureTarget::PrimaryDesktop;
        let id = service
            .publish(CapturePublication {
                screenshot_to_action: ScreenshotToActionTransform::new(
                    f64::MAX,
                    0.0,
                    0.0,
                    1.0,
                    0.0,
                    0.0,
                )
                .unwrap(),
                ..publication(png(2, 2, 1), target.clone(), "session-a", 1)
            })
            .unwrap();
        let at = |x: f64, y: f64| {
            let mut request = action_request(id, owner.clone(), target.clone(), (2, 2));
            request.screenshot_x = x;
            request.screenshot_y = y;
            service.admit_action(request)
        };

        let refusal = at(1.5, 0.5).unwrap_err();
        assert_eq!(refusal, CaptureActionError::InvalidMappedPoint);
        assert_eq!(refusal.wire_code(), "capture_coordinate_invalid");
        assert!(service.read_for_perception(id, &owner).is_ok());
        assert_eq!(
            service.predict_action_refusal(&serde_json::json!({
                "capture_id": id.to_string(),
                "session": "session-a",
            })),
            None
        );

        // An out-of-bounds point that would also overflow reports the point.
        assert_eq!(
            at(2.0, 0.5).unwrap_err(),
            CaptureActionError::InvalidScreenshotPoint
        );

        let admission = at(0.5, 0.5).unwrap();
        assert_eq!(
            (admission.action_x, admission.action_y),
            (0.5 * f64::MAX, 0.5)
        );
    }

    #[test]
    fn encoded_pixel_edges_are_half_open_and_refuse_without_consuming() {
        let service = CaptureService::new(config(2, 10_000)).unwrap();
        let owner = service.binding("edge", 1).unwrap();
        let target = CaptureTarget::PrimaryDesktop;
        let id = service
            .publish(publication(png(2, 2, 1), target.clone(), "edge", 1))
            .unwrap();
        let mut request = action_request(id, owner.clone(), target.clone(), (2, 2));
        request.screenshot_x = 2.0;
        assert_eq!(
            service.admit_action(request).unwrap_err(),
            CaptureActionError::InvalidScreenshotPoint
        );
        assert!(service.read_for_perception(id, &owner).is_ok());

        let mut request = action_request(id, owner.clone(), target.clone(), (2, 2));
        request.screenshot_y = 2.0;
        assert_eq!(
            service.admit_action(request).unwrap_err(),
            CaptureActionError::InvalidScreenshotPoint
        );
        assert!(service.read_for_perception(id, &owner).is_ok());

        let mut request = action_request(id, owner, target, (2, 2));
        request.screenshot_x = 2.0 - f64::EPSILON;
        request.screenshot_y = 2.0 - f64::EPSILON;
        assert!(service.admit_action(request).is_ok());
    }

    #[test]
    fn bounded_maintenance_releases_expired_png_without_lookup_or_store() {
        let (service, clock) = clocked(config(2, 10_000));
        let owner = service.binding("session-a", 1).unwrap();
        let id = service
            .publish(publication(
                png(2, 2, 1),
                CaptureTarget::PrimaryDesktop,
                "session-a",
                1,
            ))
            .unwrap();
        let bytes = service.read_for_perception(id, &owner).unwrap().png_bytes();
        let weak_bytes = Arc::downgrade(&bytes);
        let byte_len = bytes.len();
        drop(bytes);
        clock.advance(Duration::from_secs(10));
        assert_eq!(
            service.prune_expired(),
            PruneOutcome {
                captures_removed: 1,
                encoded_bytes_released: byte_len,
            }
        );
        assert!(weak_bytes.upgrade().is_none());
        assert_eq!(
            service.read_for_perception(id, &owner).unwrap_err(),
            CaptureLookupError::Expired
        );
        assert_eq!(service.retire_runtime(), 0, "pruning left nothing behind");
    }

    #[test]
    fn count_and_byte_limits_evict_oldest_deterministically() {
        let sample = png(2, 2, 1);
        let byte_limit = sample.len() * 2;
        for (name, limits) in [
            ("count", config(2, 100_000)),
            ("bytes", config(4, byte_limit)),
        ] {
            let service = CaptureService::new(limits).unwrap();
            let owner = service.binding("session-a", 1).unwrap();
            let store = || {
                service
                    .publish(publication(
                        sample.clone(),
                        CaptureTarget::PrimaryDesktop,
                        "session-a",
                        1,
                    ))
                    .unwrap()
            };
            let (first, second, third) = (store(), store(), store());
            assert_eq!(
                service.read_for_perception(first, &owner).unwrap_err(),
                CaptureLookupError::Expired,
                "{name} limit evicts the oldest"
            );
            assert!(
                service.read_for_perception(second, &owner).is_ok(),
                "{name}"
            );
            assert!(service.read_for_perception(third, &owner).is_ok(), "{name}");
            assert_eq!(service.retire_runtime(), 2, "{name}");
        }
    }

    #[test]
    fn session_and_runtime_cleanup_are_generation_exact() {
        // One registry holding captures from two runtime generations: the
        // storage seam a single runtime-owned service cannot construct.
        let registry =
            CaptureRegistry::with_clock(config(4, 10_000), Arc::new(ManualClock::default()))
                .unwrap();
        let target = CaptureTarget::PrimaryDesktop;
        let first = binding(1, "same-label", 1);
        let second = binding(1, "same-label", 2);
        let other_runtime = binding(2, "same-label", 1);
        let store = |value: u8, owner: &CaptureBinding| {
            registry
                .store(registration(
                    png(2, 2, value),
                    target.clone(),
                    owner.clone(),
                ))
                .unwrap()
        };
        let first_id = store(1, &first);
        let second_id = store(2, &second);
        let other_id = store(3, &other_runtime);
        let reads = |id, owner: &CaptureBinding| registry.read_for_perception(id, owner).is_ok();

        assert_eq!(registry.retire_session(&first), 1);
        assert!(!reads(first_id, &first));
        assert!(reads(second_id, &second));
        assert!(reads(other_id, &other_runtime));

        assert_eq!(registry.retire_runtime(1), 1);
        assert!(!reads(second_id, &second));
        assert!(reads(other_id, &other_runtime));

        assert_eq!(registry.retire_runtime(2), 1);
        assert!(!reads(other_id, &other_runtime));
        assert_eq!(registry.retire_runtime(2), 0);

        // The service retires only its own runtime generation.
        let service = CaptureService::new(config(4, 10_000)).unwrap();
        let own = service
            .publish(publication(png(2, 2, 4), target.clone(), "same-label", 1))
            .unwrap();
        let foreign = binding(service.runtime_generation() + 1, "same-label", 1);
        let foreign_id = service
            .registry
            .store(registration(png(2, 2, 5), target, foreign.clone()))
            .unwrap();
        assert_eq!(service.retire_runtime(), 1);
        assert_eq!(
            service
                .read_for_perception(own, &service.binding("same-label", 1).unwrap())
                .unwrap_err(),
            CaptureLookupError::Unknown
        );
        assert!(service
            .registry
            .read_for_perception(foreign_id, &foreign)
            .is_ok());
    }

    #[test]
    fn service_round_trips_ids_and_applies_full_affine_once() {
        let service = CaptureService::new(config(4, 10_000)).unwrap();
        let target = CaptureTarget::Window {
            pid: 42,
            window_id: 7,
        };
        let transform = ScreenshotToActionTransform::new(2.0, 0.5, -0.25, 3.0, 11.0, -4.0).unwrap();
        let id = service
            .publish(CapturePublication {
                png_bytes: png(4, 3, 9),
                target: target.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(4, 3).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(40, 30).unwrap(),
                screenshot_to_action: transform,
                session_id: Arc::from("session-a"),
                session_generation: 2,
            })
            .unwrap();
        assert_eq!(service.parse_capture_id(&id.to_string()).unwrap(), id);
        let binding = service.binding("session-a", 2).unwrap();
        let admission = service
            .admit_action(CaptureActionRequest {
                capture_id: id,
                binding: binding.clone(),
                target: target.clone(),
                current_native_action_dimensions: NativeActionDimensions::new(40, 30).unwrap(),
                screenshot_x: 2.5,
                screenshot_y: 1.5,
            })
            .unwrap();
        assert_eq!((admission.action_x, admission.action_y), (16.75, -0.125));
        assert_eq!(admission.target, target);
        assert_eq!(
            service
                .admit_action(CaptureActionRequest {
                    capture_id: id,
                    binding,
                    target: CaptureTarget::Window {
                        pid: 42,
                        window_id: 7,
                    },
                    current_native_action_dimensions: NativeActionDimensions::new(40, 30).unwrap(),
                    screenshot_x: 2.5,
                    screenshot_y: 1.5,
                })
                .unwrap_err(),
            CaptureActionError::Lookup(CaptureLookupError::Unknown)
        );
    }

    #[test]
    fn invalid_action_point_does_not_consume_capture() {
        let service = CaptureService::new(config(4, 10_000)).unwrap();
        let target = CaptureTarget::PrimaryDesktop;
        let id = service
            .publish(CapturePublication {
                png_bytes: png(2, 2, 5),
                target: target.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::identity(),
                session_id: Arc::from("session-a"),
                session_generation: 1,
            })
            .unwrap();
        let binding = service.binding("session-a", 1).unwrap();
        assert_eq!(
            service
                .admit_action(CaptureActionRequest {
                    capture_id: id,
                    binding: binding.clone(),
                    target: target.clone(),
                    current_native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
                    screenshot_x: f64::NAN,
                    screenshot_y: 0.0,
                })
                .unwrap_err(),
            CaptureActionError::InvalidScreenshotPoint
        );
        assert!(service.read_for_perception(id, &binding).is_ok());
    }

    #[test]
    fn capture_id_parser_rejects_noncanonical_ids() {
        let id = CaptureId {
            namespace: [0xab; 16],
            sequence: 15,
        };
        assert_eq!(id.to_string().parse::<CaptureId>().unwrap(), id);
        for invalid in [
            "",
            "capture_deadbeef_000000000000000f",
            "capture_zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz_000000000000000f",
            "capture_abababababababababababababababab_0_f",
        ] {
            assert_eq!(
                invalid.parse::<CaptureId>().unwrap_err(),
                CaptureIdParseError::InvalidFormat
            );
        }
    }

    #[test]
    fn service_owns_session_generation_and_advances_it_on_retirement() {
        let service = CaptureService::new(config(4, 10_000)).unwrap();
        let first = service.session_binding(Some("runtime/session-a")).unwrap();
        assert_eq!(first.session_generation(), 1);
        assert_eq!(service.retire_session_id("runtime/session-a"), 0);
        let second = service.current_binding("runtime/session-a").unwrap();
        assert_eq!(second.session_generation(), 2);
        assert_eq!(first.runtime_generation(), second.runtime_generation());
        for missing in [None, Some(" ")] {
            assert_eq!(
                service.session_binding(missing).unwrap_err(),
                CaptureStoreError::InvalidBinding
            );
        }
    }

    #[test]
    fn poisoned_registry_and_session_locks_recover_without_panicking_or_underflowing() {
        let service = Arc::new(CaptureService::new(config(2, 10_000)).unwrap());
        let owner = service.binding("poisoned", 1).unwrap();
        let id = service
            .publish(publication(
                png(2, 2, 1),
                CaptureTarget::PrimaryDesktop,
                "poisoned",
                1,
            ))
            .unwrap();
        let poisoned_registry = service.clone();
        assert!(std::thread::spawn(move || {
            let mut inner = poisoned_registry.registry.inner.lock().unwrap();
            inner.total_bytes = 0;
            panic!("poison registry lock");
        })
        .join()
        .is_err());
        assert_eq!(service.retire_capture(id, &owner), Ok(()));
        assert_eq!(service.registry.lock_inner().total_bytes, 0);

        let service = Arc::new(CaptureService::new(config(2, 10_000)).unwrap());
        let poisoned_sessions = service.clone();
        assert!(std::thread::spawn(move || {
            let _guard = poisoned_sessions.session_generations.lock().unwrap();
            panic!("poison session lock");
        })
        .join()
        .is_err());
        assert_eq!(
            service
                .current_binding("still-available")
                .unwrap()
                .session_generation(),
            1
        );
    }

    #[test]
    fn session_explained_capture_misses_carry_the_session_hint() {
        for (error, hinted) in [
            (CaptureLookupError::Unknown, true),
            (CaptureLookupError::GenerationMismatch, true),
            (CaptureLookupError::Expired, false),
            (CaptureLookupError::TargetMismatch, false),
        ] {
            let expected = hinted.then_some(CAPTURE_SESSION_HINT);
            assert_eq!(error.session_hint(), expected);
            assert_eq!(
                admission_session_hint(&anyhow::Error::new(CaptureActionError::Lookup(error))),
                expected
            );
        }
        assert_eq!(
            admission_session_hint(&anyhow::Error::new(
                CaptureActionError::InvalidScreenshotPoint
            )),
            None
        );
        assert_eq!(
            admission_session_hint(&anyhow::Error::new(CaptureIdParseError::InvalidFormat)),
            None
        );
    }

    #[test]
    fn capture_refusals_have_one_wire_code_table() {
        for (error, code) in [
            (
                CaptureActionError::Lookup(CaptureLookupError::Unknown),
                "capture_not_found",
            ),
            (
                CaptureActionError::Lookup(CaptureLookupError::Expired),
                "capture_expired",
            ),
            (
                CaptureActionError::Lookup(CaptureLookupError::GenerationMismatch),
                "capture_generation_mismatch",
            ),
            (
                CaptureActionError::Lookup(CaptureLookupError::TargetMismatch),
                "capture_target_mismatch",
            ),
            (
                CaptureActionError::InvalidScreenshotPoint,
                "capture_coordinate_invalid",
            ),
            (
                CaptureActionError::InvalidMappedPoint,
                "capture_coordinate_invalid",
            ),
            (
                CaptureActionError::NativeActionFrameMismatch,
                "capture_frame_mismatch",
            ),
        ] {
            assert_eq!(error.wire_code(), code);
            assert_eq!(admission_error_code(&anyhow::Error::new(error)), code);
        }
        assert_eq!(
            admission_error_code(&anyhow::Error::new(CaptureIdParseError::InvalidFormat)),
            "capture_id_invalid"
        );
        assert_eq!(
            admission_error_code(&anyhow::anyhow!("live target unavailable")),
            "capture_action_refused"
        );
    }

    #[test]
    fn refusal_prediction_matches_admission_without_consuming_the_capture() {
        let clock = Arc::new(ManualClock::default());
        let service = CaptureService::with_clock(config(4, 10_000), clock.clone()).unwrap();
        let args = serde_json::json!({"session": "predict"});
        let binding = service.session_binding(args["session"].as_str()).unwrap();
        let publish = || {
            service
                .publish(CapturePublication {
                    png_bytes: png(2, 2, 1),
                    target: CaptureTarget::PrimaryDesktop,
                    encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
                    native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
                    screenshot_to_action: ScreenshotToActionTransform::identity(),
                    session_id: Arc::<str>::from("predict"),
                    session_generation: binding.session_generation(),
                })
                .unwrap()
        };
        let with_capture = |id: &str, session: Option<&str>| {
            let mut value = serde_json::json!({"capture_id": id, "x": 0, "y": 0});
            if let Some(session) = session {
                value["session"] = serde_json::json!(session);
            }
            value
        };
        let admit = |id: CaptureId| {
            service.admit_action(CaptureActionRequest {
                capture_id: id,
                binding: binding.clone(),
                target: CaptureTarget::PrimaryDesktop,
                current_native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
                screenshot_x: 0.0,
                screenshot_y: 0.0,
            })
        };

        assert_eq!(service.predict_action_refusal(&args), None, "no capture_id");
        assert_eq!(
            service.predict_action_refusal(&with_capture("not-a-capture", Some("predict"))),
            Some(CAPTURE_ID_INVALID_CODE)
        );

        let live = publish();
        let live_text = live.to_string();
        assert_eq!(
            service.predict_action_refusal(&with_capture(&live_text, None)),
            Some("capture_binding_failed")
        );
        assert_eq!(
            service.predict_action_refusal(&with_capture(&live_text, Some("other"))),
            Some("capture_generation_mismatch")
        );
        // Predicting admissibility must not consume the one-shot capture.
        assert_eq!(
            service.predict_action_refusal(&with_capture(&live_text, Some("predict"))),
            None
        );
        admit(live).expect("prediction left the capture admissible");
        assert_eq!(
            service.predict_action_refusal(&with_capture(&live_text, Some("predict"))),
            Some("capture_not_found")
        );
        assert_eq!(admit(live).unwrap_err().wire_code(), "capture_not_found");

        let expiring = publish();
        clock.advance(Duration::from_secs(11));
        assert_eq!(
            service.predict_action_refusal(&with_capture(&expiring.to_string(), Some("predict"))),
            Some("capture_expired")
        );
        assert_eq!(admit(expiring).unwrap_err().wire_code(), "capture_expired");
    }
}
