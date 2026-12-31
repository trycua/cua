// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! JPEG encoding of one frame on several threads, with the bytes of the
//! single-threaded codec.
//!
//! The codec writes 8x8 blocks in raster order with constant Huffman tables. A
//! block depends on what came before it only through its first coefficient,
//! stored as the difference from the block before. So a band of rows, encoded
//! as an image of its own, differs from its part of the whole only in the three
//! differences of its first tile. The bands join by rewriting those and
//! shifting the rest into place, without restart markers or other extra bytes.

use super::super::{on_threads, workers_for, RgbaFrame};
use super::JpegView;
use anyhow::Result;
use image::codecs::jpeg::JpegEncoder;

/// Rows and columns of a tile: one block of each colour component.
const TILE: u32 = 8;
/// The byte that opens a marker. The scan writes it as itself and a zero.
const MARKER: u8 = 0xFF;
const START_OF_IMAGE: [u8; 2] = [MARKER, 0xD8];
const FRAME_HEADER: u8 = 0xC0;
const HUFFMAN_TABLE: u8 = 0xC4;
const SCAN_HEADER: u8 = 0xDA;
const RESTART_INTERVAL: u8 = 0xDD;
/// The most bits a first coefficient takes in an image of 8-bit samples.
const MAX_FIRST_BITS: u8 = 11;
const END_OF_IMAGE: [u8; 2] = [MARKER, 0xD9];

/// Encode a frame of validated size if it is large enough to share out.
/// `None` leaves it to the plain codec.
pub(super) fn encode_large(frame: &RgbaFrame, quality: u8) -> Result<Option<Vec<u8>>> {
    match workers_for(frame.pixels.len() / 4) {
        1 => Ok(None),
        workers => encode(frame, quality, workers),
    }
}

/// `None` when the frame is too large for a JPEG, so that the plain codec
/// refuses it, or when the codec's output is not laid out as described above.
fn encode(frame: &RgbaFrame, quality: u8, workers: usize) -> Result<Option<Vec<u8>>> {
    let (width, height) = (frame.width, frame.height);
    let (Ok(_), Ok(jpeg_height)) = (u16::try_from(width), u16::try_from(height)) else {
        return Ok(None);
    };
    if width == 0 || height == 0 {
        return Ok(None);
    }
    let band_rows = height.div_ceil(TILE).div_ceil(workers as u32 * 4) * TILE;
    let mut bands: Vec<_> = (0..height)
        .step_by(band_rows as usize)
        .map(|y| (JpegView::rows(frame, y, band_rows), Ok(None)))
        .collect();
    on_threads(workers, "cua-jpeg", bands.iter_mut(), |(view, band)| {
        *band = Band::encode(view, quality);
    });

    let mut encoded = Vec::with_capacity(bands.len());
    for (_, band) in bands {
        let Some(band) = band? else {
            return Ok(None);
        };
        encoded.push(band);
    }
    Ok(join(encoded, jpeg_height))
}

pub(super) fn plain_codec(view: &JpegView, quality: u8) -> Result<Vec<u8>> {
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, quality).encode_image(view)?;
    Ok(jpeg)
}

/// Rows of the frame, encoded as an image of their own.
struct Band {
    /// Everything ahead of the scan.
    head: Vec<u8>,
    layout: Layout,
    /// The scan without its stuffed zeros.
    scan: Vec<u8>,
    /// Where the scan's data ends, in bits. Padding follows.
    end: usize,
    first: Tile,
    /// The last tile, encoded on its own.
    last: Tile,
}

impl Band {
    fn encode(view: &JpegView, quality: u8) -> Result<Option<Self>> {
        let jpeg = plain_codec(view, quality)?;
        let last = plain_codec(&view.last_tile(), quality)?;
        Ok(Self::parse(jpeg, &last))
    }

    fn parse(mut jpeg: Vec<u8>, last: &[u8]) -> Option<Self> {
        let layout = Layout::parse(&jpeg)?;
        let scan = unstuff(&jpeg, &layout)?;
        jpeg.truncate(layout.scan_at);
        let first = layout.tile(&scan)?;

        // The lone tile stands for the band's last one only if it was encoded
        // with the same tables. Its size differs.
        let last_layout = Layout::parse(last)?;
        let size = layout.height_at..layout.height_at + 4;
        if !equal_outside(size, &jpeg, last.get(..last_layout.scan_at)?) {
            return None;
        }
        let last_scan = unstuff(last, &last_layout)?;
        let last = last_layout.tile(&last_scan)?;
        // Scans are padded with ones. No Huffman code is all ones, so what
        // follows the last first-coefficient has a zero in it, and the ones
        // after that zero which are data are as many here as in the lone tile.
        let last_padding = (last_scan.len() * 8).checked_sub(last.end)?;
        let ones = trailing_ones(&last_scan).checked_sub(last_padding)?;
        let padding = trailing_ones(&scan).checked_sub(ones)?;
        if padding >= 8 || last_padding >= 8 {
            return None;
        }
        Some(Self {
            end: scan.len() * 8 - padding,
            head: jpeg,
            layout,
            scan,
            first,
            last,
        })
    }
}

/// Whether two headers are the same but for the bytes in `skip`.
fn equal_outside(skip: std::ops::Range<usize>, a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a[..skip.start] == b[..skip.start] && a[skip.end..] == b[skip.end..]
}

/// Join bands of consecutive rows into the image of all of them. `None` when
/// they were not all encoded with the tables of the first.
fn join(bands: Vec<Band>, height: u16) -> Option<Vec<u8>> {
    let first = bands.first()?;
    let height_at = first.layout.height_at..first.layout.height_at + 2;
    let same_head = |band: &Band| equal_outside(height_at.clone(), &band.head, &first.head);
    if !bands.iter().all(same_head) {
        return None;
    }
    let total: usize = bands.iter().map(|band| band.scan.len()).sum();
    let mut out = BitWriter {
        // Leaves room for the stuffed zeros.
        bytes: Vec::with_capacity(first.head.len() + total + total / 64),
        pending: 0,
        count: 0,
    };
    out.bytes.extend_from_slice(&first.head);
    out.bytes[height_at].copy_from_slice(&height.to_be_bytes());

    let mut before = [0; 3];
    for band in &bands {
        let blocks = &band.first.blocks;
        for (i, block) in blocks.iter().enumerate() {
            let difference = block.value - before[i];
            let size = 32 - difference.unsigned_abs().leading_zeros();
            let (code, len) = band.layout.components[i].0.code(size as u8)?;
            out.push(code.into(), len);
            let bits = if difference < 0 {
                difference - 1
            } else {
                difference
            };
            out.push(u64::from(bits as u32) & ((1 << size) - 1), size as usize);
            let end = blocks.get(i + 1).map_or(band.end, |next| next.from);
            out.append(&band.scan, block.to, end);
        }
        before = band.last.blocks.each_ref().map(|block| block.value);
    }
    out.push(0x7F, 7);
    out.bytes.extend_from_slice(&END_OF_IMAGE);
    Some(out.bytes)
}

/// The first coefficient of a block.
struct First {
    /// Its difference from the block before, or its value in a first tile.
    value: i32,
    /// The bits that hold it.
    from: usize,
    to: usize,
}

struct Tile {
    blocks: [First; 3],
    end: usize,
}

/// What reading a scan takes from the segments ahead of it.
struct Layout {
    /// Where the frame header has the image's height.
    height_at: usize,
    scan_at: usize,
    /// The tables of each component: first coefficients, then the others.
    components: [(Huffman, Huffman); 3],
}

impl Layout {
    /// `None` for anything but one sequential scan of 8-bit samples at full
    /// resolution, without restart markers.
    fn parse(jpeg: &[u8]) -> Option<Self> {
        let mut tables: [[Option<Huffman>; 2]; 2] = Default::default();
        let mut height_at = None;
        if !jpeg.starts_with(&START_OF_IMAGE) {
            return None;
        }
        let mut at = START_OF_IMAGE.len();
        loop {
            let &[MARKER, marker, high, low] = jpeg.get(at..)?.first_chunk()? else {
                return None;
            };
            let len = usize::from(u16::from_be_bytes([high, low]));
            let body = jpeg.get(at + 4..at + 2 + len)?;
            match marker {
                FRAME_HEADER => {
                    // 8-bit samples, and one block of each component in a tile.
                    let &[8, _, _, _, _, 3, _, 0x11, _, _, 0x11, _, _, 0x11, _] = body else {
                        return None;
                    };
                    height_at = Some(at + 5); // After the sample depth.
                }
                RESTART_INTERVAL => return None,
                HUFFMAN_TABLE => {
                    let (&id, table) = body.split_first()?;
                    let table = Huffman::parse(table)?;
                    *tables
                        .get_mut(usize::from(id >> 4))?
                        .get_mut(usize::from(id & 0xF))? = Some(table);
                }
                SCAN_HEADER => {
                    let &[3, _, y, _, cb, _, cr, 0, 63, 0] = body else {
                        return None;
                    };
                    let table = |class: usize, id: u8| tables[class].get(usize::from(id))?.clone();
                    let pair = |ids: u8| Some((table(0, ids >> 4)?, table(1, ids & 0xF)?));
                    return Some(Self {
                        height_at: height_at?,
                        scan_at: at + 2 + len,
                        components: [pair(y)?, pair(cb)?, pair(cr)?],
                    });
                }
                _ => {}
            }
            at += 2 + len;
        }
    }

    /// Read the tile that `scan` starts with.
    fn tile(&self, scan: &[u8]) -> Option<Tile> {
        let mut bits = BitReader { bytes: scan, at: 0 };
        let [y, cb, cr] = &self.components;
        let blocks = [bits.block(y)?, bits.block(cb)?, bits.block(cr)?];
        Some(Tile {
            blocks,
            end: bits.at,
        })
    }
}

/// A table as a JPEG stores it: how many codes there are of each length, and
/// the symbols they stand for. Codes of one length are consecutive.
#[derive(Clone)]
struct Huffman {
    counts: [u8; 16],
    symbols: Vec<u8>,
}

impl Huffman {
    fn parse(table: &[u8]) -> Option<Self> {
        let (counts, symbols) = table.split_first_chunk()?;
        let total: usize = counts.iter().copied().map(usize::from).sum();
        (total == symbols.len()).then(|| Self {
            counts: *counts,
            symbols: symbols.to_vec(),
        })
    }

    /// For each code length: the length, its first code, and the symbols.
    fn lengths(&self) -> impl Iterator<Item = (usize, u32, &[u8])> {
        let mut code = 0;
        let mut rest = &self.symbols[..];
        self.counts.iter().enumerate().map(move |(i, &count)| {
            let (symbols, after) = rest.split_at(count.into());
            let first = code;
            rest = after;
            code = (code + u32::from(count)) << 1;
            (i + 1, first, symbols)
        })
    }

    /// The code of a symbol, and its length.
    fn code(&self, symbol: u8) -> Option<(u32, usize)> {
        self.lengths().find_map(|(len, first, symbols)| {
            let index = symbols.iter().position(|&s| s == symbol)?;
            Some((first + index as u32, len))
        })
    }
}

/// Reads a scan, most significant bit first.
struct BitReader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl BitReader<'_> {
    fn bits(&mut self, count: usize) -> Option<u32> {
        let mut value = 0;
        for _ in 0..count {
            let byte = self.bytes.get(self.at / 8)?;
            value = value << 1 | u32::from(byte >> (7 - self.at % 8) & 1);
            self.at += 1;
        }
        Some(value)
    }

    fn symbol(&mut self, table: &Huffman) -> Option<u8> {
        let mut code = 0;
        for (_, first, symbols) in table.lengths() {
            code = code << 1 | self.bits(1)?;
            if let Some(&symbol) = symbols.get(code.checked_sub(first)? as usize) {
                return Some(symbol);
            }
        }
        None
    }

    /// Read past one block, noting its first coefficient.
    fn block(&mut self, (firsts, others): &(Huffman, Huffman)) -> Option<First> {
        let from = self.at;
        let size = self.symbol(firsts)?;
        if size > MAX_FIRST_BITS {
            return None;
        }
        let bits = self.bits(size.into())? as i32;
        // A value whose top bit is clear is negative, less one.
        let negative = size > 0 && bits >> (size - 1) == 0;
        let value = if negative {
            bits + 1 - (1 << size)
        } else {
            bits
        };
        let to = self.at;
        let mut coefficients = 1;
        while coefficients < 64 {
            let symbol = self.symbol(others)?;
            let (zeros, size) = (symbol >> 4, symbol & 0xF);
            if (zeros, size) == (0, 0) {
                break; // The rest are zero.
            }
            self.bits(size.into())?;
            coefficients += zeros + 1;
        }
        Some(First { value, from, to })
    }
}

/// The scan of an image, without the zero after each marker byte.
fn unstuff(jpeg: &[u8], layout: &Layout) -> Option<Vec<u8>> {
    let scan = jpeg.get(layout.scan_at..)?.strip_suffix(&END_OF_IMAGE)?;
    let mut parts = scan.split_inclusive(|&byte| byte == MARKER);
    let mut out = Vec::with_capacity(scan.len());
    out.extend_from_slice(parts.next()?);
    for part in parts {
        out.extend_from_slice(part.strip_prefix(&[0])?);
    }
    Some(out)
}

fn trailing_ones(bytes: &[u8]) -> usize {
    let whole = bytes.iter().rev().take_while(|&&byte| byte == 0xFF).count();
    let partial = bytes[..bytes.len() - whole].last();
    whole * 8 + partial.map_or(0, |byte| byte.trailing_ones() as usize)
}

/// Writes a scan, most significant bit first, with its stuffed zeros.
struct BitWriter {
    bytes: Vec<u8>,
    /// The `count` (under 8) bits that do not fill a byte yet.
    pending: u64,
    count: usize,
}

impl BitWriter {
    /// Add the low `count` bits of `bits`, at most 32. The rest are zero.
    fn push(&mut self, bits: u64, count: usize) {
        self.pending = self.pending << count | bits;
        self.count += count;
        while self.count >= 8 {
            self.count -= 8;
            self.byte((self.pending >> self.count) as u8);
        }
        self.pending &= (1 << self.count) - 1;
    }

    fn byte(&mut self, byte: u8) {
        self.bytes.push(byte);
        if byte == MARKER {
            self.bytes.push(0);
        }
    }

    /// Add bits `from..to` of `scan`.
    fn append(&mut self, scan: &[u8], from: usize, to: usize) {
        let mut at = from;
        while at < to && !at.is_multiple_of(8) {
            self.push(u64::from(scan[at / 8] >> (7 - at % 8) & 1), 1);
            at += 1;
        }
        let whole = &scan[at / 8..(to / 8).max(at / 8)];
        // This is all of the image's data, so move it a word at a time.
        let (words, bytes) = whole.as_chunks::<8>();
        for word in words {
            let word = u64::from_be_bytes(*word);
            // Two shifts, as the count can be zero.
            let shifted = self.pending << 1 << (63 - self.count) | word >> self.count;
            self.pending = word & ((1 << self.count) - 1);
            if has_marker(shifted) {
                for byte in shifted.to_be_bytes() {
                    self.byte(byte);
                }
            } else {
                self.bytes.extend_from_slice(&shifted.to_be_bytes());
            }
        }
        for &byte in bytes {
            self.push(byte.into(), 8);
        }
        at += whole.len() * 8;
        if at < to {
            let left = to - at;
            self.push(u64::from(scan[at / 8] >> (8 - left)), left);
        }
    }
}

/// Whether any byte of the word is [`MARKER`].
fn has_marker(word: u64) -> bool {
    const LOW: u64 = u64::from_ne_bytes([1; 8]);
    let zeros = !word;
    zeros.wrapping_sub(LOW) & word & (LOW << 7) != 0
}

#[cfg(test)]
mod tests {
    use super::super::super::{PixelFormat, ScreenshotEncoding};
    use super::*;

    /// The codec on canonical RGB pixels, without [`JpegView`].
    fn reference(frame: &RgbaFrame, quality: u8) -> Vec<u8> {
        let rgb: Vec<u8> = frame
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|&pixel| <[u8; 3]>::try_from(&frame.format.rgba(pixel)[..3]).unwrap())
            .collect();
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, quality)
            .encode(
                &rgb,
                frame.width,
                frame.height,
                image::ExtendedColorType::Rgb8,
            )
            .unwrap();
        out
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
        for (width, height) in [
            (1, 1),
            (1, 97),
            (97, 1),
            (8, 16),
            (9, 17),
            (161, 67),
            (200, 136),
        ] {
            let kinds = [
                frame(width, height, desktop),
                frame(width, height, |_, _| [0; 4]),
                // The largest steps a first coefficient can take.
                frame(width, height, |x, y| [(x / 8 + y / 8) as u8 % 2 * 255; 4]),
                // Blocks without a trailing zero, so scans that end in data.
                frame(width, height, |x, y| noise(x, y).to_le_bytes()),
            ];
            for (kind, frame) in kinds.iter().enumerate() {
                for quality in [1, 50, 75, 85, 95] {
                    let plain = reference(frame, quality);
                    for workers in [1, 2, 4, 7] {
                        assert!(
                            encode(frame, quality, workers).unwrap().as_ref() == Some(&plain),
                            "kind {kind}, {width}x{height}, quality {quality}, {workers} threads"
                        );
                    }
                }
            }
        }
    }

    /// Bands that end in every amount of padding, after data that ends in ones
    /// as well as in zeros.
    #[test]
    fn bands_join_at_every_bit_offset() {
        let mut seen = std::collections::HashSet::new();
        for seed in 0..200 {
            let frame = frame(16, 32, |x, y| noise(x + seed * 16, y).to_le_bytes());
            let view = JpegView::rows(&frame, 0, 8);
            let band = Band::encode(&view, 95).unwrap().unwrap();
            let bit = band.scan[(band.end - 1) / 8] >> (7 - (band.end - 1) % 8) & 1;
            seen.insert((band.end % 8, bit));
            let joined = encode(&frame, 95, 1).unwrap();
            assert!(joined == Some(reference(&frame, 95)), "{seed}");
        }
        assert_eq!(seen.len(), 16);
    }

    #[test]
    fn native_formats_give_the_jpeg_of_their_canonical_pixels() {
        for format in [PixelFormat::Rgbx8, PixelFormat::Bgra8, PixelFormat::Bgrx8] {
            let mut native = frame(123, 77, desktop);
            native.format = format;
            let plain = reference(&native, 85);
            assert!(encode(&native, 85, 3).unwrap() == Some(plain), "{format:?}");
        }
    }

    /// Through the public entry point, with enough pixels to use threads.
    #[test]
    fn a_large_frame_keeps_its_jpeg() {
        let frame = frame(1100, 700, desktop);
        let encoding = ScreenshotEncoding::Jpeg { quality: 85 };
        let image = frame.encode_pixels(encoding).unwrap();
        assert_eq!((image.width, image.height), (1100, 700));
        assert!(image.bytes == reference(&frame, 85));
    }

    #[test]
    fn a_frame_too_large_for_a_jpeg_is_refused_by_the_plain_codec() {
        for (width, height) in [(65_536, 8), (8, 65_536)] {
            let frame = frame(width, height, |_, _| [255; 4]);
            assert!(encode(&frame, 85, 4).unwrap().is_none());
            let error = frame
                .encode_pixels(ScreenshotEncoding::Jpeg { quality: 85 })
                .unwrap_err()
                .to_string();
            assert!(error.contains(&format!("({width} x {height})")), "{error}");
        }
    }

    /// A codec that starts to write another kind of JPEG must not be joined.
    #[test]
    fn other_layouts_are_left_to_the_plain_codec() {
        let frame = frame(40, 24, desktop);
        let view = JpegView::rows(&frame, 0, 16);
        let jpeg = plain_codec(&view, 85).unwrap();
        let last = plain_codec(&view.last_tile(), 85).unwrap();
        assert!(Band::parse(jpeg.clone(), &last).is_some());

        let layout = Layout::parse(&jpeg).unwrap();
        let (frame_header, scan_at) = (layout.height_at - 5, layout.scan_at);
        for (name, at, byte) in [
            ("no start of image", 1, 0xD9),
            ("progressive", frame_header + 1, 0xC2),
            ("12-bit samples", frame_header + 4, 12),
            ("one component", frame_header + 9, 1),
            ("4:2:0", frame_header + 11, 0x22),
            ("subsampled chroma", frame_header + 14, 0x22),
            ("a later spectral start", scan_at - 3, 1),
            ("an earlier spectral end", scan_at - 2, 5),
            ("successive approximation", scan_at - 1, 1),
        ] {
            let mut other = jpeg.clone();
            assert_ne!(other[at], byte, "{name}");
            other[at] = byte;
            assert!(Layout::parse(&other).is_none(), "{name}");
            assert!(Band::parse(other, &last).is_none(), "{name}");
        }
        let mut restarts = jpeg.clone();
        restarts.splice(2..2, [MARKER, RESTART_INTERVAL, 0, 4, 0, 1]);
        assert!(Layout::parse(&restarts).is_none());
        for len in 0..scan_at {
            assert!(Layout::parse(&jpeg[..len]).is_none(), "{len} bytes");
        }
    }

    #[test]
    fn bands_with_other_tables_are_left_to_the_plain_codec() {
        let frame = frame(40, 24, desktop);
        let (top, bottom) = (
            JpegView::rows(&frame, 0, 16),
            JpegView::rows(&frame, 16, 16),
        );
        let band = |view: &JpegView, quality| Band::encode(view, quality).unwrap().unwrap();
        let joined = join(vec![band(&top, 85), band(&bottom, 85)], 24);
        assert!(joined == Some(reference(&frame, 85)));
        assert!(join(vec![band(&top, 85), band(&bottom, 60)], 24).is_none());

        let last = plain_codec(&top.last_tile(), 60).unwrap();
        assert!(Band::parse(plain_codec(&top, 85).unwrap(), &last).is_none());
    }

    #[test]
    fn empty_frames_and_oversized_coefficients_are_not_encoded_in_bands() {
        for (width, height) in [(0, 0), (8, 0), (0, 8)] {
            let empty = frame(width, height, desktop);
            assert!(encode(&empty, 85, 4).unwrap().is_none());
        }
        // One-bit codes: the size under test, then the end of the block.
        let table = |symbol| {
            let mut segment = [0; 17];
            (segment[0], segment[16]) = (1, symbol);
            Huffman::parse(&segment).unwrap()
        };
        for size in 0..=u8::MAX {
            let mut bits = BitReader {
                bytes: &[0; 64],
                at: 0,
            };
            let block = bits.block(&(table(size), table(0)));
            assert_eq!(block.is_some(), size <= 11, "{size} bits");
        }
    }

    #[test]
    fn marker_bytes_are_found_in_any_place() {
        for at in 0..8 {
            for byte in 0..=255 {
                for rest in [0, 1, 0x7F, 0x80, 0xFE] {
                    let mut word = [rest; 8];
                    word[at] = byte;
                    assert_eq!(has_marker(u64::from_be_bytes(word)), byte == MARKER);
                }
            }
        }
    }
}
