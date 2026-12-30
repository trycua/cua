// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! ScreenCaptureKit supplies SCStreamFrameInfoStatus as an NSNumber.
//! screencapturekit 8.0.1's Swift bridge tries to cast it directly to the
//! enum, which yields nil even for a complete sample. Decode the numeric
//! value as in Apple's "Capturing screen content in macOS" example.

use core_foundation::{
    array::{CFArray, CFArrayRef},
    base::{CFType, TCFType},
    dictionary::CFDictionary,
    number::CFNumber,
    string::{CFString, CFStringRef},
};
use screencapturekit::{cm::SCFrameStatus, prelude::CMSampleBuffer};
use std::ffi::c_void;

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMSampleBufferGetSampleAttachmentsArray(sample: *mut c_void, create: u8) -> CFArrayRef;
}

#[link(name = "ScreenCaptureKit", kind = "framework")]
extern "C" {
    static SCStreamFrameInfoStatus: CFStringRef;
}

type Attachments = CFArray<CFDictionary<CFString, CFType>>;

pub(crate) fn frame_status(sample: &CMSampleBuffer) -> Option<SCFrameStatus> {
    // SAFETY: the sample owns the array throughout this call. CoreMedia
    // returns null or one attachment dictionary per sample, under Get
    // ownership. Never create or mutate attachments on the callback thread.
    let attachments = unsafe {
        let raw = CMSampleBufferGetSampleAttachmentsArray(sample.as_ptr(), 0);
        if raw.is_null() {
            return None;
        }
        Attachments::wrap_under_get_rule(raw)
    };
    status(&attachments)
}

fn status(attachments: &Attachments) -> Option<SCFrameStatus> {
    let first = attachments.get(0)?;
    // SAFETY: public, immutable CFString constant on every supported macOS.
    let value = first.find(unsafe { SCStreamFrameInfoStatus })?;
    SCFrameStatus::from_raw(value.downcast::<CFNumber>()?.to_i32()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_numeric_screen_frame_attachments_without_guessing_unknown_status() {
        let key = unsafe { CFString::wrap_under_get_rule(SCStreamFrameInfoStatus) };
        let decode = |value| {
            let frame = CFDictionary::from_CFType_pairs(&[(key.clone(), value)]);
            status(&CFArray::from_CFTypes(&[frame]))
        };
        assert_eq!(status(&CFArray::from_CFTypes(&[])), None);
        assert_eq!(decode(CFString::new("0").as_CFType()), None);
        assert_eq!(decode(CFNumber::from(99).as_CFType()), None);
        for (raw, expected) in [
            (0, SCFrameStatus::Complete),
            (1, SCFrameStatus::Idle),
            (2, SCFrameStatus::Blank),
            (3, SCFrameStatus::Suspended),
            (4, SCFrameStatus::Started),
            (5, SCFrameStatus::Stopped),
        ] {
            assert_eq!(decode(CFNumber::from(raw).as_CFType()), Some(expected));
        }
    }
}
