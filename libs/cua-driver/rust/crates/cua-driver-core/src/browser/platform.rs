// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The few facts about browsers that only the operating system knows.

use super::refusal::BrowserRefusal;
use super::types::{BrowserProcess, BrowserProduct, NativeWindow, ProcessFingerprint};
use crate::process::ManagedChild;
use async_trait::async_trait;
use std::path::PathBuf;
use std::process::Command;

/// A browser the driver started. Dropping it ends the browser.
pub trait BrowserChild: Send {
    /// How the process failed, or `None` while it runs. A launcher that
    /// handed off to another process and exited cleanly has not failed.
    fn failure(&mut self) -> Option<String>;
    /// The browser runs as `pid`, which is not the started process when that
    /// one handed over to another.
    fn ran_as(&mut self, _pid: i64) {}
    /// Ask the browser to exit, then wait briefly so it can save its profile.
    fn close(&mut self) {}
}

impl BrowserChild for ManagedChild {
    fn failure(&mut self) -> Option<String> {
        match self.try_wait() {
            Ok(None) => None,
            Ok(Some(status)) => Some(status.to_string()),
            Err(error) => Some(error.to_string()),
        }
    }

    #[cfg(unix)]
    fn close(&mut self) {
        // SAFETY: the child is unreaped, so its pid is still its own.
        unsafe { libc::kill(self.id() as i32, libc::SIGTERM) };
        for _ in 0..100 {
            if self.failure().is_some() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

#[async_trait]
pub trait BrowserPlatform: Send + Sync {
    /// System-wide Chromium installations, preferred first.
    fn executables(&self) -> Vec<PathBuf>;

    /// The profile directory a product uses unless its command line names one.
    fn default_profile(&self, product: BrowserProduct) -> Option<PathBuf>;

    async fn process(&self, pid: i64) -> Result<BrowserProcess, BrowserRefusal>;

    async fn process_fingerprint(&self, pid: i64) -> Result<ProcessFingerprint, BrowserRefusal>;

    /// The top-level windows of `pid`.
    async fn windows(&self, pid: i64) -> Result<Vec<NativeWindow>, BrowserRefusal>;

    /// Loopback TCP ports `pid` listens on.
    async fn listening_ports(&self, pid: i64) -> Vec<u16>;

    /// Start an isolated browser, without activating it where possible.
    fn launch(&self, mut command: Command) -> std::io::Result<Box<dyn BrowserChild>> {
        let owned = ManagedChild::builder().kill_with_owner().reap_on_drop();
        Ok(Box::new(owned.spawn(&mut command)?))
    }

    /// Whether trusted CDP input raises a standalone browser's window.
    fn input_activates(&self) -> bool {
        false
    }

    /// Whether the browser's own remote-debugging prompt would come up in
    /// front of the app the user is working in.
    fn prompt_activates(&self, _pid: i64) -> bool {
        false
    }
}
