// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Compatibility for forwarded registry responses. External tools may
//! supply only an encoded MCP block, with no trustworthy dimensions.

use super::{image_field, images};
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use cua_driver_core::ipc::lanes::{Frame, FrameWriter, PixelFormat, TargetEpoch, CAPACITY, SLOTS};
use serde_json::Value;
use zune_jpeg::{zune_core::bytestream::ZCursor, JpegDecoder};

fn publish(
    ring: &mut FrameWriter,
    bytes: &mut Vec<u8>,
    epoch: TargetEpoch,
    mime: &str,
    data: &str,
) -> Result<Frame> {
    ensure!(data.len() <= CAPACITY.div_ceil(3) * 4, "frame too large");
    // Preserve the initialized portion of the scratch buffer between
    // frames. decode_vec would zero it first on every clear/append.
    bytes.resize(base64::decoded_len_estimate(data.len()), 0);
    let len = STANDARD.decode_slice(data, bytes)?;
    bytes.truncate(len);
    let (pixel_format, (width, height)) = match mime {
        "image/png" => (
            PixelFormat::Png,
            cua_driver_core::image_utils::png_dimensions(bytes)?,
        ),
        "image/jpeg" => {
            // image::ImageReader copies the entire JPEG just to read its
            // dimensions. The underlying decoder can read our slice in place.
            let mut decoder = JpegDecoder::new(ZCursor::new(bytes.as_slice()));
            decoder.decode_headers()?;
            let (w, h) = decoder.dimensions().context("missing JPEG dimensions")?;
            (PixelFormat::Jpeg, (w.try_into()?, h.try_into()?))
        }
        _ => bail!("unsupported frame format"),
    };
    ring.publish(bytes, width, height, pixel_format, epoch)
}

pub(super) fn pack(
    ring: &mut FrameWriter,
    bytes: &mut Vec<u8>,
    epoch: TargetEpoch,
    value: &mut Value,
) -> Result<()> {
    for (i, item) in images(value).enumerate() {
        ensure!(i < SLOTS, "too many images in one receipt");
        let (mime, field) = image_field(item).unwrap();
        let frame = publish(
            ring,
            bytes,
            epoch,
            mime,
            item[field].as_str().context("missing image bytes")?,
        )?;
        item[field] = serde_json::to_value(frame)?;
    }
    Ok(())
}
