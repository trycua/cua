// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One display observation for geometry, input, capture and admission. The
//! revision includes the placement and mode of each named output. Neither
//! announcement order nor window positions are part of that revision.

pub(crate) mod space;
#[cfg(target_os = "linux")]
pub(crate) use snapshot::*;
#[cfg(target_os = "linux")]
mod frame;
#[cfg(target_os = "linux")]
mod snapshot;
#[cfg(target_os = "linux")]
mod x11;

#[cfg(target_os = "linux")]
pub(crate) use frame::{bounding_box, valid_dimensions, DesktopFrame, FrameOutput};
