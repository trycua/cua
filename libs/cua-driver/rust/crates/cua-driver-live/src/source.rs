// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Native events are only wakeups. The same SDK permission checks, exact
//! window selection and image transform apply to every frame on every OS.

use anyhow::Result;
use std::{future::Future, pin::Pin};
use tokio::sync::watch;

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod stream;

/// Native media startup can change the window stack. A timed-out stream
/// may be restarted once, only between the old plan and the next view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Media {
    Off,
    Running,
    RetryOnce,
}

impl Media {
    /// A timed-out native call can still own the worker. Keep sampling until
    /// it relinquishes the permit, without spending the retry on a busy slot.
    pub fn retry_ready(self) -> bool {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        if !stream::worker_available() {
            return false;
        }
        self == Self::RetryOnce
    }
}

#[cfg(any(target_os = "macos", target_os = "windows", test))]
fn fallback(error: &anyhow::Error, retry: bool) -> Media {
    if !retry && error.is::<tokio::time::error::Elapsed>() {
        Media::RetryOnce
    } else {
        Media::Off
    }
}

/// A window's event watch. `run` raises `changes` until the window or its
/// stream goes away. A sampled source never raises it.
pub struct Source {
    pub name: &'static str,
    pub media: Media,
    pub changes: watch::Receiver<u64>,
    pub run: Pin<Box<dyn Future<Output = ()> + Send>>,
}

impl Source {
    /// X11 needs a backing store *before* the very first actor frame.
    /// Never fall back to an unredirected GetImage of an obscured window.
    /// On a native media backend, authorize a display-only read first.
    /// Starting capture can change window decorations, bounds and the
    /// list of windows. Mint the action frame only after startup.
    pub async fn prepare(driver: &super::Driver, window: u64, retry: bool) -> Result<Self> {
        driver.target.verify()?;
        let pid = driver.target.pid;
        let (pulse, changes) = cua_driver_core::desktop_state::desktop().surface(window);
        #[cfg(target_os = "linux")]
        if platform_linux::desktop::desktop() == platform_linux::desktop::Desktop::X11 {
            use anyhow::Context;
            use platform_linux::input::focus_guard::live::WindowWatch;
            let feed = WindowWatch::open(pid, window).await.context(
                "live X11 needs a fully painted, owned window with Composite, Damage and XFixes",
            )?;
            return Ok(Self {
                name: "XDamage",
                media: Media::Off,
                changes,
                run: Box::pin(async move {
                    let _ = feed.run(pulse).await;
                }),
            });
        }
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        let media = {
            let mut changes = changes.clone();
            super::camera::authorize_preview(driver, window, &mut changes).await?;
            match stream::WindowWatch::open(pid, window, pulse.clone(), &mut changes).await {
                Ok(feed) => {
                    return Ok(Self {
                        name: stream::NAME,
                        media: Media::Running,
                        changes,
                        run: Box::pin(async move {
                            feed.run().await;
                        }),
                    })
                }
                Err(error) => {
                    eprintln!(
                        "cua-driver live: {} unavailable ({error}), sampling instead",
                        stream::NAME
                    );
                    fallback(&error, retry)
                }
            }
        };
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let media = Media::Off;
        let _ = (pid, window, retry);
        Ok(Self {
            name: "sampled",
            media,
            changes,
            run: Box::pin(async move { pulse.closed().await }),
        })
    }

    pub fn sampled(&self) -> bool {
        self.name == "sampled"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn retry_only_a_first_timeout_and_never_an_unsupported_surface() {
        let elapsed = tokio::time::timeout(std::time::Duration::ZERO, std::future::pending::<()>())
            .await
            .unwrap_err();
        let timeout = anyhow::Error::new(elapsed).context("start timed out");
        assert_eq!(fallback(&timeout, false), Media::RetryOnce);
        assert_eq!(fallback(&timeout, true), Media::Off);
        assert_eq!(
            fallback(&anyhow::anyhow!("unsupported window"), false),
            Media::Off
        );
    }
}
