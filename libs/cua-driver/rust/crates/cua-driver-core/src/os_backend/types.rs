// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a call is aimed at.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Pid(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WindowId(pub u64);

/// One window of one process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WindowTarget {
    pub pid: Pid,
    pub window: WindowId,
}

impl WindowTarget {
    pub const fn new(pid: u32, window: u64) -> Self {
        Self {
            pid: Pid(pid),
            window: WindowId(window),
        }
    }

    /// The key [`crate::observations::Observations`] files a window under.
    pub(crate) fn key(self) -> (i32, u64) {
        (self.pid.0 as i32, self.window.0)
    }
}
