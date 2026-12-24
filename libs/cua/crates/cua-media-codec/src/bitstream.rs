// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Annex B / length-prefixed NAL helpers (ITU-T H.264 Annex B, H.265 Annex B).

use std::borrow::Cow;

use crate::types::VideoCodec;

/// Iterates the NAL unit payloads (without start codes) of an Annex B
/// byte stream.
pub fn annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (n, &s) in starts.iter().enumerate() {
        let mut end = starts.get(n + 1).map_or(data.len(), |next| next - 3);
        // Trailing zero belongs to a following 4-byte start code.
        while end > s && data[end - 1] == 0 && n + 1 < starts.len() {
            end -= 1;
        }
        if end > s {
            out.push(&data[s..end]);
        }
    }
    out
}

/// NAL unit type of a NAL payload for `codec`.
pub fn nal_type(codec: VideoCodec, nal: &[u8]) -> Option<u8> {
    let first = *nal.first()?;
    match codec {
        VideoCodec::H264 => Some(first & 0x1f),
        VideoCodec::Hevc => Some((first >> 1) & 0x3f),
        VideoCodec::Av1 => None,
    }
}

/// True if the Annex B access unit contains an IDR/IRAP picture.
pub fn is_keyframe(codec: VideoCodec, data: &[u8]) -> bool {
    annex_b_nals(data)
        .iter()
        .any(|nal| match (codec, nal_type(codec, nal)) {
            (VideoCodec::H264, Some(5)) => true,
            (VideoCodec::Hevc, Some(t)) => (16..=23).contains(&t),
            _ => false,
        })
}

/// True if the access unit carries in-band parameter sets (SPS + PPS, and
/// VPS for HEVC).
pub fn has_parameter_sets(codec: VideoCodec, data: &[u8]) -> bool {
    let types: Vec<u8> = annex_b_nals(data)
        .iter()
        .filter_map(|n| nal_type(codec, n))
        .collect();
    match codec {
        VideoCodec::H264 => types.contains(&7) && types.contains(&8),
        VideoCodec::Hevc => types.contains(&32) && types.contains(&33) && types.contains(&34),
        VideoCodec::Av1 => false,
    }
}

/// Converts a length-prefixed (AVCC/HVCC) sample to Annex B. Returns the
/// bytes and whether an IDR was present.
///
/// Adapted from `cua-spacesd-desktop/src/macos_h264.rs` (same repository,
/// Apache-2.0), extended for HEVC.
pub fn length_prefixed_to_annex_b(
    codec: VideoCodec,
    sample: &[u8],
    nal_length_size: usize,
) -> Option<(Vec<u8>, bool)> {
    if !(1..=4).contains(&nal_length_size) {
        return None;
    }
    let mut offset = 0usize;
    let mut output = Vec::with_capacity(sample.len() + 16);
    let mut keyframe = false;
    while offset < sample.len() {
        let header_end = offset.checked_add(nal_length_size)?;
        let header = sample.get(offset..header_end)?;
        let length = header
            .iter()
            .fold(0usize, |v, b| (v << 8) | usize::from(*b));
        offset = header_end;
        let end = offset.checked_add(length)?;
        let nal = sample.get(offset..end)?;
        if nal.is_empty() {
            return None;
        }
        keyframe |= match (codec, nal_type(codec, nal)) {
            (VideoCodec::H264, Some(5)) => true,
            (VideoCodec::Hevc, Some(t)) => (16..=23).contains(&t),
            _ => false,
        };
        output.extend_from_slice(&[0, 0, 0, 1]);
        output.extend_from_slice(nal);
        offset = end;
    }
    (!output.is_empty()).then_some((output, keyframe))
}

/// Converts Annex B NAL units to 4-byte length-prefixed form, skipping NAL
/// types for which `skip` returns true (for example parameter sets that go
/// into a format description instead).
pub fn annex_b_to_length_prefixed(data: &[u8], mut skip: impl FnMut(&[u8]) -> bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 16);
    for nal in annex_b_nals(data) {
        if skip(nal) {
            continue;
        }
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }
    out
}

/// Returns the H.264 NAL unit `nal` (header byte included, no start code)
/// with VUI `bitstream_restriction` declaring no frame reordering, when it is
/// an SPS without a VUI or whose existing VUI has
/// `bitstream_restriction_flag = 0` (preserving all existing VUI fields such
/// as BT.709 color tags, SAR, timing, and HRD parameters). Anything else comes
/// back borrowed and unchanged: other NAL types, an SPS that already carries
/// `bitstream_restriction`, one with scaling matrices (not parsed here), and
/// any SPS that fails spec range or `rbsp_trailing_bits` checks.
///
/// VideoToolbox omits `bitstream_restriction` even in real-time mode with
/// frame reordering off (emitting either no VUI or a VUI carrying only color
/// tags). Without VUI `bitstream_restriction`, H.264 E.2.1 infers
/// `max_num_reorder_frames` as the level's MaxDpbFrames, and decoders that
/// follow it, such as Chrome's hardware decoder on Windows, hold that many
/// frames (4 at 1080p level 4.0) before output. Call this only for encoders
/// that never reorder, which the added VUI states. Decoded pictures do not
/// change.
pub fn h264_low_latency_sps(nal: &[u8]) -> Cow<'_, [u8]> {
    let Some(payload) = h264_sps_payload(nal) else {
        return Cow::Borrowed(nal);
    };
    match no_reordering_sps(&unescape_rbsp(payload)) {
        Some(rbsp) => {
            let mut out = Vec::with_capacity(1 + rbsp.len() + 4);
            out.push(nal[0]);
            escape_rbsp(&rbsp, &mut out);
            Cow::Owned(out)
        }
        None => Cow::Borrowed(nal),
    }
}

/// Returns `max_num_reorder_frames` from the VUI `bitstream_restriction` block
/// of an H.264 SPS NAL unit (header byte included, no start code), or `None`
/// if `nal` is not a valid SPS, has no VUI or `bitstream_restriction` block,
/// uses scaling matrices (not parsed here), or fails range / trailing-bit
/// checks.
pub fn h264_sps_max_num_reorder_frames(nal: &[u8]) -> Option<u32> {
    let payload = h264_sps_payload(nal)?;
    match parse_sps(&unescape_rbsp(payload))?.vui {
        SpsVui::BitstreamRestriction {
            max_num_reorder_frames,
        } => Some(max_num_reorder_frames),
        SpsVui::Absent { .. } | SpsVui::NoBitstreamRestriction { .. } => None,
    }
}

/// Returns the payload of an H.264 SPS NAL unit, rejecting
/// `forbidden_zero_bit == 1` and all non-SPS NAL types.
fn h264_sps_payload(nal: &[u8]) -> Option<&[u8]> {
    let (&header, payload) = nal.split_first()?;
    (header & 0x9f == 7).then_some(payload)
}

/// H.264 profiles whose SPS carries chroma format, bit depths and scaling
/// matrices (7.3.2.1.1).
const H264_HIGH_PROFILES: [u32; 13] =
    [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135];

/// Extended sample aspect ratio indicator (H.264 Table E-1).
const H264_EXTENDED_SAR: u32 = 255;

struct ParsedSps {
    max_num_ref_frames: u32,
    vui: SpsVui,
}

enum SpsVui {
    /// `vui_parameters_present_flag == 0` at `flag_at`.
    Absent { flag_at: usize },
    /// VUI present with `bitstream_restriction_flag == 0` at `flag_at`.
    NoBitstreamRestriction { flag_at: usize },
    /// VUI present with `bitstream_restriction_flag == 1`.
    BitstreamRestriction { max_num_reorder_frames: u32 },
}

/// Validates and parses an H.264 SPS RBSP (7.3.2.1.1, Annex E.1.1) through
/// `rbsp_trailing_bits`.
fn parse_sps(rbsp: &[u8]) -> Option<ParsedSps> {
    let mut read = BitReader { data: rbsp, at: 0 };
    let profile = read.bits(8)?;
    read.bits(16)?; // constraint flags, level_idc
    if read.ue()? > 31 {
        return None; // seq_parameter_set_id
    }
    if H264_HIGH_PROFILES.contains(&profile) {
        let chroma_format_idc = read.ue()?;
        if chroma_format_idc > 3 {
            return None;
        }
        if chroma_format_idc == 3 {
            read.bits(1)?; // separate_colour_plane_flag
        }
        if read.ue()? > 6 {
            return None; // bit_depth_luma_minus8
        }
        if read.ue()? > 6 {
            return None; // bit_depth_chroma_minus8
        }
        read.bits(1)?; // qpprime_y_zero_transform_bypass_flag
        if read.bits(1)? == 1 {
            return None; // seq_scaling_matrix_present_flag
        }
    }
    if read.ue()? > 12 {
        return None; // log2_max_frame_num_minus4
    }
    match read.ue()? {
        0 => {
            if read.ue()? > 12 {
                return None; // log2_max_pic_order_cnt_lsb_minus4
            }
        }
        1 => {
            read.bits(1)?; // delta_pic_order_always_zero_flag
            read.ue()?; // offset_for_non_ref_pic (se(v) has ue(v)'s length)
            read.ue()?; // offset_for_top_to_bottom_field
            let cycle = read.ue()?;
            if cycle > 255 {
                return None; // num_ref_frames_in_pic_order_cnt_cycle
            }
            for _ in 0..cycle {
                read.ue()?; // offset_for_ref_frame[i]
            }
        }
        2 => {}
        _ => return None,
    }
    let max_num_ref_frames = read.ue()?;
    if max_num_ref_frames > 16 {
        return None;
    }
    read.bits(1)?; // gaps_in_frame_num_value_allowed_flag
    read.ue()?; // pic_width_in_mbs_minus1
    read.ue()?; // pic_height_in_map_units_minus1
    if read.bits(1)? == 0 {
        read.bits(1)?; // mb_adaptive_frame_field_flag
    }
    read.bits(1)?; // direct_8x8_inference_flag
    if read.bits(1)? == 1 {
        for _ in 0..4 {
            read.ue()?; // frame_crop_*_offset
        }
    }
    let vui_at = read.at;
    let vui = if read.bits(1)? == 0 {
        SpsVui::Absent { flag_at: vui_at }
    } else {
        parse_vui(&mut read)?
    };
    read.consume_rbsp_trailing_bits()?;
    Some(ParsedSps {
        max_num_ref_frames,
        vui,
    })
}

/// Parses H.264 Annex E.1.1 `vui_parameters()`.
fn parse_vui(read: &mut BitReader<'_>) -> Option<SpsVui> {
    if read.bits(1)? == 1 && read.bits(8)? == H264_EXTENDED_SAR {
        read.bits(16)?; // sar_width
        read.bits(16)?; // sar_height
    }
    if read.bits(1)? == 1 {
        read.bits(1)?; // overscan_appropriate_flag
    }
    if read.bits(1)? == 1 {
        read.bits(3)?; // video_format
        read.bits(1)?; // video_full_range_flag
        if read.bits(1)? == 1 {
            read.bits(8)?; // colour_primaries
            read.bits(8)?; // transfer_characteristics
            read.bits(8)?; // matrix_coefficients
        }
    }
    if read.bits(1)? == 1 && (read.ue()? > 5 || read.ue()? > 5) {
        return None; // chroma_sample_loc_type_{top,bottom}_field
    }
    if read.bits(1)? == 1 {
        read.bits(32)?; // num_units_in_tick
        read.bits(32)?; // time_scale
        read.bits(1)?; // fixed_frame_rate_flag
    }
    let nal_hrd = read.bits(1)? == 1;
    if nal_hrd {
        skip_hrd_parameters(read)?;
    }
    let vcl_hrd = read.bits(1)? == 1;
    if vcl_hrd {
        skip_hrd_parameters(read)?;
    }
    if nal_hrd || vcl_hrd {
        read.bits(1)?; // low_delay_hrd_flag
    }
    read.bits(1)?; // pic_struct_present_flag
    let br_at = read.at;
    if read.bits(1)? == 0 {
        return Some(SpsVui::NoBitstreamRestriction { flag_at: br_at });
    }
    read.bits(1)?; // motion_vectors_over_pic_boundaries_flag
    read.ue()?; // max_bytes_per_pic_denom
    read.ue()?; // max_bits_per_mb_denom
    read.ue()?; // log2_max_mv_length_horizontal
    read.ue()?; // log2_max_mv_length_vertical
    let max_num_reorder_frames = read.ue()?;
    read.ue()?; // max_dec_frame_buffering
    Some(SpsVui::BitstreamRestriction {
        max_num_reorder_frames,
    })
}

/// Skips H.264 Annex E.1.2 `hrd_parameters()`.
fn skip_hrd_parameters(read: &mut BitReader<'_>) -> Option<()> {
    let cpb_cnt_minus1 = read.ue()?;
    if cpb_cnt_minus1 > 31 {
        return None;
    }
    read.bits(4)?; // bit_rate_scale
    read.bits(4)?; // cpb_size_scale
    for _ in 0..=cpb_cnt_minus1 {
        read.ue()?; // bit_rate_value_minus1[i]
        read.ue()?; // cpb_size_value_minus1[i]
        read.bits(1)?; // cbr_flag[i]
    }
    read.bits(5)?; // initial_cpb_removal_delay_length_minus1
    read.bits(5)?; // cpb_removal_delay_length_minus1
    read.bits(5)?; // dpb_output_delay_length_minus1
    read.bits(5)?; // time_offset_length
    Some(())
}

/// The SPS RBSP with VUI `bitstream_restriction` declaring no reordering and
/// a decoded picture buffer of `max_num_ref_frames.max(1)` (H.264 E.2.1
/// requires `max_dec_frame_buffering >= max_num_ref_frames`).
fn no_reordering_sps(rbsp: &[u8]) -> Option<Vec<u8>> {
    let sps = parse_sps(rbsp)?;
    let (copy_bits, write_empty_vui_prefix) = match sps.vui {
        SpsVui::Absent { flag_at } => (flag_at, true),
        SpsVui::NoBitstreamRestriction { flag_at } => (flag_at, false),
        SpsVui::BitstreamRestriction { .. } => return None,
    };

    let mut write = BitWriter::default();
    for at in 0..copy_bits {
        write.bit((rbsp[at / 8] >> (7 - at % 8)) & 1 == 1);
    }
    if write_empty_vui_prefix {
        write.bit(true); // vui_parameters_present_flag
        write.bits(0, 8); // 8 absent parts: aspect ratio through pic_struct
    }
    write.bit(true); // bitstream_restriction_flag
    write.bit(true); // motion_vectors_over_pic_boundaries_flag
    write.ue(2); // max_bytes_per_pic_denom (the inferred default)
    write.ue(1); // max_bits_per_mb_denom (the inferred default)
    write.ue(16); // log2_max_mv_length_horizontal (the inferred default)
    write.ue(16); // log2_max_mv_length_vertical (the inferred default)
    write.ue(0); // max_num_reorder_frames
    write.ue(sps.max_num_ref_frames.max(1)); // max_dec_frame_buffering
    write.bit(true); // rbsp_stop_one_bit; zeros pad to the byte boundary
    Some(write.bytes)
}

/// NAL payload to RBSP: drops each emulation-prevention 0x03 after two zeros.
fn unescape_rbsp(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len());
    let mut zeros = 0usize;
    for &byte in payload {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        out.push(byte);
        zeros = if byte == 0 { (zeros + 1).min(2) } else { 0 };
    }
    out
}

/// RBSP to NAL payload: inserts 0x03 after two zeros before any byte <= 3.
fn escape_rbsp(rbsp: &[u8], out: &mut Vec<u8>) {
    out.reserve(rbsp.len() + 4);
    let mut zeros = 0usize;
    for &byte in rbsp {
        if zeros >= 2 && byte <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(byte);
        zeros = if byte == 0 { (zeros + 1).min(2) } else { 0 };
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    at: usize,
}

impl BitReader<'_> {
    fn bits(&mut self, count: u32) -> Option<u32> {
        (0..count).try_fold(0u32, |value, _| {
            let byte = self.data.get(self.at / 8)?;
            let bit = (byte >> (7 - self.at % 8)) & 1;
            self.at += 1;
            Some(value << 1 | u32::from(bit))
        })
    }

    /// Exp-Golomb ue(v); `None` past the end or beyond 32 bits.
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bits(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u32 << zeros) - 1 + self.bits(zeros)?)
    }

    /// Verifies `rbsp_trailing_bits()` (7.3.2.11): a `1` stop bit followed
    /// solely by `0` bits to the byte boundary, with no trailing bytes.
    fn consume_rbsp_trailing_bits(&mut self) -> Option<()> {
        if self.bits(1)? != 1 {
            return None;
        }
        while !self.at.is_multiple_of(8) {
            if self.bits(1)? != 0 {
                return None;
            }
        }
        (self.at / 8 == self.data.len()).then_some(())
    }
}

#[derive(Default)]
struct BitWriter {
    bytes: Vec<u8>,
    len: usize,
}

impl BitWriter {
    fn bit(&mut self, set: bool) {
        if self.len.is_multiple_of(8) {
            self.bytes.push(0);
        }
        if set {
            *self.bytes.last_mut().expect("pushed above") |= 0x80 >> (self.len % 8);
        }
        self.len += 1;
    }

    fn bits(&mut self, value: u32, count: u32) {
        for shift in (0..count).rev() {
            self.bit((value >> shift) & 1 == 1);
        }
    }

    fn ue(&mut self, value: u32) {
        let code = u64::from(value) + 1;
        let length = 64 - code.leading_zeros();
        self.bits(0, length - 1);
        for shift in (0..length).rev() {
            self.bit((code >> shift) & 1 == 1);
        }
    }
}

/// AV1: true if a low-overhead OBU stream contains a sequence header OBU
/// (every key frame we emit starts with one).
pub fn av1_has_sequence_header(data: &[u8]) -> bool {
    let mut i = 0usize;
    while i < data.len() {
        let header = data[i];
        let obu_type = (header >> 3) & 0x0f;
        let has_ext = header & 0x04 != 0;
        let has_size = header & 0x02 != 0;
        if obu_type == 1 {
            return true;
        }
        i += 1 + usize::from(has_ext);
        if !has_size {
            return false;
        }
        // LEB128 size.
        let mut size = 0usize;
        let mut shift = 0;
        loop {
            let Some(&b) = data.get(i) else { return false };
            i += 1;
            size |= usize::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                break;
            }
            shift += 7;
            if shift > 56 {
                return false;
            }
        }
        i += size;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn length_prefixed_conversion_marks_idr_and_rejects_truncation() {
        let input = [0, 0, 0, 2, 0x65, 0xaa, 0, 0, 0, 2, 0x41, 0xbb];
        let (output, keyframe) = length_prefixed_to_annex_b(VideoCodec::H264, &input, 4).unwrap();
        assert!(keyframe);
        assert_eq!(output, [0, 0, 0, 1, 0x65, 0xaa, 0, 0, 0, 1, 0x41, 0xbb]);
        assert!(length_prefixed_to_annex_b(VideoCodec::H264, &input[..5], 4).is_none());
        let back = annex_b_to_length_prefixed(&output, |_| false);
        assert_eq!(back, input);
    }

    #[test]
    fn annex_b_split_handles_3_and_4_byte_start_codes() {
        let data = [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 9,
        ];
        let nals = annex_b_nals(&data);
        assert_eq!(
            nals,
            vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 9][..]]
        );
        assert!(is_keyframe(VideoCodec::H264, &data));
        assert!(has_parameter_sets(VideoCodec::H264, &data));
    }

    /// cua-spacesd 0.7.0's VideoToolbox SPS, 1920x1080 Constrained Baseline
    /// level 4.0, recorded from a Mac mini on 2026-11-24 (no VUI).
    const VIDEOTOOLBOX_SPS: [u8; 11] = [
        0x27, 0x42, 0xc0, 0x28, 0xab, 0x40, 0x3c, 0x01, 0x13, 0xf2, 0xa0,
    ];

    /// VideoToolbox 320x240 Constrained Baseline SPS with BT.709 VUI and
    /// `bitstream_restriction_flag = 0`.
    const VT_CB_BT709_SPS: [u8; 13] = [
        0x27, 0x42, 0xc0, 0x0d, 0xab, 0x40, 0xa0, 0xfd, 0x35, 0x01, 0x01, 0x01, 0x02,
    ];

    /// VideoToolbox 320x240 Constrained High SPS with BT.709 VUI and
    /// `bitstream_restriction_flag = 0`.
    const VT_CH_BT709_SPS: [u8; 14] = [
        0x27, 0x64, 0x0c, 0x0d, 0xac, 0x56, 0x81, 0x41, 0xfa, 0x6a, 0x02, 0x02, 0x02, 0x04,
    ];

    struct SpsSpec {
        header: u8,
        profile_idc: u32,
        constraint_flags: u32,
        level_idc: u32,
        sps_id: u32,
        chroma_format_idc: u32,
        separate_colour_plane: bool,
        bit_depth_luma_minus8: u32,
        bit_depth_chroma_minus8: u32,
        scaling_matrix: bool,
        log2_max_frame_num_minus4: u32,
        poc_type: u32,
        log2_max_poc_lsb_minus4: u32,
        poc_cycle: Vec<u32>,
        max_num_ref_frames: u32,
        frame_mbs_only: bool,
        mbaff: bool,
        vui: Option<VuiSpec>,
    }

    impl Default for SpsSpec {
        fn default() -> Self {
            Self {
                header: 0x27,
                profile_idc: 66,
                constraint_flags: 0xc0,
                level_idc: 13,
                sps_id: 0,
                chroma_format_idc: 1,
                separate_colour_plane: false,
                bit_depth_luma_minus8: 0,
                bit_depth_chroma_minus8: 0,
                scaling_matrix: false,
                log2_max_frame_num_minus4: 1,
                poc_type: 0,
                log2_max_poc_lsb_minus4: 2,
                poc_cycle: Vec::new(),
                max_num_ref_frames: 1,
                frame_mbs_only: true,
                mbaff: false,
                vui: None,
            }
        }
    }

    #[derive(Default)]
    struct VuiSpec {
        sar: Option<(u32, Option<(u32, u32)>)>,
        overscan: bool,
        bt709: bool,
        chroma_loc: Option<(u32, u32)>,
        timing: Option<(u32, u32, bool)>,
        nal_hrd_cpb_cnt_minus1: Option<u32>,
        vcl_hrd_cpb_cnt_minus1: Option<u32>,
        low_delay_hrd: bool,
        pic_struct: bool,
        bitstream_restriction: Option<(u32, u32)>,
    }

    fn write_hrd(w: &mut BitWriter, cpb_cnt_minus1: u32) {
        w.ue(cpb_cnt_minus1);
        w.bits(0, 4);
        w.bits(0, 4);
        for _ in 0..=cpb_cnt_minus1 {
            w.ue(1000);
            w.ue(2000);
            w.bit(false);
        }
        w.bits(23, 5);
        w.bits(23, 5);
        w.bits(23, 5);
        w.bits(0, 5);
    }

    fn build_sps_nal(spec: &SpsSpec) -> Vec<u8> {
        let mut w = BitWriter::default();
        w.bits(spec.profile_idc, 8);
        w.bits(spec.constraint_flags, 8);
        w.bits(spec.level_idc, 8);
        w.ue(spec.sps_id);
        if H264_HIGH_PROFILES.contains(&spec.profile_idc) {
            w.ue(spec.chroma_format_idc);
            if spec.chroma_format_idc == 3 {
                w.bit(spec.separate_colour_plane);
            }
            w.ue(spec.bit_depth_luma_minus8);
            w.ue(spec.bit_depth_chroma_minus8);
            w.bit(false); // qpprime_y_zero_transform_bypass_flag
            w.bit(spec.scaling_matrix);
            if spec.scaling_matrix {
                w.bits(0, 8); // dummy scaling_list_present_flag bits
            }
        }
        w.ue(spec.log2_max_frame_num_minus4);
        w.ue(spec.poc_type);
        match spec.poc_type {
            0 => w.ue(spec.log2_max_poc_lsb_minus4),
            1 => {
                w.bit(false);
                w.ue(0);
                w.ue(0);
                w.ue(spec.poc_cycle.len() as u32);
                for &offset in &spec.poc_cycle {
                    w.ue(offset);
                }
            }
            _ => {}
        }
        w.ue(spec.max_num_ref_frames);
        w.bit(false); // gaps_in_frame_num_value_allowed_flag
        w.ue(19); // 320 px
        w.ue(14); // 240 px
        w.bit(spec.frame_mbs_only);
        if !spec.frame_mbs_only {
            w.bit(spec.mbaff);
        }
        w.bit(true); // direct_8x8_inference_flag
        w.bit(false); // frame_cropping_flag
        if let Some(vui) = &spec.vui {
            w.bit(true);
            match vui.sar {
                Some((idc, ext)) => {
                    w.bit(true);
                    w.bits(idc, 8);
                    if let Some((sw, sh)) = ext {
                        w.bits(sw, 16);
                        w.bits(sh, 16);
                    }
                }
                None => w.bit(false),
            }
            w.bit(vui.overscan);
            if vui.overscan {
                w.bit(true);
            }
            w.bit(vui.bt709);
            if vui.bt709 {
                w.bits(5, 3);
                w.bit(false);
                w.bit(true);
                w.bits(1, 8);
                w.bits(1, 8);
                w.bits(1, 8);
            }
            match vui.chroma_loc {
                Some((top, bottom)) => {
                    w.bit(true);
                    w.ue(top);
                    w.ue(bottom);
                }
                None => w.bit(false),
            }
            match vui.timing {
                Some((units, scale, fixed)) => {
                    w.bit(true);
                    w.bits(units, 32);
                    w.bits(scale, 32);
                    w.bit(fixed);
                }
                None => w.bit(false),
            }
            w.bit(vui.nal_hrd_cpb_cnt_minus1.is_some());
            if let Some(n) = vui.nal_hrd_cpb_cnt_minus1 {
                write_hrd(&mut w, n);
            }
            w.bit(vui.vcl_hrd_cpb_cnt_minus1.is_some());
            if let Some(n) = vui.vcl_hrd_cpb_cnt_minus1 {
                write_hrd(&mut w, n);
            }
            if vui.nal_hrd_cpb_cnt_minus1.is_some() || vui.vcl_hrd_cpb_cnt_minus1.is_some() {
                w.bit(vui.low_delay_hrd);
            }
            w.bit(vui.pic_struct);
            match vui.bitstream_restriction {
                Some((reorder, buffering)) => {
                    w.bit(true);
                    w.bit(true);
                    w.ue(2);
                    w.ue(1);
                    w.ue(16);
                    w.ue(16);
                    w.ue(reorder);
                    w.ue(buffering);
                }
                None => w.bit(false),
            }
        } else {
            w.bit(false);
        }
        w.bit(true); // rbsp_stop_one_bit
        let mut out = vec![spec.header];
        escape_rbsp(&w.bytes, &mut out);
        out
    }

    fn read_bit(bytes: &[u8], at: usize) -> u8 {
        (bytes[at / 8] >> (7 - at % 8)) & 1
    }

    fn read_max_dec_frame_buffering(nal: &[u8]) -> Option<u32> {
        let rbsp = unescape_rbsp(&nal[1..]);
        let mut r = BitReader { data: &rbsp, at: 0 };
        let profile = r.bits(8)?;
        r.bits(16)?;
        r.ue()?;
        if H264_HIGH_PROFILES.contains(&profile) {
            if r.ue()? == 3 {
                r.bits(1)?;
            }
            r.ue()?;
            r.ue()?;
            r.bits(1)?;
            if r.bits(1)? == 1 {
                return None;
            }
        }
        r.ue()?;
        match r.ue()? {
            0 => {
                r.ue()?;
            }
            1 => {
                r.bits(1)?;
                r.ue()?;
                r.ue()?;
                for _ in 0..r.ue()? {
                    r.ue()?;
                }
            }
            2 => {}
            _ => return None,
        }
        r.ue()?;
        r.bits(1)?;
        r.ue()?;
        r.ue()?;
        if r.bits(1)? == 0 {
            r.bits(1)?;
        }
        r.bits(1)?;
        if r.bits(1)? == 1 {
            for _ in 0..4 {
                r.ue()?;
            }
        }
        if r.bits(1)? == 0 {
            return None;
        }
        if r.bits(1)? == 1 && r.bits(8)? == H264_EXTENDED_SAR {
            r.bits(32)?;
        }
        if r.bits(1)? == 1 {
            r.bits(1)?;
        }
        if r.bits(1)? == 1 {
            r.bits(4)?;
            if r.bits(1)? == 1 {
                r.bits(24)?;
            }
        }
        if r.bits(1)? == 1 {
            r.ue()?;
            r.ue()?;
        }
        if r.bits(1)? == 1 {
            r.bits(32)?;
            r.bits(32)?;
            r.bits(1)?;
        }
        let nal_hrd = r.bits(1)? == 1;
        if nal_hrd {
            skip_hrd_parameters(&mut r)?;
        }
        let vcl_hrd = r.bits(1)? == 1;
        if vcl_hrd {
            skip_hrd_parameters(&mut r)?;
        }
        if nal_hrd || vcl_hrd {
            r.bits(1)?;
        }
        r.bits(1)?;
        if r.bits(1)? == 0 {
            return None;
        }
        r.bits(1)?;
        r.ue()?;
        r.ue()?;
        r.ue()?;
        r.ue()?;
        let _reorder = r.ue()?;
        r.ue()
    }

    #[test]
    fn videotoolbox_sps_gains_a_vui_without_reordering() {
        assert_eq!(h264_sps_max_num_reorder_frames(&VIDEOTOOLBOX_SPS), None);
        // ffmpeg's trace_headers reads this as the original SPS plus
        // bitstream_restriction_flag = 1, max_num_reorder_frames = 0 and
        // max_dec_frame_buffering = 1, and the stream decodes bit-identically.
        let patched = h264_low_latency_sps(&VIDEOTOOLBOX_SPS);
        assert_eq!(
            patched.as_ref(),
            [
                0x27, 0x42, 0xc0, 0x28, 0xab, 0x40, 0x3c, 0x01, 0x13, 0xf2, 0xc0, 0x36, 0x82, 0x21,
                0x1a, 0x80,
            ]
        );
        assert_eq!(h264_sps_max_num_reorder_frames(&patched), Some(0));
        // An SPS that already has bitstream_restriction is left alone.
        assert!(matches!(h264_low_latency_sps(&patched), Cow::Borrowed(_)));
    }

    #[test]
    fn existing_vui_bt709_is_preserved_and_patched() {
        for (name, sps, expected_br_at) in [
            ("ConstrainedBaseline", VT_CB_BT709_SPS.as_slice(), 93usize),
            ("ConstrainedHigh", VT_CH_BT709_SPS.as_slice(), 100usize),
        ] {
            assert_eq!(h264_sps_max_num_reorder_frames(sps), None, "{name}");
            let orig_rbsp = unescape_rbsp(&sps[1..]);
            let parsed = parse_sps(&orig_rbsp).expect(name);
            assert!(
                matches!(
                    parsed.vui,
                    SpsVui::NoBitstreamRestriction { flag_at } if flag_at == expected_br_at
                ),
                "{name}"
            );

            let patched = h264_low_latency_sps(sps);
            assert!(matches!(patched, Cow::Owned(_)), "{name}: must be patched");
            assert_eq!(patched[0], sps[0], "{name}: header preserved");
            assert_eq!(h264_sps_max_num_reorder_frames(&patched), Some(0), "{name}");
            assert_eq!(read_max_dec_frame_buffering(&patched), Some(1), "{name}");

            // Every bit before bitstream_restriction_flag (including BT.709
            // primaries/transfer/matrix) is copied verbatim.
            let patched_rbsp = unescape_rbsp(&patched[1..]);
            for bit in 0..expected_br_at {
                assert_eq!(
                    read_bit(&patched_rbsp, bit),
                    read_bit(&orig_rbsp, bit),
                    "{name}: prefix bit {bit} changed"
                );
            }
            assert_eq!(read_bit(&patched_rbsp, expected_br_at), 1, "{name}");
            assert!(matches!(h264_low_latency_sps(&patched), Cow::Borrowed(_)));
        }
    }

    #[test]
    fn existing_full_vui_fields_are_preserved() {
        let sps = build_sps_nal(&SpsSpec {
            vui: Some(VuiSpec {
                sar: Some((H264_EXTENDED_SAR, Some((16, 9)))),
                overscan: true,
                bt709: true,
                chroma_loc: Some((0, 0)),
                timing: Some((1, 60, true)),
                nal_hrd_cpb_cnt_minus1: Some(1),
                vcl_hrd_cpb_cnt_minus1: Some(0),
                low_delay_hrd: true,
                pic_struct: true,
                bitstream_restriction: None,
            }),
            ..SpsSpec::default()
        });
        assert_eq!(h264_sps_max_num_reorder_frames(&sps), None);
        let orig_rbsp = unescape_rbsp(&sps[1..]);
        let SpsVui::NoBitstreamRestriction { flag_at } = parse_sps(&orig_rbsp).unwrap().vui else {
            panic!("expected VUI without bitstream_restriction");
        };

        let patched = h264_low_latency_sps(&sps);
        assert!(matches!(patched, Cow::Owned(_)));
        assert_eq!(h264_sps_max_num_reorder_frames(&patched), Some(0));
        let patched_rbsp = unescape_rbsp(&patched[1..]);
        for bit in 0..flag_at {
            assert_eq!(
                read_bit(&patched_rbsp, bit),
                read_bit(&orig_rbsp, bit),
                "prefix bit {bit} changed"
            );
        }
        assert_eq!(read_bit(&patched_rbsp, flag_at), 1);
    }

    #[test]
    fn existing_bitstream_restriction_is_unchanged() {
        for reorder in [0, 2] {
            let sps = build_sps_nal(&SpsSpec {
                vui: Some(VuiSpec {
                    bt709: true,
                    bitstream_restriction: Some((reorder, 4)),
                    ..VuiSpec::default()
                }),
                ..SpsSpec::default()
            });
            assert_eq!(h264_sps_max_num_reorder_frames(&sps), Some(reorder));
            assert!(matches!(h264_low_latency_sps(&sps), Cow::Borrowed(_)));
        }
    }

    #[test]
    fn sps_variants_and_ref_frame_counts() {
        // chroma_format_idc = 3 (with separate_colour_plane_flag).
        for sep in [false, true] {
            let sps = build_sps_nal(&SpsSpec {
                profile_idc: 244,
                constraint_flags: 0,
                chroma_format_idc: 3,
                separate_colour_plane: sep,
                ..SpsSpec::default()
            });
            let patched = h264_low_latency_sps(&sps);
            assert!(matches!(patched, Cow::Owned(_)));
            assert_eq!(h264_sps_max_num_reorder_frames(&patched), Some(0));
        }

        // seq_scaling_matrix_present_flag = 1 is left unchanged.
        let scaling = build_sps_nal(&SpsSpec {
            profile_idc: 100,
            scaling_matrix: true,
            ..SpsSpec::default()
        });
        assert!(matches!(h264_low_latency_sps(&scaling), Cow::Borrowed(_)));
        assert_eq!(h264_sps_max_num_reorder_frames(&scaling), None);

        // pic_order_cnt_type 1, 2 (valid) and 3 (invalid).
        for poc_type in [1, 2] {
            let sps = build_sps_nal(&SpsSpec {
                poc_type,
                poc_cycle: vec![0, 2, 4],
                ..SpsSpec::default()
            });
            let patched = h264_low_latency_sps(&sps);
            assert!(matches!(patched, Cow::Owned(_)));
            assert_eq!(h264_sps_max_num_reorder_frames(&patched), Some(0));
        }
        let bad_poc = build_sps_nal(&SpsSpec {
            poc_type: 3,
            ..SpsSpec::default()
        });
        assert!(matches!(h264_low_latency_sps(&bad_poc), Cow::Borrowed(_)));
        assert_eq!(h264_sps_max_num_reorder_frames(&bad_poc), None);

        // frame_mbs_only_flag = 0 (with mb_adaptive_frame_field_flag).
        for mbaff in [false, true] {
            let sps = build_sps_nal(&SpsSpec {
                frame_mbs_only: false,
                mbaff,
                ..SpsSpec::default()
            });
            let patched = h264_low_latency_sps(&sps);
            assert!(matches!(patched, Cow::Owned(_)));
            assert_eq!(h264_sps_max_num_reorder_frames(&patched), Some(0));
        }

        // max_num_ref_frames = 0 clamps max_dec_frame_buffering to 1;
        // values > 1 keep max_dec_frame_buffering >= max_num_ref_frames.
        for (refs, expected_dpb) in [(0, 1), (1, 1), (2, 2)] {
            let sps = build_sps_nal(&SpsSpec {
                max_num_ref_frames: refs,
                ..SpsSpec::default()
            });
            let patched = h264_low_latency_sps(&sps);
            assert!(matches!(patched, Cow::Owned(_)));
            assert_eq!(h264_sps_max_num_reorder_frames(&patched), Some(0));
            assert_eq!(read_max_dec_frame_buffering(&patched), Some(expected_dpb));
        }
    }

    #[test]
    fn invalid_ranges_and_trailing_bits_are_rejected() {
        let invalid_specs = [
            SpsSpec {
                header: 0xa7, // forbidden_zero_bit == 1
                ..SpsSpec::default()
            },
            SpsSpec {
                sps_id: 32,
                ..SpsSpec::default()
            },
            SpsSpec {
                profile_idc: 100,
                chroma_format_idc: 4,
                ..SpsSpec::default()
            },
            SpsSpec {
                profile_idc: 100,
                bit_depth_luma_minus8: 7,
                ..SpsSpec::default()
            },
            SpsSpec {
                profile_idc: 100,
                bit_depth_chroma_minus8: 7,
                ..SpsSpec::default()
            },
            SpsSpec {
                log2_max_frame_num_minus4: 13,
                ..SpsSpec::default()
            },
            SpsSpec {
                log2_max_poc_lsb_minus4: 13,
                ..SpsSpec::default()
            },
            SpsSpec {
                poc_type: 1,
                poc_cycle: vec![0; 256],
                ..SpsSpec::default()
            },
            SpsSpec {
                max_num_ref_frames: 17,
                ..SpsSpec::default()
            },
            SpsSpec {
                vui: Some(VuiSpec {
                    nal_hrd_cpb_cnt_minus1: Some(32),
                    ..VuiSpec::default()
                }),
                ..SpsSpec::default()
            },
        ];
        for (i, spec) in invalid_specs.iter().enumerate() {
            let sps = build_sps_nal(spec);
            assert!(
                matches!(h264_low_latency_sps(&sps), Cow::Borrowed(_)),
                "case {i} should be rejected"
            );
            assert_eq!(h264_sps_max_num_reorder_frames(&sps), None, "case {i}");
        }

        // Missing rbsp_stop_one_bit, non-zero padding bit, and trailing bytes.
        let mut missing_stop = VIDEOTOOLBOX_SPS.to_vec();
        *missing_stop.last_mut().unwrap() &= !0x20;
        assert!(matches!(
            h264_low_latency_sps(&missing_stop),
            Cow::Borrowed(_)
        ));

        let mut bad_padding = VIDEOTOOLBOX_SPS.to_vec();
        *bad_padding.last_mut().unwrap() |= 0x01;
        assert!(matches!(
            h264_low_latency_sps(&bad_padding),
            Cow::Borrowed(_)
        ));

        let mut trailing_zero = VIDEOTOOLBOX_SPS.to_vec();
        trailing_zero.push(0x00);
        assert!(matches!(
            h264_low_latency_sps(&trailing_zero),
            Cow::Borrowed(_)
        ));

        let mut trailing_on_patched = h264_low_latency_sps(&VIDEOTOOLBOX_SPS).into_owned();
        trailing_on_patched.push(0x00);
        assert_eq!(h264_sps_max_num_reorder_frames(&trailing_on_patched), None);
    }

    #[test]
    fn emulation_prevention_bytes_round_trip() {
        let raw = [
            0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x02, 0x00, 0x00, 0x03, 0x00, 0x00, 0x04,
        ];
        let mut escaped = Vec::new();
        escape_rbsp(&raw, &mut escaped);
        assert_eq!(
            escaped,
            [
                0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x01, 0x00, 0x00, 0x03, 0x02, 0x00, 0x00, 0x03,
                0x03, 0x00, 0x00, 0x04,
            ]
        );
        assert!(!escaped
            .windows(3)
            .any(|w| w[0] == 0 && w[1] == 0 && w[2] <= 2));
        assert_eq!(unescape_rbsp(&escaped), raw);

        // timing_info with 31-bit zero run introduces 0x00 0x00 0x03.
        let sps = build_sps_nal(&SpsSpec {
            vui: Some(VuiSpec {
                timing: Some((0x0000_0001, 0x0000_0002, false)),
                ..VuiSpec::default()
            }),
            ..SpsSpec::default()
        });
        assert!(
            sps[1..].windows(3).any(|w| w == [0, 0, 3]),
            "test fixture should contain emulation-prevention bytes"
        );
        let patched = h264_low_latency_sps(&sps);
        assert!(matches!(patched, Cow::Owned(_)));
        assert!(!patched[1..]
            .windows(3)
            .any(|w| w[0] == 0 && w[1] == 0 && w[2] <= 2));
        assert_eq!(h264_sps_max_num_reorder_frames(&patched), Some(0));
    }

    #[test]
    fn low_latency_sps_leaves_other_and_truncated_input_alone() {
        let pps = [0x28, 0xce, 0x3c, 0x80];
        assert!(matches!(h264_low_latency_sps(&pps), Cow::Borrowed(_)));
        assert_eq!(h264_sps_max_num_reorder_frames(&pps), None);

        let patched_vt = h264_low_latency_sps(&VIDEOTOOLBOX_SPS).into_owned();
        for sps in [
            VIDEOTOOLBOX_SPS.as_slice(),
            VT_CB_BT709_SPS.as_slice(),
            VT_CH_BT709_SPS.as_slice(),
            patched_vt.as_slice(),
        ] {
            for len in 0..sps.len() {
                let prefix = &sps[..len];
                assert!(
                    matches!(h264_low_latency_sps(prefix), Cow::Borrowed(_)),
                    "prefix len {len}/{} must stay borrowed",
                    sps.len()
                );
                assert_eq!(
                    h264_sps_max_num_reorder_frames(prefix),
                    None,
                    "prefix len {len}/{} must return None",
                    sps.len()
                );
            }
        }
    }

    #[test]
    fn hevc_irap_detection() {
        // IDR_W_RADL = 19 -> header byte 19 << 1 = 0x26.
        let data = [0, 0, 0, 1, 0x40, 1, 0, 0, 0, 1, 0x26, 1, 0xaa];
        assert!(is_keyframe(VideoCodec::Hevc, &data));
        let data = [0, 0, 0, 1, 0x02, 1, 0xaa];
        assert!(!is_keyframe(VideoCodec::Hevc, &data));
    }

    #[test]
    fn av1_sequence_header_detection() {
        // temporal delimiter (type 2, size 0), sequence header (type 1, size 1).
        let data = [0x12, 0x00, 0x0a, 0x01, 0x00];
        assert!(av1_has_sequence_header(&data));
        assert!(!av1_has_sequence_header(&[0x12, 0x00]));
    }
}
