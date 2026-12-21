// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaptureSource {
    Window,
    Screen { occluded: bool },
}

impl CaptureSource {
    pub(crate) fn occluded(self) -> bool {
        matches!(self, Self::Screen { occluded: true })
    }

    pub(crate) fn composited(self) -> bool {
        matches!(self, Self::Screen { .. })
    }
}
