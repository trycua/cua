// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

/// Whose Windows token the driver uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenOwner {
    /// The standalone `cua-driver serve`.
    Daemon,
    /// Bare `cua-driver mcp`, a private worker, or an in-process SDK host.
    DirectRuntime,
    /// A host that embeds the driver. The environment can claim this, which
    /// is why it only ever lowers what the answer says.
    Embedded,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WindowsPermissions {
    /// The integrity level's RID, if the token could be read.
    pub integrity: Option<u32>,
    pub owner: TokenOwner,
    pub host_bundle_id: Option<String>,
    pub pid: u32,
    pub parent_pid: Option<u32>,
    pub session_id: Option<u32>,
    pub executable: String,
}
