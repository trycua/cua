// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One producer per connection. Readers never take a lease or acknowledge a
//! frame. A slow reader loses a frame, not the next control message.
//!
//! All shared accesses, including payload words, are atomic. A generation
//! check around memcpy would still be a data race. No reference to a
//! changing byte or writable mapping escapes this module.

use super::os;
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{fence, AtomicU64, Ordering::*};

// Room for a live replay (four previews, tooltip and view) and 1080p BGRA.
// Fixed in v1 so a peer never gets to size or index a mapping arbitrarily.
pub const SLOTS: usize = 8;
pub const CAPACITY: usize = 8 * 1024 * 1024;
const HEADER: usize = 64;
const STRIDE: usize = HEADER + CAPACITY;
// Darwin reports a page-rounded shm size. Use a multiple of all supported page sizes.
pub(super) const SIZE: usize = (SLOTS * STRIDE).next_multiple_of(64 * 1024);

// Same wire types as cua-media-protocol. Do not link the media service
// or its network protocol into the standalone MIT driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetEpoch(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[repr(u32)]
pub enum PixelFormat {
    Bgra = 0,
    Jpeg = 1,
    Png = 2,
    H264 = 3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Frame {
    #[serde(rename = "s")]
    pub frame_seq: u64,
    #[serde(rename = "i")]
    pub slot: u32,
    #[serde(rename = "o")]
    pub offset: u32,
    #[serde(rename = "n")]
    pub len: u32,
    #[serde(rename = "w")]
    pub width: u32,
    #[serde(rename = "h")]
    pub height: u32,
    #[serde(rename = "f")]
    pub pixel_format: PixelFormat,
    #[serde(rename = "e")]
    pub epoch: TargetEpoch,
}

impl Frame {
    fn slot(sequence: u64) -> u32 {
        ((sequence - 1) % SLOTS as u64) as u32
    }

    fn offset(slot: u32) -> u32 {
        (slot as usize * STRIDE + HEADER) as u32
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.frame_seq != 0
                && self.slot == Self::slot(self.frame_seq)
                && self.offset == Self::offset(self.slot)
                && (1..=CAPACITY).contains(&(self.len as usize))
                && self.width != 0
                && self.height != 0,
            "invalid frame descriptor"
        );
        if self.pixel_format == PixelFormat::Bgra {
            ensure!(
                self.width
                    .checked_mul(self.height)
                    .and_then(|v| v.checked_mul(4))
                    == Some(self.len),
                "invalid BGRA dimensions"
            );
        }
        Ok(())
    }

    fn metadata(&self) -> [u64; 3] {
        [
            self.epoch.0,
            (u64::from(self.width) << 32) | u64::from(self.height),
            ((self.pixel_format as u64) << 32) | u64::from(self.len),
        ]
    }
}

pub struct FrameWriter {
    mapping: os::Mapping,
    pub(super) handle: os::ReadHandle,
    seq: u64,
}

pub struct FrameReader(os::Mapping);

fn slot_words(mapping: &os::Mapping, slot: u32) -> &[AtomicU64] {
    debug_assert!((slot as usize) < SLOTS);
    // SAFETY: both shims map SIZE bytes, starting on a page boundary.
    // All slots, headers and payloads are multiples of 8. Frame::validate
    // or the writer's own modulo bounds the slot. The slice cannot outlive
    // the mapping. Only relaxed word loads are used on read-only pages (see
    // std::sync::atomic, "Atomic accesses to read-only memory").
    unsafe {
        std::slice::from_raw_parts(
            mapping
                .as_ptr()
                .add(slot as usize * STRIDE)
                .cast::<AtomicU64>(),
            STRIDE / 8,
        )
    }
}

impl FrameWriter {
    pub fn new() -> Result<Self> {
        let (mapping, handle) = os::create()?;
        Ok(Self {
            mapping,
            handle,
            seq: 0,
        })
    }

    /// A separate, read-only mapping. Useful for an in-process edge adapter.
    pub fn reader(&self) -> Result<FrameReader> {
        FrameReader::open(&self.handle)
    }

    pub fn publish(
        &mut self,
        bytes: &[u8],
        width: u32,
        height: u32,
        pixel_format: PixelFormat,
        epoch: TargetEpoch,
    ) -> Result<Frame> {
        let frame_seq = self
            .seq
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("frame sequence exhausted"))?;
        let slot = Frame::slot(frame_seq);
        let frame = Frame {
            frame_seq,
            slot,
            offset: Frame::offset(slot),
            len: bytes.len().try_into()?,
            width,
            height,
            pixel_format,
            epoch,
        };
        frame.validate()?;
        let words = slot_words(&self.mapping, slot);
        // Invalidate *before* changing any word. A reader that observes any
        // subsequent store synchronizes through the two fences and must
        // observe this invalidation (or a newer generation) on its recheck.
        words[0].store(0, Relaxed);
        fence(Release);
        for (dst, value) in words[1..].iter().zip(frame.metadata()) {
            dst.store(value, Relaxed);
        }
        let payload = &words[HEADER / 8..];
        let (chunks, tail) = bytes.as_chunks::<8>();
        for (dst, chunk) in payload.iter().zip(chunks) {
            dst.store(u64::from_ne_bytes(*chunk), Relaxed);
        }
        if !tail.is_empty() {
            let mut last = [0; 8];
            last[..tail.len()].copy_from_slice(tail);
            payload[chunks.len()].store(u64::from_ne_bytes(last), Relaxed);
        }
        words[0].store(frame_seq, Release);
        self.seq = frame_seq;
        Ok(frame)
    }
}

impl FrameReader {
    #[cfg(all(windows, test))]
    pub(super) fn open_from_session(handle: &os::ReadHandle, client_session: u32) -> Result<Self> {
        ensure!(
            cfg!(target_pointer_width = "64"),
            "frame ring requires 64-bit loads"
        );
        Ok(Self(os::open_for_client_session(handle, client_session)?))
    }

    pub(super) fn open(handle: &os::ReadHandle) -> Result<Self> {
        // Relaxed loads up to a machine word are defined on read-only
        // mappings on the supported 64-bit desktop architectures.
        ensure!(
            cfg!(target_pointer_width = "64"),
            "frame ring requires 64-bit loads"
        );
        Ok(Self(os::open(handle)?))
    }

    /// Reuse a private buffer. False means the producer won the race or
    /// the descriptor no longer matches. Never wait, spin or return a torn
    /// prefix. A frame is display data and confers no input authority.
    pub fn copy_into(&self, frame: Frame, dst: &mut Vec<u8>) -> Result<bool> {
        if let Err(error) = frame.validate() {
            dst.clear();
            return Err(error);
        }
        let words = slot_words(&self.0, frame.slot);
        if words[0].load(Relaxed) != frame.frame_seq {
            dst.clear();
            return Ok(false);
        }
        fence(Acquire);
        if !words[1..]
            .iter()
            .zip(frame.metadata())
            .all(|(src, value)| src.load(Relaxed) == value)
        {
            dst.clear();
            return Ok(false);
        }
        // Reuse the initialized allocation. Clearing it on the successful
        // path would zero the entire payload before every copy.
        let n = frame.len as usize;
        dst.resize(n.next_multiple_of(8), 0);
        for (chunk, src) in dst
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(&words[HEADER / 8..])
        {
            *chunk = src.load(Relaxed).to_ne_bytes();
        }
        fence(Acquire);
        if words[0].load(Relaxed) != frame.frame_seq {
            dst.clear();
            return Ok(false);
        }
        dst.truncate(n);
        Ok(true)
    }
}
