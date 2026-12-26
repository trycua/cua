// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A platform for recorder tests: a 2x2 white window and an accessibility
//! walk supplied by the test. It resolves no elements.

use std::sync::Arc;
use std::time::Duration;

use cua_driver_core::image_utils::{encode_rgba_to_png, CapturedImage};
use cua_driver_core::recording::{EvidenceSource, RecordingSession, StateCaptureBudget};
use serde_json::Value;

type Walk = fn(Option<u64>, Option<i64>, StateCaptureBudget) -> Option<Vec<u8>>;

struct WhiteWindow {
    screenshot_delay: Duration,
    walk: Walk,
}

impl EvidenceSource for WhiteWindow {
    fn screenshot(
        &self,
        _window_id: Option<u64>,
        _pid: Option<i64>,
    ) -> Result<CapturedImage, &'static str> {
        std::thread::sleep(self.screenshot_delay);
        Ok(CapturedImage::Png(
            encode_rgba_to_png(&[255; 16], 2, 2).unwrap(),
        ))
    }

    fn app_state(
        &self,
        window_id: Option<u64>,
        pid: Option<i64>,
        budget: StateCaptureBudget,
    ) -> Option<Vec<u8>> {
        (self.walk)(window_id, pid, budget)
    }

    fn element(
        &self,
        _pid: i64,
        _args: &Value,
        _capture_point: bool,
    ) -> Option<(u64, Option<(f64, f64)>)> {
        None
    }
}

pub fn observe_white_window(recording: &RecordingSession, screenshot_delay: Duration, walk: Walk) {
    recording.observe_with(Arc::new(WhiteWindow {
        screenshot_delay,
        walk,
    }));
}
