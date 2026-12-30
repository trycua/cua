// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::{os::Refusal, CaptureFilter};

/// FindWindowEx walks the full Z-order, including immersive flyouts that
/// EnumWindows skips. Require its desktop subsequence to agree with
/// EnumWindows. Sorting by HWND or appending flyouts would lose occlusion.
pub(crate) fn front_to_back(desktop: &[u64], all: Vec<u64>) -> Result<Vec<u64>, Refusal> {
    let mut remaining = all.iter();
    if !desktop.iter().all(|id| remaining.any(|next| next == id)) {
        return Err(CaptureFilter::unavailable(
            "Cannot verify the stacking order of visible windows",
        ));
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::{
        accessibility::Frame, capture_filter::CaptureWindow, image_utils::RgbaFrame,
    };

    #[test]
    fn missing_or_restacked_desktop_handles_fail_closed() {
        assert!(front_to_back(&[30, 10], vec![30, 20]).is_err());
        assert!(front_to_back(&[30, 10], vec![10, 20, 30]).is_err());
    }

    #[test]
    fn immersive_flyouts_keep_their_place_between_desktop_windows() {
        let handles = front_to_back(&[30, 10, 20], vec![30, 5, 10, 20]).unwrap();
        let mut stack: Vec<_> = handles
            .into_iter()
            .map(|id| CaptureWindow {
                id,
                pid: Some(id as u32),
                identifiers: vec![],
                bounds: match id {
                    30 => Frame::Pixels(4, 0, 4, 1),
                    5 => Frame::Pixels(2, 0, 4, 1),
                    10 => Frame::Pixels(0, 0, 6, 1),
                    20 => Frame::Pixels(0, 0, 8, 1),
                    _ => unreachable!(),
                },
            })
            .collect();
        // A selected HWND can also belong to an excluded hosted app.
        stack.insert(
            1,
            CaptureWindow {
                pid: Some(31),
                ..stack[0].clone()
            },
        );
        for (include_window_ids, exclude_pids, expected) in [
            (vec![30], vec![], vec![4, 5, 6, 7]),
            (vec![10], vec![], vec![0, 1]),
            (vec![10, 30], vec![], vec![0, 1, 4, 5, 6, 7]),
            (vec![10, 30], vec![5], vec![0, 1, 6, 7]),
            (vec![10, 30], vec![31], vec![0, 1]),
            (vec![30], vec![20], vec![]),
        ] {
            let filter = CaptureFilter {
                include_window_ids,
                exclude_pids,
                ..Default::default()
            };
            let mut image = RgbaFrame::from_bgra(vec![255; 32], 8, 1).unwrap();
            filter
                .mask_stable(&mut image, Frame::Pixels(0, 0, 8, 1), &stack, &stack)
                .unwrap();
            let visible: Vec<_> = (0..8)
                .filter(|&x| image.rgba_at(x, 0) == [255; 4])
                .collect();
            assert_eq!(visible, expected, "{filter:?}");
        }
    }
}
