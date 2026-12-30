// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The two SPA pods a video capture stream exchanges with PipeWire: the
//! `SPA_PARAM_EnumFormat` it offers and the `SPA_PARAM_Format` it is answered.
//!
//! A pod is a body size and a type, both `u32`, then the body, padded with
//! zeroes to 8 bytes. Everything is in native byte order. The bodies used here
//! (`spa/pod/pod.h`):
//!
//! | type                  | body                                             |
//! |-----------------------|--------------------------------------------------|
//! | `Id`                  | `u32`                                            |
//! | `Rectangle`           | width and height, `u32` each                     |
//! | `Fraction`            | numerator and denominator, `u32` each            |
//! | `Choice`              | kind, flags, the size and type of one value, then the values without padding between them; the first is the default |
//! | `Object`              | object type, parameter id, then the properties: key, flags and a value pod each |

use super::pipewire_abi::spa_pod;

/// `enum spa_type` (`spa/utils/type.h`).
mod spa_type {
    pub(super) const ID: u32 = 3;
    pub(super) const RECTANGLE: u32 = 10;
    pub(super) const FRACTION: u32 = 11;
    pub(super) const OBJECT: u32 = 15;
    pub(super) const CHOICE: u32 = 19;
    pub(super) const OBJECT_FORMAT: u32 = 0x40003;
}

/// `enum spa_choice_type` (`spa/pod/pod.h`).
mod choice {
    pub(super) const NONE: u32 = 0;
    /// The default, then the minimum and the maximum.
    pub(super) const RANGE: u32 = 1;
    /// The default, then every alternative.
    pub(super) const ENUM: u32 = 3;
}

/// `enum spa_format` (`spa/param/format.h`), the keys of a format object.
mod key {
    pub(super) const MEDIA_TYPE: u32 = 1;
    pub(super) const MEDIA_SUBTYPE: u32 = 2;
    pub(super) const VIDEO_FORMAT: u32 = 0x20001;
    pub(super) const VIDEO_SIZE: u32 = 0x20003;
    pub(super) const VIDEO_FRAMERATE: u32 = 0x20004;
}

/// `enum spa_param_type` (`spa/param/param.h`).
pub(crate) const SPA_PARAM_ENUM_FORMAT: u32 = 3;
pub(crate) const SPA_PARAM_FORMAT: u32 = 4;

/// `SPA_MEDIA_TYPE_video` and `SPA_MEDIA_SUBTYPE_raw` (`spa/param/format.h`).
const MEDIA_TYPE_VIDEO: u32 = 2;
const MEDIA_SUBTYPE_RAW: u32 = 1;

/// `enum spa_video_format` (`spa/param/video/raw.h`). A producer may name any
/// of its values; the constants are the packed 32-bit ones offered to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VideoFormat(pub u32);

impl VideoFormat {
    pub const RGBX: Self = Self(7);
    pub const BGRX: Self = Self(8);
    pub const RGBA: Self = Self(11);
    pub const BGRA: Self = Self(12);
}

/// A serialized pod, aligned to 8 bytes as PipeWire requires.
pub(crate) struct PodBuffer(Vec<u64>);

impl PodBuffer {
    pub(crate) fn as_ptr(&self) -> *const spa_pod {
        self.0.as_ptr().cast()
    }
}

/// Appends pods to a buffer of 32-bit words, the unit of every field here.
struct Writer(Vec<u32>);

impl Writer {
    /// One pod, sized once `body` has written its contents.
    fn pod(&mut self, type_: u32, body: impl FnOnce(&mut Self)) {
        let header = self.0.len();
        self.0.extend([0, type_]);
        body(self);
        let words = self.0.len() - header - 2;
        self.0[header] = (words * size_of::<u32>()) as u32;
        if !words.is_multiple_of(2) {
            self.0.push(0);
        }
    }

    fn property(&mut self, key: u32, value: impl FnOnce(&mut Self)) {
        const NO_FLAGS: u32 = 0;
        self.0.extend([key, NO_FLAGS]);
        value(self);
    }

    fn id(&mut self, key: u32, id: u32) {
        self.property(key, |w| w.pod(spa_type::ID, |w| w.0.push(id)));
    }

    /// A choice between `values` of `type_`, each `WORDS` long.
    fn choice<const WORDS: usize>(
        &mut self,
        key: u32,
        kind: u32,
        type_: u32,
        values: &[[u32; WORDS]],
    ) {
        const NO_FLAGS: u32 = 0;
        let size = (WORDS * size_of::<u32>()) as u32;
        self.property(key, |w| {
            w.pod(spa_type::CHOICE, |w| {
                w.0.extend([kind, NO_FLAGS, size, type_]);
                w.0.extend(values.as_flattened());
            })
        });
    }
}

/// A format object for parameter `param` that says raw video and whatever
/// `properties` adds.
fn raw_video(param: u32, properties: impl FnOnce(&mut Writer)) -> PodBuffer {
    let mut writer = Writer(Vec::new());
    writer.pod(spa_type::OBJECT, |w| {
        w.0.extend([spa_type::OBJECT_FORMAT, param]);
        w.id(key::MEDIA_TYPE, MEDIA_TYPE_VIDEO);
        w.id(key::MEDIA_SUBTYPE, MEDIA_SUBTYPE_RAW);
        properties(w);
    });
    let (pairs, []) = writer.0.as_chunks::<2>() else {
        unreachable!("every pod is padded to 8 bytes")
    };
    PodBuffer(pairs.iter().map(|pair| bytes_of(*pair)).collect())
}

/// Two words as they lie in memory.
fn bytes_of([first, second]: [u32; 2]) -> u64 {
    let mut bytes = [0; 8];
    bytes[..4].copy_from_slice(&first.to_ne_bytes());
    bytes[4..].copy_from_slice(&second.to_ne_bytes());
    u64::from_ne_bytes(bytes)
}

/// The formats a capture accepts: any of `formats`, most wanted first, at any
/// size up to 8K and any frame rate.
pub(crate) fn enum_format(formats: &[VideoFormat]) -> PodBuffer {
    let default = formats.first().into_iter();
    let formats: Vec<[u32; 1]> = default.chain(formats).map(|format| [format.0]).collect();
    raw_video(SPA_PARAM_ENUM_FORMAT, |w| {
        w.choice(key::VIDEO_FORMAT, choice::ENUM, spa_type::ID, &formats);
        w.choice(
            key::VIDEO_SIZE,
            choice::RANGE,
            spa_type::RECTANGLE,
            &[[1920, 1080], [1, 1], [7680, 4320]],
        );
        w.choice(
            key::VIDEO_FRAMERATE,
            choice::RANGE,
            spa_type::FRACTION,
            &[[30, 1], [0, 1], [1000, 1]],
        );
    })
}

/// The raw video format a stream settled on. What the producer left out is
/// zero, as in `spa_format_video_raw_parse`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct RawVideo {
    pub format: VideoFormat,
    pub width: u32,
    pub height: u32,
}

impl RawVideo {
    /// Read a format pod, given all of its bytes. `None` when it is not one,
    /// or is not of raw video.
    pub(crate) fn parse(pod: &[u8]) -> Option<Self> {
        let (pod, _) = Pod::split(pod)?;
        let properties = pod.object(spa_type::OBJECT_FORMAT)?;
        let find = |key| properties.clone().find(|(found, _)| *found == key);
        let id = |key| find(key).and_then(|(_, value)| value.value(spa_type::ID));
        if id(key::MEDIA_TYPE) != Some([MEDIA_TYPE_VIDEO])
            || id(key::MEDIA_SUBTYPE) != Some([MEDIA_SUBTYPE_RAW])
        {
            return None;
        }
        let [format] = id(key::VIDEO_FORMAT).unwrap_or_default();
        let [width, height] = find(key::VIDEO_SIZE)
            .and_then(|(_, value)| value.value(spa_type::RECTANGLE))
            .unwrap_or_default();
        Some(Self {
            format: VideoFormat(format),
            width,
            height,
        })
    }

    /// Read the format pod at `param`.
    ///
    /// # Safety
    /// `param` points to a whole pod: a header and the body bytes it counts.
    pub(crate) unsafe fn from_raw(param: *const spa_pod) -> Option<Self> {
        let size = size_of::<spa_pod>() + (*param).size as usize;
        Self::parse(std::slice::from_raw_parts(param.cast(), size))
    }
}

/// A pod found in a buffer that holds all of it.
#[derive(Clone, Copy)]
struct Pod<'a> {
    type_: u32,
    body: &'a [u8],
}

impl<'a> Pod<'a> {
    /// The pod `bytes` starts with, and what follows it and its padding.
    fn split(bytes: &'a [u8]) -> Option<(Self, &'a [u8])> {
        let ([size, type_], rest) = words(bytes)?;
        let size = size as usize;
        let body = rest.get(..size)?;
        // The padding of the last pod in a buffer may be left out.
        let next = rest.get(size.next_multiple_of(8)..).unwrap_or_default();
        Some((Self { type_, body }, next))
    }

    /// The keys and values of an object of type `object`.
    fn object(self, object: u32) -> Option<impl Iterator<Item = (u32, Pod<'a>)> + Clone> {
        let ([type_, _param], mut rest) = words(self.body)?;
        if self.type_ != spa_type::OBJECT || type_ != object {
            return None;
        }
        Some(std::iter::from_fn(move || {
            let ([key, _flags], value) = words(rest)?;
            let (value, next) = Pod::split(value)?;
            rest = next;
            Some((key, value))
        }))
    }

    /// The `WORDS` of a value of type `type_`. A choice counts when it is
    /// settled: only one of the kind "none", whose first value is current.
    fn value<const WORDS: usize>(self, type_: u32) -> Option<[u32; WORDS]> {
        let mut value = self;
        if value.type_ == spa_type::CHOICE {
            let ([kind, _flags], values) = words(value.body)?;
            if kind != choice::NONE {
                return None;
            }
            (value, _) = Pod::split(values)?;
        }
        if value.type_ != type_ {
            return None;
        }
        Some(words(value.body)?.0)
    }
}

/// The first `WORDS` words of `bytes`, and what follows them.
fn words<const WORDS: usize>(bytes: &[u8]) -> Option<([u32; WORDS], &[u8])> {
    let (words, rest) = bytes.split_at_checked(WORDS * size_of::<u32>())?;
    let mut words = words.as_chunks().0.iter();
    let word = std::array::from_fn(|_| words.next().map_or(0, |word| u32::from_ne_bytes(*word)));
    Some((word, rest))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const OFFERED: [VideoFormat; 4] = [
        VideoFormat::BGRX,
        VideoFormat::BGRA,
        VideoFormat::RGBX,
        VideoFormat::RGBA,
    ];

    /// `spa_pod_builder` output for the format offered here, from a C program
    /// built against the PipeWire 1.0.5 headers. Versions 0.3.19 to 1.6.12
    /// write the same words, on x86_64 and aarch64 alike.
    #[rustfmt::skip]
    const ENUM_FORMAT: [u32; 58] = [
        224, 15, 0x40003, 3,
        // Media type and subtype: video, raw.
        1, 0, 4, 3, 2, 0,
        2, 0, 4, 3, 1, 0,
        // Formats: BGRx by default, or BGRx, BGRA, RGBx, RGBA.
        0x20001, 0, 36, 19, 3, 0, 4, 3, 8, 8, 12, 7, 11, 0,
        // Size: 1920x1080 by default, from 1x1 to 7680x4320.
        0x20003, 0, 40, 19, 1, 0, 8, 10, 1920, 1080, 1, 1, 7680, 4320,
        // Frame rate: 30 by default, from 0 to 1000.
        0x20004, 0, 40, 19, 1, 0, 8, 11, 30, 1, 0, 1, 1000, 1,
    ];

    /// The same program's `SPA_PARAM_Format` for 2560x1440 BGRA at a variable
    /// rate up to 60.
    #[rustfmt::skip]
    const FORMAT: [u32; 40] = [
        152, 15, 0x40003, 4,
        1, 0, 4, 3, 2, 0,
        2, 0, 4, 3, 1, 0,
        0x20001, 0, 4, 3, 12, 0,
        0x20003, 0, 8, 10, 2560, 1440,
        0x20004, 0, 8, 11, 0, 1,
        0x20005, 0, 8, 11, 60, 1,
    ];

    fn bytes(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|word| word.to_ne_bytes()).collect()
    }

    fn written(pod: &PodBuffer) -> Vec<u8> {
        pod.0.iter().flat_map(|word| word.to_ne_bytes()).collect()
    }

    /// What a producer answers once a format is settled.
    pub(crate) fn negotiated(format: VideoFormat, width: u32, height: u32) -> PodBuffer {
        raw_video(SPA_PARAM_FORMAT, |w| {
            w.id(key::VIDEO_FORMAT, format.0);
            w.property(key::VIDEO_SIZE, |w| {
                w.pod(spa_type::RECTANGLE, |w| w.0.extend([width, height]));
            });
        })
    }

    #[test]
    fn the_offered_formats_are_the_bytes_the_c_builder_writes() {
        let pod = enum_format(&OFFERED);
        assert_eq!(written(&pod), bytes(&ENUM_FORMAT));
        assert_eq!(pod.as_ptr().align_offset(8), 0);
        // SAFETY: the pointer is to the header of the pod above.
        let header = unsafe { &*pod.as_ptr() };
        assert_eq!((header.size, header.type_), (224, spa_type::OBJECT));
    }

    #[test]
    fn a_format_the_c_builder_wrote_is_read_back() {
        let expected = RawVideo {
            format: VideoFormat::BGRA,
            width: 2560,
            height: 1440,
        };
        assert_eq!(RawVideo::parse(&bytes(&FORMAT)), Some(expected));
        // As a stream receives it: a pointer, with the length in the pod.
        let (pairs, _) = FORMAT.as_chunks::<2>();
        let pod: Vec<u64> = pairs.iter().map(|pair| bytes_of(*pair)).collect();
        // SAFETY: the pointer is to the whole pod above.
        assert_eq!(
            unsafe { RawVideo::from_raw(pod.as_ptr().cast()) },
            Some(expected)
        );
    }

    #[test]
    fn every_offered_format_survives_a_round_trip() {
        for (format, (width, height)) in
            OFFERED
                .into_iter()
                .zip([(1920, 1080), (1, 1), (7680, 4320), (1366, 768)])
        {
            let pod = negotiated(format, width, height);
            assert_eq!(
                RawVideo::parse(&written(&pod)),
                Some(RawVideo {
                    format,
                    width,
                    height
                })
            );
        }
    }

    #[test]
    fn only_a_settled_choice_has_a_value() {
        let format = |kind| {
            raw_video(SPA_PARAM_FORMAT, |w| {
                let formats = [[VideoFormat::RGBA.0], [VideoFormat::BGRX.0]];
                w.choice(key::VIDEO_FORMAT, kind, spa_type::ID, &formats);
                w.choice(key::VIDEO_SIZE, kind, spa_type::RECTANGLE, &[[640, 480]]);
            })
        };
        let settled = RawVideo {
            format: VideoFormat::RGBA,
            width: 640,
            height: 480,
        };
        let read = |kind| RawVideo::parse(&written(&format(kind)));
        assert_eq!(read(choice::NONE), Some(settled));
        assert_eq!(read(choice::ENUM), Some(RawVideo::default()));
        // The offer itself settles nothing either.
        let offer = written(&enum_format(&OFFERED));
        assert_eq!(RawVideo::parse(&offer), Some(RawVideo::default()));
    }

    #[test]
    fn a_format_of_anything_but_raw_video_is_not_read() {
        let patched = |word: usize, value| {
            let mut format = FORMAT;
            format[word] = value;
            RawVideo::parse(&bytes(&format))
        };
        assert!(patched(8, 2).is_some(), "unchanged");
        assert_eq!(patched(1, 14), None, "a struct, not an object");
        assert_eq!(patched(2, 0x40002), None, "the props object");
        assert_eq!(patched(8, 1), None, "audio");
        assert_eq!(patched(14, 0x20002), None, "MJPEG");
        assert_eq!(patched(4, 9), None, "no media type");
        // A value of the wrong type counts as missing.
        let no_size = patched(25, spa_type::FRACTION).unwrap();
        assert_eq!((no_size.width, no_size.height), (0, 0));
        assert_eq!(no_size.format, VideoFormat::BGRA);
    }

    #[test]
    fn a_pod_cut_short_or_with_a_wrong_size_is_never_read_past_its_end() {
        let format = bytes(&FORMAT);
        for end in 0..format.len() {
            assert_eq!(RawVideo::parse(&format[..end]), None, "{end} bytes");
        }
        // Every size field in turn claims more than there is.
        for word in [0, 6, 12, 18, 24, 30, 36] {
            for size in [u32::MAX, u32::MAX - 7, 4096] {
                let mut format = FORMAT;
                format[word] = size;
                let read = RawVideo::parse(&bytes(&format));
                assert!(
                    word > 12 || read.is_none(),
                    "size {size} at word {word}: {read:?}"
                );
            }
        }
        // Too small for its own type, which also misplaces what follows.
        let mut format = FORMAT;
        format[18] = 0;
        let read = RawVideo::parse(&bytes(&format));
        assert_eq!(read, Some(RawVideo::default()));
    }
}
