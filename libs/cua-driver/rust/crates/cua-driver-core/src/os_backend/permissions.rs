// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What the OS lets the driver do, as each OS can say it.

mod linux;
mod macos;
mod windows;
pub use linux::*;
pub use macos::*;
pub use windows::*;

use crate::tool_args::ArgsExt;
use serde_json::Value;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PermissionRequest {
    /// Show the OS prompt for what is missing.
    pub prompt: bool,
    /// Take a real frame to see whether capture works. It can prompt.
    pub probe_capture: bool,
}

impl PermissionRequest {
    pub(crate) fn parse(args: &Value) -> Self {
        Self {
            prompt: args.bool_or("prompt", false),
            probe_capture: args.bool_or("probe_direct_capture", true),
        }
    }
}

#[derive(Debug)]
pub enum PermissionReport {
    Linux(Box<LinuxPermissions>),
    Macos(Box<MacPermissions>),
    Windows(Box<WindowsPermissions>),
}
