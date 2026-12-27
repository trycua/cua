// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Length-prefixed stdio protocol and offline inference worker.
//!
//! Production startup requires a local model manifest and a local ONNX Runtime
//! CPU library. Every artifact is hashed before ONNX Runtime is initialized;
//! this crate never downloads models or runtime binaries. The fixture backend
//! is an explicit deterministic test mode and never impersonates inference.

mod manifest;
mod postprocess;
mod preprocess;
mod runtime;

use std::{
    io::{self, Cursor, Read, Write},
    path::Path,
};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use image::{ImageError, ImageFormat, ImageReader, Limits, RgbImage};
pub use manifest::{ManifestError, ModelManifest, ValidatedManifest};
use runtime::{InferenceRegion, OnnxBackend};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;

pub const PROTOCOL_VERSION: &str = "cua-perception/1";
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_IMAGE_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_IMAGE_DIMENSION: u32 = 8_192;
pub const MAX_IMAGE_PIXELS: u64 = 32 * 1024 * 1024;
const MAX_DECODE_ALLOC_BYTES: u64 = MAX_IMAGE_PIXELS * 4;

const FIXTURE_PNG_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
const FIXTURE_SHA256: &str = "431ced6916a2a21a156e38701afe55bbd7f88969fbbfc56d7fe099d47f265460";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    Empty,
    Oversized { declared: usize, maximum: usize },
    TruncatedPrefix { received: usize },
    TruncatedPayload { declared: usize, received: usize },
    Io(String),
}

impl FrameError {
    fn code(&self) -> &'static str {
        match self {
            Self::Empty
            | Self::Oversized { .. }
            | Self::TruncatedPrefix { .. }
            | Self::TruncatedPayload { .. } => "invalid_frame",
            Self::Io(_) => "io_error",
        }
    }

    fn message(&self) -> String {
        match self {
            Self::Empty => "frame payload must not be empty".to_owned(),
            Self::Oversized { declared, maximum } => {
                format!("frame declares {declared} bytes; maximum is {maximum}")
            }
            Self::TruncatedPrefix { received } => {
                format!("frame length prefix is incomplete: received {received} of 4 bytes")
            }
            Self::TruncatedPayload { declared, received } => {
                format!("frame declares {declared} bytes but only {received} were received")
            }
            Self::Io(message) => message.clone(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    protocol: String,
    request_id: String,
    #[serde(flatten)]
    command: Command,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
enum Command {
    Health(EmptyParams),
    SelfTest(EmptyParams),
    Parse(ParseParams),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyParams {}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ParseParams {
    capture_id: String,
    image: ImageInput,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ImageInput {
    media_type: String,
    width: u32,
    height: u32,
    byte_length: u64,
    data_base64: String,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Response {
    protocol: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_id: Option<String>,
    #[serde(flatten)]
    outcome: Outcome,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Outcome {
    Ok { result: Value },
    Error { error: ProtocolError },
}

#[derive(Debug, Serialize, PartialEq)]
pub struct ProtocolError {
    code: &'static str,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    details: Option<Value>,
}

impl Response {
    fn ok(request_id: String, result: Value) -> Self {
        Self {
            protocol: PROTOCOL_VERSION,
            request_id: Some(request_id),
            outcome: Outcome::Ok { result },
        }
    }

    fn error(
        request_id: Option<String>,
        code: &'static str,
        message: impl Into<String>,
        details: Option<Value>,
    ) -> Self {
        Self {
            protocol: PROTOCOL_VERSION,
            request_id,
            outcome: Outcome::Error {
                error: ProtocolError {
                    code,
                    message: message.into(),
                    details,
                },
            },
        }
    }

    pub fn from_frame_error(error: &FrameError) -> Self {
        Self::error(None, error.code(), error.message(), None)
    }
}

#[derive(Debug, Error)]
pub enum StartupError {
    #[error(transparent)]
    Manifest(#[from] ManifestError),
    #[error(transparent)]
    Inference(#[from] runtime::InferenceError),
    #[error("invalid extension identity: {0}")]
    InvalidExtensionIdentity(String),
}

enum Backend {
    Fixture,
    Onnx(Box<OnnxBackend>),
}

pub struct Worker {
    backend: Backend,
    extension_id: String,
    extension_version: String,
}

impl Worker {
    pub fn fixture() -> Self {
        Self {
            backend: Backend::Fixture,
            extension_id: env!("CARGO_PKG_NAME").to_owned(),
            extension_version: env!("CARGO_PKG_VERSION").to_owned(),
        }
    }

    pub fn from_manifest_with_extension_identity(
        manifest_path: &Path,
        runtime_library_path: &Path,
        extension_id: &str,
        extension_version: &str,
    ) -> Result<Self, StartupError> {
        validate_extension_identity(extension_id, extension_version)?;
        let validated = ValidatedManifest::load(manifest_path, runtime_library_path)?;
        Ok(Self {
            backend: Backend::Onnx(Box::new(OnnxBackend::load(validated)?)),
            extension_id: extension_id.to_owned(),
            extension_version: extension_version.to_owned(),
        })
    }

    pub fn handle_payload(&self, payload: &[u8]) -> Response {
        let value: Value = match serde_json::from_slice(payload) {
            Ok(value) => value,
            Err(error) => {
                return Response::error(
                    None,
                    "invalid_json",
                    "request payload is not valid JSON",
                    Some(json!({ "reason": error.to_string() })),
                )
            }
        };
        let request_id = value
            .get("request_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let request: Request = match serde_json::from_value(value) {
            Ok(request) => request,
            Err(error) => {
                return Response::error(
                    request_id,
                    "invalid_request",
                    "request does not match the v1 schema",
                    Some(json!({ "reason": error.to_string() })),
                )
            }
        };
        if request.protocol != PROTOCOL_VERSION {
            return Response::error(
                Some(request.request_id),
                "incompatible_protocol",
                format!("unsupported protocol version: {}", request.protocol),
                Some(json!({ "supported": [PROTOCOL_VERSION] })),
            );
        }
        if request.request_id.is_empty() || request.request_id.len() > 128 {
            return Response::error(
                Some(request.request_id),
                "invalid_request",
                "request_id must contain 1 to 128 bytes",
                None,
            );
        }

        let result = match request.command {
            Command::Health(_) => Ok(self.health()),
            Command::SelfTest(_) => self.self_test(),
            Command::Parse(params) => self.parse(params),
        };
        match result {
            Ok(result) => Response::ok(request.request_id, result),
            Err(error) => Response::error(
                Some(request.request_id),
                error.code,
                error.message,
                error.details,
            ),
        }
    }

    fn health(&self) -> Value {
        let mut value = match &self.backend {
            Backend::Fixture => json!({
                "ready": true,
                "protocol": PROTOCOL_VERSION,
                "runtime": "fixture_only",
                "identity": { "backend": "deterministic_fixture", "fixture_sha256": FIXTURE_SHA256 },
                "capabilities": ["health", "self_test", "parse_fixture"]
            }),
            Backend::Onnx(backend) => json!({
                "ready": true,
                "protocol": PROTOCOL_VERSION,
                "runtime": "onnx_runtime_cpu",
                "identity": backend.identity(),
                "capabilities": ["health", "self_test", "parse", "icon_detection", "ocr"]
            }),
        };
        self.bind_extension_identity(&mut value);
        value
    }

    fn self_test(&self) -> Result<Value, WorkerError> {
        let mut value = match &self.backend {
            Backend::Fixture => run_fixture_self_test(),
            Backend::Onnx(backend) => backend
                .self_test()
                .map_err(|error| WorkerError::new("self_test_failed", error.to_string())),
        }?;
        self.bind_extension_identity(&mut value);
        Ok(value)
    }

    fn parse(&self, params: ParseParams) -> Result<Value, WorkerError> {
        if params.capture_id.is_empty() || params.capture_id.len() > 256 {
            return Err(WorkerError::new(
                "invalid_request",
                "capture_id must contain 1 to 256 bytes",
            ));
        }
        let ValidatedImage { decoded, sha256 } = validate_image(&params.image)?;
        match &self.backend {
            Backend::Fixture => {
                if sha256 != FIXTURE_SHA256 {
                    return Err(WorkerError::new(
                        "unsupported_fixture",
                        "fixture mode accepts only its deterministic test image",
                    )
                    .with_details(json!({ "sha256": sha256 })));
                }
                Ok(fixture_result(
                    &params.capture_id,
                    &self.extension_id,
                    &self.extension_version,
                ))
            }
            Backend::Onnx(backend) => {
                let regions = backend
                    .parse(&decoded)
                    .map_err(|error| WorkerError::new("inference_failed", error.to_string()))?;
                Ok(inference_result(
                    &params.capture_id,
                    &sha256,
                    params.image.width,
                    params.image.height,
                    regions,
                    backend.identity(),
                    (&self.extension_id, &self.extension_version),
                ))
            }
        }
    }

    fn bind_extension_identity(&self, value: &mut Value) {
        if let Some(root) = value.as_object_mut() {
            let identity = root.entry("identity").or_insert_with(|| json!({}));
            if let Some(identity) = identity.as_object_mut() {
                identity.insert(
                    "extension".to_owned(),
                    json!({
                        "id": self.extension_id,
                        "version": self.extension_version,
                    }),
                );
            }
        }
    }
}

fn validate_extension_identity(id: &str, version: &str) -> Result<(), StartupError> {
    fn valid(value: &str) -> bool {
        !value.is_empty()
            && value.len() <= 128
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    }
    if !valid(id) || !valid(version) {
        return Err(StartupError::InvalidExtensionIdentity(
            "id and version must contain 1 to 128 ASCII letters, digits, dots, underscores, or hyphens"
                .to_owned(),
        ));
    }
    Ok(())
}

/// Compatibility helper for deterministic protocol tests.
pub fn handle_payload(payload: &[u8]) -> Response {
    Worker::fixture().handle_payload(payload)
}

struct WorkerError {
    code: &'static str,
    message: String,
    details: Option<Value>,
}

impl WorkerError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: None,
        }
    }

    fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }
}

struct ValidatedImage {
    decoded: RgbImage,
    sha256: String,
}

fn validate_image(image: &ImageInput) -> Result<ValidatedImage, WorkerError> {
    if image.media_type != "image/png" && image.media_type != "image/jpeg" {
        return Err(WorkerError::new(
            "invalid_image",
            "media_type must be image/png or image/jpeg",
        ));
    }
    if image.width == 0
        || image.height == 0
        || image.width > MAX_IMAGE_DIMENSION
        || image.height > MAX_IMAGE_DIMENSION
        || u64::from(image.width) * u64::from(image.height) > MAX_IMAGE_PIXELS
    {
        return Err(
            WorkerError::new("invalid_image", "image dimensions exceed protocol limits")
                .with_details(json!({
                    "width": image.width,
                    "height": image.height,
                    "max_dimension": MAX_IMAGE_DIMENSION,
                    "max_pixels": MAX_IMAGE_PIXELS
                })),
        );
    }
    if image.byte_length == 0 || image.byte_length > MAX_IMAGE_BYTES {
        return Err(
            WorkerError::new("invalid_image", "image byte_length exceeds protocol limits")
                .with_details(json!({
                    "byte_length": image.byte_length,
                    "max_bytes": MAX_IMAGE_BYTES
                })),
        );
    }
    let byte_length = usize::try_from(image.byte_length).map_err(|_| {
        WorkerError::new(
            "invalid_image",
            "image byte_length cannot be represented on this platform",
        )
    })?;
    let expected_base64_length = byte_length.div_ceil(3) * 4;
    if image.data_base64.len() != expected_base64_length {
        return Err(WorkerError::new(
            "invalid_image",
            "data_base64 length is inconsistent with byte_length",
        )
        .with_details(json!({
            "declared_byte_length": image.byte_length,
            "expected_base64_length": expected_base64_length,
            "actual_base64_length": image.data_base64.len()
        })));
    }
    let bytes = BASE64.decode(&image.data_base64).map_err(|error| {
        WorkerError::new("invalid_image", "data_base64 is not valid base64")
            .with_details(json!({ "reason": error.to_string() }))
    })?;
    if bytes.len() != byte_length {
        return Err(WorkerError::new(
            "invalid_image",
            "decoded image length does not match byte_length",
        ));
    }
    let format = if image.media_type == "image/png" {
        ImageFormat::Png
    } else {
        ImageFormat::Jpeg
    };
    let actual = image_reader(&bytes, format)
        .into_dimensions()
        .map_err(|error| map_image_error(error, format))?;
    if u64::from(actual.0) * u64::from(actual.1) > MAX_IMAGE_PIXELS {
        return Err(WorkerError::new(
            "invalid_image",
            if format == ImageFormat::Png {
                "decoded PNG dimensions exceed image resource limits"
            } else {
                "decoded JPEG dimensions exceed image resource limits"
            },
        ));
    }
    if actual != (image.width, image.height) {
        return Err(WorkerError::new(
            "invalid_image",
            "decoded image dimensions do not match metadata",
        )
        .with_details(json!({
            "declared": { "width": image.width, "height": image.height },
            "actual": { "width": actual.0, "height": actual.1 }
        })));
    }
    let decoded = image_reader(&bytes, format)
        .decode()
        .map_err(|error| map_image_error(error, format))?
        .into_rgb8();
    Ok(ValidatedImage {
        sha256: format!("{:x}", Sha256::digest(&bytes)),
        decoded,
    })
}

fn image_reader(bytes: &[u8], format: ImageFormat) -> ImageReader<Cursor<&[u8]>> {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits);
    reader
}

fn map_image_error(error: ImageError, format: ImageFormat) -> WorkerError {
    let label = if format == ImageFormat::Png {
        "PNG"
    } else {
        "JPEG"
    };
    match error {
        ImageError::Limits(_) => WorkerError::new(
            "invalid_image",
            format!("decoded {label} exceeds image resource limits"),
        )
        .with_details(json!({ "reason": error.to_string() })),
        _ => WorkerError::new(
            "invalid_image",
            format!("image bytes are not a valid {label}"),
        )
        .with_details(json!({ "reason": error.to_string() })),
    }
}

fn fixture_result(capture_id: &str, extension_id: &str, extension_version: &str) -> Value {
    json!({
        "capture_id": capture_id,
        "image": { "sha256": FIXTURE_SHA256, "width": 1, "height": 1 },
        "coordinate_space": "image_pixels",
        "regions": [{
            "id": "fixture-text-1",
            "kind": "text",
            "bounds": { "x": 0, "y": 0, "width": 1, "height": 1 },
            "text": "fixture",
            "confidence": 1.0,
            "interactive": false
        }],
        "runtime": "fixture_only",
        "identity": {
            "extension": {
                "id": extension_id,
                "version": extension_version
            },
            "backend": "deterministic_fixture",
            "fixture_sha256": FIXTURE_SHA256
        }
    })
}

fn inference_result(
    capture_id: &str,
    sha256: &str,
    width: u32,
    height: u32,
    regions: Vec<InferenceRegion>,
    identity: Value,
    extension_identity: (&str, &str),
) -> Value {
    let (extension_id, extension_version) = extension_identity;
    let mut identity = identity;
    if let Some(identity) = identity.as_object_mut() {
        identity.insert(
            "extension".to_owned(),
            json!({
                "id": extension_id,
                "version": extension_version
            }),
        );
    }
    // Driver validates the whole parse and rejects it if any region is empty,
    // outside the image, or carries whitespace-only text, so drop such
    // regions here instead of failing every region with them.
    let regions = regions
        .into_iter()
        .filter_map(|region| {
            let x = (region.bounds.x1.floor().max(0.0) as u32).min(width);
            let y = (region.bounds.y1.floor().max(0.0) as u32).min(height);
            let right = region.bounds.x2.ceil().min(width as f32).max(0.0) as u32;
            let bottom = region.bounds.y2.ceil().min(height as f32).max(0.0) as u32;
            let blank_text = region
                .text
                .as_deref()
                .is_some_and(|text| text.trim().is_empty());
            (right > x && bottom > y && !blank_text).then_some((region, x, y, right, bottom))
        })
        .enumerate()
        .map(|(index, (region, x, y, right, bottom))| {
            let kind = region.kind;
            let class_id = region.class_id;
            let mut value = json!({
                "id": format!("{}-{}", kind, index + 1),
                "kind": kind,
                "bounds": { "x": x, "y": y, "width": right - x, "height": bottom - y },
                "confidence": region.confidence,
                "interactive": false
            });
            if let Some(text) = region.text {
                value["text"] = Value::String(text);
            }
            if let Some(class_id) = class_id {
                value["class_id"] = json!(class_id);
            }
            if kind == "icon" {
                value["label"] = Value::String(
                    class_id.map_or_else(|| "icon".to_owned(), |id| format!("icon-class-{id}")),
                );
            }
            value
        })
        .collect::<Vec<_>>();
    json!({
        "capture_id": capture_id,
        "image": { "sha256": sha256, "width": width, "height": height },
        "coordinate_space": "image_pixels",
        "regions": regions,
        "runtime": "onnx_runtime_cpu",
        "identity": identity,
        "text_geometry": "axis_aligned_bounds"
    })
}

fn run_fixture_self_test() -> Result<Value, WorkerError> {
    let bytes = BASE64
        .decode(FIXTURE_PNG_BASE64)
        .map_err(|error| WorkerError::new("self_test_failed", error.to_string()))?;
    let request = ParseParams {
        capture_id: "self-test".to_owned(),
        image: ImageInput {
            media_type: "image/png".to_owned(),
            width: 1,
            height: 1,
            byte_length: bytes.len() as u64,
            data_base64: FIXTURE_PNG_BASE64.to_owned(),
        },
    };
    let result = Worker::fixture().parse(request)?;
    if result
        != fixture_result(
            "self-test",
            env!("CARGO_PKG_NAME"),
            env!("CARGO_PKG_VERSION"),
        )
    {
        return Err(WorkerError::new(
            "self_test_failed",
            "fixture parser produced an unexpected result",
        ));
    }
    Ok(json!({
        "passed": true,
        "checks": ["fixture_decode", "image_validation", "known_answer_fixture"],
        "identity": { "backend": "deterministic_fixture", "fixture_sha256": FIXTURE_SHA256 }
    }))
}

pub fn read_frame(reader: &mut impl Read) -> Result<Option<Vec<u8>>, FrameError> {
    let mut prefix = [0_u8; 4];
    let mut prefix_read = 0;
    while prefix_read < prefix.len() {
        match reader.read(&mut prefix[prefix_read..]) {
            Ok(0) if prefix_read == 0 => return Ok(None),
            Ok(0) => {
                return Err(FrameError::TruncatedPrefix {
                    received: prefix_read,
                })
            }
            Ok(count) => prefix_read += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(FrameError::Io(error.to_string())),
        }
    }
    let declared = u32::from_be_bytes(prefix) as usize;
    // A zero-length frame is unambiguous and consumes exactly its prefix. Let
    // the request parser return invalid_json, then continue with the next frame.
    if declared == 0 {
        return Ok(Some(Vec::new()));
    }
    if declared > MAX_FRAME_BYTES {
        return Err(FrameError::Oversized {
            declared,
            maximum: MAX_FRAME_BYTES,
        });
    }
    let mut payload = vec![0_u8; declared];
    let mut received = 0;
    while received < declared {
        match reader.read(&mut payload[received..]) {
            Ok(0) => return Err(FrameError::TruncatedPayload { declared, received }),
            Ok(count) => received += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(FrameError::Io(error.to_string())),
        }
    }
    Ok(Some(payload))
}

pub fn write_frame(writer: &mut impl Write, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "frame contains {} bytes; maximum is {MAX_FRAME_BYTES}",
                payload.len()
            ),
        ));
    }
    let length = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame exceeds u32 length"))?;
    writer.write_all(&length.to_be_bytes())?;
    writer.write_all(payload)?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::postprocess::Rect;

    #[test]
    fn the_worker_links_no_network_or_desktop_crate() {
        let manifest = include_str!("../Cargo.toml");
        for forbidden in [
            "reqwest",
            "hyper",
            "ureq",
            "tokio-tungstenite",
            "platform-linux",
            "platform-macos",
            "platform-windows",
            "cua-driver-core",
        ] {
            assert!(
                !manifest.contains(forbidden),
                "cua-perception must not depend on {forbidden}"
            );
        }
    }

    #[test]
    fn caller_supplied_extension_identity_is_reported_and_invalid_values_fail_closed() {
        let worker = Worker {
            backend: Backend::Fixture,
            extension_id: "cua-perception".to_owned(),
            extension_version: "0.1.0".to_owned(),
        };
        let health = worker.health();
        assert_eq!(
            health["identity"]["extension"],
            json!({"id": "cua-perception", "version": "0.1.0"})
        );

        let error = match Worker::from_manifest_with_extension_identity(
            Path::new("absent-manifest"),
            Path::new("absent-runtime"),
            "cua/perception",
            "0.1.0",
        ) {
            Ok(_) => panic!("an unsafe identity must fail before reading artifacts"),
            Err(error) => error,
        };
        assert!(matches!(error, StartupError::InvalidExtensionIdentity(_)));
    }

    #[test]
    fn private_inference_regions_map_to_protocol_dto() {
        let result = inference_result(
            "capture-1",
            "abc123",
            100,
            50,
            vec![
                InferenceRegion {
                    kind: "text",
                    bounds: Rect {
                        x1: 1.2,
                        y1: 2.8,
                        x2: 10.1,
                        y2: 12.2,
                    },
                    text: Some("Send".to_owned()),
                    confidence: 0.75,
                    class_id: None,
                },
                InferenceRegion {
                    kind: "icon",
                    bounds: Rect {
                        x1: 90.0,
                        y1: 40.0,
                        x2: 110.0,
                        y2: 60.0,
                    },
                    text: None,
                    confidence: 0.5,
                    class_id: Some(4),
                },
            ],
            json!({ "backend": "test" }),
            (env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")),
        );
        let encoded = serde_json::to_vec(&result).unwrap();
        let decoded: Value = serde_json::from_slice(&encoded).unwrap();

        assert_eq!(decoded["capture_id"], "capture-1");
        assert_eq!(
            decoded["regions"],
            json!([
                {
                    "id": "text-1", "kind": "text",
                    "bounds": { "x": 1, "y": 2, "width": 10, "height": 11 },
                    "confidence": 0.75, "text": "Send", "interactive": false
                },
                {
                    "id": "icon-2", "kind": "icon",
                    "bounds": { "x": 90, "y": 40, "width": 10, "height": 10 },
                    "confidence": 0.5, "class_id": 4, "label": "icon-class-4",
                    "interactive": false
                }
            ])
        );
        assert_eq!(
            decoded["identity"]["extension"],
            json!({
                "id": env!("CARGO_PKG_NAME"),
                "version": env!("CARGO_PKG_VERSION")
            })
        );
        assert_eq!(decoded["text_geometry"], "axis_aligned_bounds");
    }

    #[test]
    fn degenerate_and_blank_regions_are_dropped_before_numbering() {
        let region = |kind: &'static str, x1: f32, x2: f32, text: Option<&str>| InferenceRegion {
            kind,
            bounds: Rect {
                x1,
                y1: 1.0,
                x2,
                y2: 9.0,
            },
            text: text.map(str::to_owned),
            confidence: 0.9,
            class_id: None,
        };
        let result = inference_result(
            "capture-1",
            "abc123",
            100,
            50,
            vec![
                region("text", 1.0, 5.0, Some(" ")),
                region("icon", 100.0, 120.0, None),
                region("text", 3.0, 3.0, Some("zero width")),
                region("text", 10.0, 30.0, Some("Submit")),
            ],
            json!({ "backend": "test" }),
            (env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")),
        );
        assert_eq!(
            result["regions"],
            json!([{
                "id": "text-1", "kind": "text",
                "bounds": { "x": 10, "y": 1, "width": 20, "height": 8 },
                "confidence": 0.8999999761581421, "text": "Submit", "interactive": false
            }])
        );
    }
}
