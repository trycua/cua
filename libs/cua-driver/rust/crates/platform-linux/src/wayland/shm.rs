// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One wl_shm allocation for a frame. Captures read after `ready`, overlays
//! write before attaching and retain the buffer until `release`.

use anyhow::{bail, ensure, Context, Result};
use cua_driver_core::image_utils::RgbaFrame;
use std::fs::File;
use std::os::fd::{AsFd, FromRawFd};
use std::os::unix::fs::FileExt;
use wayland_client::{
    protocol::{
        wl_buffer::WlBuffer,
        wl_shm::{Format, WlShm},
        wl_shm_pool::WlShmPool,
    },
    Dispatch, QueueHandle,
};

const MAX_FRAME_BYTES: u64 = 256 * 1024 * 1024;

/// A captured frame with tightly packed rows (`width * 4` bytes per row),
/// y-flip already applied. `format` is the wire format: pixel byte order in
/// memory is B,G,R,[A|X] for `?rgb8888` and R,G,B,[A|X] for `?bgr8888`.
#[derive(Clone)]
pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub format: Format,
    pub data: Vec<u8>,
}

pub(super) struct Buffer {
    pub object: WlBuffer,
    file: File,
    format: Format,
    width: u32,
    height: u32,
    stride: u32,
}

impl Buffer {
    pub(super) fn create<S>(
        shm: &WlShm,
        qh: &QueueHandle<S>,
        (format, width, height, stride): (Format, u32, u32, u32),
    ) -> Result<Self>
    where
        S: Dispatch<WlShmPool, ()> + Dispatch<WlBuffer, ()> + 'static,
    {
        let len = validated_buffer_len(format, width, height, stride)?;
        // SAFETY: the static C string outlives the call. A successful call
        // creates a fresh descriptor and the File takes sole ownership.
        let fd = unsafe { libc::memfd_create(c"cua-driver-frame".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error()).context("memfd_create failed");
        }
        let file = unsafe { File::from_raw_fd(fd) };
        file.set_len(len)?;
        let pool = shm.create_pool(file.as_fd(), len as i32, qh, ());
        let object = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            format,
            qh,
            (),
        );
        // wl_buffer retains the backing storage independently of wl_shm_pool.
        pool.destroy();
        Ok(Self {
            object,
            file,
            format,
            width,
            height,
            stride,
        })
    }

    pub(super) fn read(self, inverted: bool) -> Result<RawFrame> {
        let mut raw = vec![0; self.stride as usize * self.height as usize];
        self.file.read_exact_at(&mut raw, 0)?;
        Ok(RawFrame {
            width: self.width,
            height: self.height,
            format: self.format,
            data: pack_rows(raw, self.width, self.height, self.stride, inverted)?,
        })
    }

    /// Write a `width` pixel wide block at `(x, y)`. A fresh memfd reads as
    /// zeros, so every pixel outside the block stays transparent.
    pub(super) fn paint_tile(&self, rgba: &mut [u8], x: u32, y: u32, width: u32) -> Result<()> {
        let row = width as usize * 4;
        ensure!(
            self.format == Format::Argb8888
                && row > 0
                && rgba.len().is_multiple_of(row)
                && x + width <= self.width
                && y as usize + rgba.len() / row <= self.height as usize,
            "overlay pixel format or dimensions changed"
        );
        for pixel in rgba.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        let start = u64::from(y) * u64::from(self.stride) + u64::from(x) * 4;
        for (line, at) in rgba
            .chunks_exact(row)
            .zip((start..).step_by(self.stride as usize))
        {
            self.file.write_all_at(line, at)?;
        }
        Ok(())
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.object.destroy();
    }
}

pub(super) fn supported(format: Format) -> bool {
    matches!(
        format,
        Format::Argb8888 | Format::Xrgb8888 | Format::Abgr8888 | Format::Xbgr8888
    )
}

pub(super) fn packed_len(width: u32, height: u32) -> Result<usize> {
    let stride = width.checked_mul(4).context("capture row overflow")?;
    Ok(validated_buffer_len(Format::Argb8888, width, height, stride)? as usize)
}

fn validated_buffer_len(format: Format, width: u32, height: u32, stride: u32) -> Result<u64> {
    ensure!(
        supported(format),
        "unsupported wl_shm capture format {format:?}"
    );
    let row_bytes = width.checked_mul(4).context("capture row overflow")?;
    let len = u64::from(stride) * u64::from(height);
    if width == 0
        || height == 0
        || stride < row_bytes
        || stride > i32::MAX as u32
        || width > i32::MAX as u32
        || height > i32::MAX as u32
        || len > MAX_FRAME_BYTES
    {
        bail!("invalid or oversized wl_shm buffer parameters");
    }
    Ok(len)
}

pub(super) fn pack_rows(
    mut raw: Vec<u8>,
    width: u32,
    height: u32,
    stride: u32,
    y_invert: bool,
) -> Result<Vec<u8>> {
    let len = validated_buffer_len(Format::Argb8888, width, height, stride)?;
    ensure!(raw.len() as u64 == len, "toplevel buffer length mismatch");
    let row = width as usize * 4;
    let stride = stride as usize;
    let height = height as usize;
    if stride != row {
        for y in 1..height {
            raw.copy_within(y * stride..y * stride + row, y * row);
        }
        raw.truncate(height * row);
    }
    if y_invert {
        for y in 0..height / 2 {
            let (top, bottom) = raw.split_at_mut((height - 1 - y) * row);
            top[y * row..][..row].swap_with_slice(&mut bottom[..row]);
        }
    }
    Ok(raw)
}

impl RawFrame {
    pub(super) fn into_rgba(self) -> Result<RgbaFrame> {
        let Self {
            format,
            width,
            height,
            mut data,
        } = self;
        let stride = width.checked_mul(4).context("capture row overflow")?;
        ensure!(
            data.len() as u64 == validated_buffer_len(format, width, height, stride)?,
            "packed frame length mismatch"
        );
        let bgr = matches!(format, Format::Argb8888 | Format::Xrgb8888);
        let opaque = matches!(format, Format::Xrgb8888 | Format::Xbgr8888);
        if bgr || opaque {
            for px in data.chunks_exact_mut(4) {
                if bgr {
                    px.swap(0, 2)
                }
                if opaque {
                    px[3] = 255
                }
            }
        }
        Ok(RgbaFrame {
            width,
            height,
            rgba: data,
        })
    }
}

pub fn frame_to_rgba8(frame: &RawFrame) -> Result<Vec<u8>> {
    Ok(frame.clone().into_rgba()?.rgba)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_rows_drops_stride_padding() {
        // 2x2 frame, stride 12 (4 bytes padding per row).
        let raw: Vec<u8> = vec![
            1, 1, 1, 1, 2, 2, 2, 2, 99, 99, 99, 99, // row 0 + pad
            3, 3, 3, 3, 4, 4, 4, 4, 99, 99, 99, 99, // row 1 + pad
        ];
        let packed = pack_rows(raw.to_vec(), 2, 2, 12, false).unwrap();
        assert_eq!(packed, vec![1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4]);
    }

    #[test]
    fn pack_rows_unflips_y_invert() {
        let raw: Vec<u8> = vec![
            1, 1, 1, 1, // row 0
            2, 2, 2, 2, // row 1
        ];
        let packed = pack_rows(raw.to_vec(), 1, 2, 4, true).unwrap();
        assert_eq!(packed, vec![2, 2, 2, 2, 1, 1, 1, 1]);
    }

    #[test]
    fn frame_to_rgba8_swaps_bgr_and_forces_alpha() {
        let frame = RawFrame {
            width: 1,
            height: 1,
            format: Format::Xrgb8888,
            data: vec![0x10, 0x20, 0x30, 0x00], // B,G,R,X
        };
        assert_eq!(
            frame_to_rgba8(&frame).unwrap(),
            vec![0x30, 0x20, 0x10, 0xFF]
        );

        let frame = RawFrame {
            width: 1,
            height: 1,
            format: Format::Abgr8888,
            data: vec![0x10, 0x20, 0x30, 0x77], // already R,G,B,A
        };
        assert_eq!(
            frame_to_rgba8(&frame).unwrap(),
            vec![0x10, 0x20, 0x30, 0x77]
        );
    }

    #[test]
    fn invalid_buffer_sizes_and_formats_refuse_before_allocation() {
        assert!(validated_buffer_len(Format::Argb8888, 800, 600, 16).is_err());
        assert!(validated_buffer_len(Format::Argb8888, u32::MAX, 1, u32::MAX).is_err());
        assert!(validated_buffer_len(Format::Argb8888, 8192, 8193, 32768).is_err());
        assert!(validated_buffer_len(Format::Rgb565, 800, 600, 1600).is_err());
        assert!(pack_rows(vec![0; 4], 2, 1, 8, false).is_err());
    }
}
