// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The report of `check_permissions`. Each OS has its own permissions, so each
//! has its own fields.

mod linux;
mod macos;
mod windows;

use crate::{os_backend::PermissionReport, protocol::ToolResult};

pub fn permissions(report: PermissionReport) -> ToolResult {
    match report {
        PermissionReport::Linux(found) => linux::report(*found),
        PermissionReport::Macos(found) => macos::report(*found),
        PermissionReport::Windows(found) => windows::report(*found),
    }
}
