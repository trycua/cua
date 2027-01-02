// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The boundary between SDK window reads and the live camera. Only a
//! process boundary (or an encoded host tool) requires a decoder.

use crate::{scope_label, structured, Driver, MAX_FRAME_BYTES};
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use cua_driver_core::image_utils::{EncodedScreenshot, RgbaFrame, ScreenshotEncoding};
use cua_driver_sdk::ImageContent;
use serde_json::Value;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub(super) struct LiveFrame {
    pub pixels: Arc<RgbaFrame>,
    pub hash: [u8; 32],
}

impl LiveFrame {
    pub fn new(pixels: Arc<RgbaFrame>) -> Result<Self> {
        // Two layouts of the same colors are the same sample. A different
        // geometry with the same packed bytes is a different input space.
        let mut digest = blake3::Hasher::new();
        digest.update(&pixels.width.to_le_bytes());
        digest.update(&pixels.height.to_le_bytes());
        pixels.write_rgba(&mut digest)?;
        Ok(Self {
            pixels,
            hash: digest.finalize().into(),
        })
    }
}

pub(super) struct WindowRead {
    pub text: String,
    pub is_error: bool,
    pub data: Value,
    pub frame: Option<LiveFrame>,
}

pub(super) async fn read(driver: &Driver, mut args: Value) -> Result<WindowRead> {
    driver.target.verify()?;
    let owner = driver.transport.as_deref();
    if let Some(transport) = owner {
        scope_label(&mut args, &driver.scope, transport);
    }
    let cap = args["max_image_dimension"].as_u64().unwrap_or_default() as u32;
    let result = driver
        .mode()
        .scope(Box::pin(
            driver.sdk.call_window_state_with_frame(args, owner),
        ))
        .await;
    driver.target.verify()?;
    let (result, pixels) = result?;
    if result.is_error && result.structured_json.is_none() {
        bail!("{}", result.text);
    }
    let data = structured(&result)?;
    let images = result.images;
    let frame = if result.is_error || (pixels.is_none() && images.is_empty()) {
        None
    } else {
        // Neither a remote decode nor a full-frame digest should hold up Stop.
        let frame = tokio::task::spawn_blocking(move || from_sdk(pixels, images, cap)).await??;
        ensure!(
            data["screenshot_width"]
                .as_u64()
                .is_none_or(|w| w == u64::from(frame.pixels.width))
                && data["screenshot_height"]
                    .as_u64()
                    .is_none_or(|h| h == u64::from(frame.pixels.height)),
            "driver frame dimensions differ from the observation"
        );
        driver.target.verify()?;
        Some(frame)
    };
    Ok(WindowRead {
        text: result.text,
        is_error: result.is_error,
        data,
        frame,
    })
}

/// A desktop picture as the core encoded it: handed over in process, or as
/// the one image of the reply.
pub(super) fn encoded(
    image: Option<EncodedScreenshot>,
    images: Vec<ImageContent>,
    data: &Value,
) -> Result<EncodedScreenshot> {
    if let Some(image) = image {
        return Ok(image);
    }
    let [image] = images.as_slice() else {
        bail!("no unique frame");
    };
    let encoding = match image.mime_type.as_str() {
        "image/png" => ScreenshotEncoding::Png,
        "image/jpeg" => ScreenshotEncoding::Jpeg { quality: 85 },
        _ => bail!("unsupported driver frame format"),
    };
    let side = |name: &str| data[name].as_u64().and_then(|n| u32::try_from(n).ok());
    let (width, height) = side("screenshot_width")
        .zip(side("screenshot_height"))
        .context("driver frame has no size")?;
    Ok(EncodedScreenshot {
        bytes: STANDARD.decode(&image.data_base64)?,
        width,
        height,
        encoding,
    })
}

fn from_sdk(
    pixels: Option<Arc<RgbaFrame>>,
    images: Vec<ImageContent>,
    cap: u32,
) -> Result<LiveFrame> {
    match (pixels, images.as_slice()) {
        (Some(frame), []) => LiveFrame::new(frame),
        (None, [image]) => {
            ensure!(
                image.data_base64.len() <= MAX_FRAME_BYTES,
                "oversized frame"
            );
            let format = match image.mime_type.as_str() {
                "image/png" => image::ImageFormat::Png,
                "image/jpeg" => image::ImageFormat::Jpeg,
                _ => bail!("unsupported driver frame format"),
            };
            let bytes = STANDARD.decode(&image.data_base64)?;
            let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
            let mut limits = image::Limits::default();
            limits.max_image_width = (cap != 0).then_some(cap);
            limits.max_image_height = limits.max_image_width;
            reader.limits(limits);
            let image = reader.decode()?.into_rgba8();
            LiveFrame::new(Arc::new(RgbaFrame {
                width: image.width(),
                height: image.height(),
                format: Default::default(),
                pixels: image.into_raw(),
            }))
        }
        _ => bail!("no unique frame"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::image_utils::PixelFormat;

    #[test]
    fn embedded_reads_share_native_pixels_and_remote_reads_decode_once() {
        let original = Arc::new(RgbaFrame {
            width: 3,
            height: 2,
            format: PixelFormat::Bgrx8,
            pixels: [3, 2, 1, 19].repeat(6),
        });
        let local = from_sdk(Some(original.clone()), vec![], 3).unwrap();
        assert!(Arc::ptr_eq(&original, &local.pixels));
        assert_eq!(local.pixels.format, PixelFormat::Bgrx8);
        for encoding in [
            ScreenshotEncoding::Png,
            ScreenshotEncoding::Jpeg { quality: 85 },
        ] {
            let block = ImageContent {
                mime_type: encoding.mime_type().into(),
                data_base64: STANDARD.encode(original.encode_pixels(encoding).unwrap().bytes),
            };
            let remote = from_sdk(None, vec![block.clone()], 3).unwrap();
            assert_eq!(remote.pixels.dimensions().unwrap(), (3, 2));
            if encoding == ScreenshotEncoding::Png {
                assert_eq!(remote.hash, local.hash);
                assert_eq!(remote.pixels.rgba_at(0, 0), [1, 2, 3, 255]);
            }
            assert!(from_sdk(None, vec![block.clone()], 2).is_err());
            assert!(from_sdk(Some(original.clone()), vec![block.clone()], 3).is_err());
            assert!(from_sdk(None, vec![block.clone(), block], 3).is_err());
        }
    }

    #[test]
    fn digest_checks_the_layout_and_preserves_real_alpha() {
        let mut frame = RgbaFrame::from_bgra([1, 2, 3, 4].repeat(8), 4, 2).unwrap();
        let hash = |f: &RgbaFrame| LiveFrame::new(Arc::new(f.clone())).unwrap().hash;
        let original = hash(&frame);
        frame.pixels[3] ^= 1;
        assert_ne!(hash(&frame), original);
        frame.pixels[3] ^= 1;
        std::mem::swap(&mut frame.width, &mut frame.height);
        assert_ne!(hash(&frame), original);
        frame.pixels.pop();
        assert!(frame.encode_pixels(ScreenshotEncoding::Png).is_err());
        assert!(frame
            .encode_pixels(ScreenshotEncoding::Jpeg { quality: 85 })
            .is_err());
        assert!(LiveFrame::new(Arc::new(frame)).is_err());
    }

    #[test]
    fn corrupt_ambiguous_or_oversized_wire_data_cannot_mint_an_anchor() {
        for data in ["!".into(), "eA==".into(), "A".repeat(MAX_FRAME_BYTES + 1)] {
            let block = ImageContent {
                mime_type: "image/png".into(),
                data_base64: data,
            };
            assert!(from_sdk(None, vec![block], 1024).is_err());
        }
        assert!(from_sdk(None, vec![], 1024).is_err());
    }
}
