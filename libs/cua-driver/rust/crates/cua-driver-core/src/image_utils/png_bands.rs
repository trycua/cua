// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! PNG encoding of one frame on several threads, with the bytes of the
//! single-threaded codec.
//!
//! The fast codec writes one Huffman block with a constant code table and
//! never looks back past the start of a row. A Paeth-filtered row depends only
//! on the source pixels. So a band of rows compresses to the same bits wherever
//! it starts, and the bands join by shifting them into place: no extra blocks,
//! no flush markers, no loss of compression.

use super::{on_threads, workers_for, PixelFormat};
use anyhow::Result;
use fdeflate::{Compressor, StoredOnlyCompressor};

/// Bits ahead of the first row: the zlib header, the block header and its table.
const HEADER_BITS: usize = 53 * 8 + 5;
/// The end-of-block code as the stream stores it. Its last bit is set, so the
/// zero padding after it can be told apart from the data.
const END_OF_BLOCK: u64 = 0x8FF;
const END_OF_BLOCK_BITS: usize = 12;
/// The Adler-32 of the uncompressed rows.
const TRAILER_BYTES: usize = 4;
/// PNG limits a chunk to 2^31 - 1 bytes.
const MAX_CHUNK_BYTES: usize = i32::MAX as usize;

/// Encode a frame of validated size if it is large enough to share out.
/// `None` leaves it to the plain codec.
pub(super) fn encode_large(
    pixels: &[u8],
    format: PixelFormat,
    size: (u32, u32),
) -> Result<Option<Vec<u8>>> {
    // Debug builds optimize the codec crates but not this one, so there the
    // plain codec is faster (see the workspace `Cargo.toml`).
    let workers = workers_for(pixels.len() / 4);
    if cfg!(debug_assertions) || workers == 1 {
        return Ok(None);
    }
    encode(pixels, format, size, workers)
}

/// `None` when the frame would be smaller stored, or when the codec's bit
/// layout is not the one above.
fn encode(
    pixels: &[u8],
    format: PixelFormat,
    (width, height): (u32, u32),
    workers: usize,
) -> Result<Option<Vec<u8>>> {
    let empty = Compressor::new(Vec::new())?.finish()?;
    if data_bits(&empty) != Some(HEADER_BITS) {
        return Ok(None);
    }
    let rows = height as usize;
    let stride = width as usize * 4;
    let band_rows = rows.div_ceil(workers * 4);
    let mut bands: Vec<_> = (0..rows)
        .step_by(band_rows)
        .map(|first| (first..(first + band_rows).min(rows), Ok(Vec::new())))
        .collect();
    on_threads(workers, "cua-png", bands.iter_mut(), |(rows, band)| {
        *band = compress(pixels, format, stride, rows.clone());
    });

    let mut streams = Vec::with_capacity(bands.len());
    for (rows, band) in bands {
        streams.push((band?, rows.len() * (stride + 1)));
    }
    let Some(zlib) = join(&streams) else {
        return Ok(None);
    };
    if zlib.len() > StoredOnlyCompressor::<()>::compressed_size((stride + 1) * rows) {
        return Ok(None);
    }

    let mut out = Vec::with_capacity(zlib.len() + 64);
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    for chunk in zlib.chunks(MAX_CHUNK_BYTES) {
        writer.write_chunk(png::chunk::IDAT, chunk)?;
    }
    drop(writer); // Writes the end chunk.
    Ok(Some(out))
}

/// A complete zlib stream of these rows, filtered against the row above them.
fn compress(
    pixels: &[u8],
    format: PixelFormat,
    stride: usize,
    rows: std::ops::Range<usize>,
) -> std::io::Result<Vec<u8>> {
    let copy_row = |row: usize, out: &mut [u8]| {
        copy_rgba(&pixels[row * stride..][..stride], format, out);
    };
    let mut stream = Compressor::new(Vec::with_capacity(rows.len() * stride / 2))?;
    let mut above = vec![0; stride];
    if let Some(row) = rows.start.checked_sub(1) {
        copy_row(row, &mut above);
    }
    let mut current = vec![0; stride];
    let mut filtered = vec![png::Filter::Paeth as u8; stride + 1];
    for row in rows {
        copy_row(row, &mut current);
        filter_row(&current, &above, &mut filtered[1..]);
        stream.write_data(&filtered)?;
        std::mem::swap(&mut current, &mut above);
    }
    stream.finish()
}

fn copy_rgba(src: &[u8], format: PixelFormat, out: &mut [u8]) {
    if format == PixelFormat::Rgba8 {
        out.copy_from_slice(src);
        return;
    }
    let pixels = src.as_chunks::<4>().0;
    for (out, &pixel) in out.as_chunks_mut::<4>().0.iter_mut().zip(pixels) {
        *out = format.rgba(pixel);
    }
}

fn filter_row(current: &[u8], above: &[u8], out: &mut [u8]) {
    let (first, rest) = out.split_at_mut(4);
    for ((out, &x), &up) in first.iter_mut().zip(current).zip(above) {
        *out = x.wrapping_sub(paeth(0, up, 0));
    }
    let left = current.iter().zip(&above[4..]).zip(above);
    for ((out, &x), ((&left, &up), &corner)) in rest.iter_mut().zip(&current[4..]).zip(left) {
        *out = x.wrapping_sub(paeth(left, up, corner));
    }
}

/// The PNG Paeth predictor in byte arithmetic, which vectorizes well. The
/// distance to `corner` matters only when it lies between the other two; past
/// either of them it is never the smallest.
#[inline(always)]
fn paeth(left: u8, up: u8, corner: u8) -> u8 {
    let to_left = up.abs_diff(corner);
    let to_up = left.abs_diff(corner);
    let to_corner = if (left < corner) == (corner < up) {
        to_left.abs_diff(to_up)
    } else {
        u8::MAX
    };
    let nearest = if to_up <= to_corner { up } else { corner };
    if to_left <= to_up.min(to_corner) {
        left
    } else {
        nearest
    }
}

/// Where the data of a finished stream ends, in bits from its start, or `None`
/// when it does not end in [`END_OF_BLOCK`].
fn data_bits(stream: &[u8]) -> Option<usize> {
    let end = stream.len().checked_sub(TRAILER_BYTES)?;
    let tail = u64::from_be_bytes(*stream[..end].last_chunk()?).swap_bytes();
    let padding = tail.leading_zeros() as usize;
    if padding >= 8 || (tail << padding) >> (64 - END_OF_BLOCK_BITS) != END_OF_BLOCK {
        return None;
    }
    (end * 8).checked_sub(padding + END_OF_BLOCK_BITS)
}

/// Join streams of consecutive data, each given with its uncompressed length,
/// into the stream of all of it.
fn join(streams: &[(Vec<u8>, usize)]) -> Option<Vec<u8>> {
    let total = streams.iter().map(|(stream, _)| stream.len()).sum();
    let mut out = BitWriter {
        bytes: Vec::with_capacity(total),
        pending: 0,
        count: 0,
    };
    let mut checksum = 1;
    let mut from = 0;
    for (stream, len) in streams {
        out.append(stream, from, data_bits(stream)?);
        from = HEADER_BITS;
        let part = u32::from_be_bytes(*stream.last_chunk()?);
        checksum = adler32_combine(checksum, part, *len);
    }
    out.push(END_OF_BLOCK, END_OF_BLOCK_BITS);
    if out.count > 0 {
        out.bytes.push(out.pending);
    }
    out.bytes.extend_from_slice(&checksum.to_be_bytes());
    Some(out.bytes)
}

/// Least significant bit first, as deflate packs its codes.
struct BitWriter {
    bytes: Vec<u8>,
    /// The `count` (under 8) bits that do not fill a byte yet.
    pending: u8,
    count: usize,
}

impl BitWriter {
    /// Add the low `count` bits of `bits`, at most 32. The rest are zero.
    fn push(&mut self, bits: u64, count: usize) {
        let bits = u64::from(self.pending) | (bits << self.count);
        let count = self.count + count;
        let whole = count / 8;
        self.bytes.extend_from_slice(&bits.to_le_bytes()[..whole]);
        self.pending = (bits >> (whole * 8)) as u8;
        self.count = count % 8;
    }

    /// Add bits `from..to` of `stream`.
    fn append(&mut self, stream: &[u8], from: usize, to: usize) {
        let mut at = from;
        while at < to && !at.is_multiple_of(8) {
            self.push(u64::from(stream[at / 8] >> (at % 8) & 1), 1);
            at += 1;
        }
        let whole = &stream[at / 8..(to / 8).max(at / 8)];
        // This is all of the frame's data, so move it a word at a time.
        let (words, bytes) = whole.as_chunks::<8>();
        let start = self.bytes.len();
        self.bytes.resize(start + words.len() * 8, 0);
        let mut carry = u64::from(self.pending);
        for (out, word) in self.bytes[start..]
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(words)
        {
            let word = u64::from_le_bytes(*word);
            *out = (carry | word << self.count).to_le_bytes();
            // Two shifts, as the count can be zero.
            carry = word >> 1 >> (63 - self.count);
        }
        self.pending = carry as u8;
        for &byte in bytes {
            self.push(byte.into(), 8);
        }
        at += whole.len() * 8;
        if at < to {
            let left = to - at;
            self.push(u64::from(stream[at / 8]) & ((1 << left) - 1), left);
        }
    }
}

/// The Adler-32 of two consecutive pieces of data from the one of each and the
/// length of the second.
fn adler32_combine(first: u32, second: u32, second_len: usize) -> u32 {
    const BASE: u64 = 65_521;
    let split = |sum: u32| (u64::from(sum & 0xFFFF), u64::from(sum >> 16));
    let ((a1, b1), (a2, b2)) = (split(first), split(second));
    let before = a1 + BASE - 1;
    let a = (before + a2) % BASE;
    let b = (b1 + b2 + second_len as u64 % BASE * (before % BASE)) % BASE;
    (b << 16 | a) as u32
}

#[cfg(test)]
mod tests {
    use super::super::{RgbaFrame, ScreenshotEncoding};
    use super::*;
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    use image::{ColorType, ImageEncoder};

    fn plain_codec(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Paeth)
            .write_image(rgba, width, height, ColorType::Rgba8.into())
            .unwrap();
        out
    }

    fn encode_on(frame: &RgbaFrame, workers: usize) -> Option<Vec<u8>> {
        let size = (frame.width, frame.height);
        encode(&frame.pixels, frame.format, size, workers).unwrap()
    }

    fn frame(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 4]) -> RgbaFrame {
        let pixels = (0..height).flat_map(|y| (0..width).map(move |x| (x, y)));
        RgbaFrame {
            width,
            height,
            format: PixelFormat::Rgba8,
            pixels: pixels.flat_map(|(x, y)| pixel(x, y)).collect(),
        }
    }

    fn noise(x: u32, y: u32) -> u32 {
        let mut v = (x.wrapping_mul(0x9E37_79B9) ^ y.wrapping_mul(0x85EB_CA6B)) | 1;
        for _ in 0..2 {
            v ^= v << 13;
            v ^= v >> 17;
            v ^= v << 5;
        }
        v
    }

    /// Flat panels, text-like edges, a gradient and a photo-like area.
    fn desktop(x: u32, y: u32) -> [u8; 4] {
        match (x / 40 % 4, y / 16 % 3) {
            (0, _) => [245, 245, 247, 255],
            (1, 0) if noise(x / 2, y).is_multiple_of(3) => [30, 30, 32, 255],
            (2, _) => [(x * 3) as u8, (y * 2) as u8, (x + y) as u8, (x * y) as u8],
            (3, 1) => {
                let grain = noise(x, y) as u8 % 24;
                [90 + grain, 120 + grain, 60 + grain, 255]
            }
            _ => [255; 4],
        }
    }

    #[test]
    fn bands_give_the_bytes_of_the_plain_codec() {
        for (width, height) in [(1, 1), (1, 97), (97, 1), (3, 2), (161, 67), (320, 200)] {
            let kinds = [
                frame(width, height, desktop),
                frame(width, height, |_, _| [0; 4]),
                frame(width, height, |x, y| [x as u8, y as u8, 7, 255]),
            ];
            for (kind, frame) in kinds.iter().enumerate() {
                let plain = plain_codec(&frame.pixels, width, height);
                for workers in [1, 2, 3, 4, 7] {
                    let bands = encode_on(frame, workers);
                    // A few pixels are smaller stored than behind the table.
                    if width * height < 100 && bands.is_none() {
                        continue;
                    }
                    assert!(
                        bands.as_ref() == Some(&plain),
                        "kind {kind}, {width}x{height} on {workers} threads"
                    );
                }
            }
        }
    }

    #[test]
    fn native_formats_give_the_png_of_their_canonical_pixels() {
        for format in [PixelFormat::Rgbx8, PixelFormat::Bgra8, PixelFormat::Bgrx8] {
            let mut native = frame(123, 77, desktop);
            native.format = format;
            let canonical = native.clone().into_rgba_bytes();
            let plain = plain_codec(&canonical, 123, 77);
            assert!(encode_on(&native, 3) == Some(plain), "{format:?}");
        }
    }

    #[test]
    fn a_frame_that_is_smaller_stored_is_left_to_the_plain_codec() {
        let frame = frame(200, 120, |x, y| noise(x, y).to_le_bytes());
        assert_eq!(encode_on(&frame, 4), None);
    }

    /// Through the public entry points, with enough pixels to use threads.
    #[test]
    fn a_large_frame_keeps_its_png_and_its_pixels() {
        let rgba = frame(1100, 700, desktop);
        let png = rgba.encode_pixels(ScreenshotEncoding::Png).unwrap().bytes;
        assert!(png == plain_codec(&rgba.pixels, 1100, 700));
        let mut bgra = rgba.clone();
        for pixel in bgra.pixels.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        bgra.format = PixelFormat::Bgra8;
        let png = bgra.encode_pixels(ScreenshotEncoding::Png).unwrap().bytes;
        assert!(RgbaFrame::from_png(&png).unwrap() == rgba);

        // Noise takes the stored form through every path.
        let noisy = frame(1100, 700, |x, y| noise(x, y).to_le_bytes());
        let png = noisy.into_png().unwrap();
        let noisy = frame(1100, 700, |x, y| noise(x, y).to_le_bytes());
        assert!(png == plain_codec(&noisy.pixels, 1100, 700));
    }

    /// Every bit offset at which one band can meet the next.
    #[test]
    fn streams_join_at_every_bit_offset() {
        let data: Vec<u8> = (0..400).map(|i| noise(i, 1) as u8 % 30).collect();
        let compress = |parts: &[&[u8]]| {
            let mut stream = Compressor::new(Vec::new()).unwrap();
            for part in parts {
                stream.write_data(part).unwrap();
            }
            stream.finish().unwrap()
        };
        let mut offsets = std::collections::HashSet::new();
        for cut in 0..data.len() {
            let (first, second) = data.split_at(cut);
            let parts = [first, second].map(|part| (compress(&[part]), part.len()));
            offsets.insert(data_bits(&parts[0].0).unwrap() % 8);
            assert_eq!(join(&parts).unwrap(), compress(&[first, second]), "{cut}");
        }
        assert_eq!(offsets.len(), 8);
    }

    #[test]
    fn checksums_combine_for_lengths_past_the_modulus() {
        let adler = |data: &[u8]| {
            let mut stream = Compressor::new(Vec::new()).unwrap();
            stream.write_data(data).unwrap();
            u32::from_be_bytes(*stream.finish().unwrap().last_chunk().unwrap())
        };
        let data = vec![0xFF; 200_000];
        for cut in [0, 1, 65_520, 65_521, 65_522, 131_042, 200_000] {
            let (first, second) = data.split_at(cut);
            let joined = adler32_combine(adler(first), adler(second), second.len());
            assert_eq!(joined, adler(&data), "{cut}");
        }
    }

    #[test]
    fn the_byte_predictor_is_the_one_in_the_png_specification() {
        for left in 0..=255u8 {
            for up in 0..=255u8 {
                for corner in 0..=255u8 {
                    let [a, b, c] = [left, up, corner].map(i16::from);
                    let p = a + b - c;
                    let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
                    let expected = if pa <= pb && pa <= pc {
                        left
                    } else if pb <= pc {
                        up
                    } else {
                        corner
                    };
                    if paeth(left, up, corner) != expected {
                        panic!("paeth({left}, {up}, {corner})");
                    }
                }
            }
        }
    }
}
