// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Native events are only wakeups. The same SDK permission checks, exact
//! window selection and image transform apply to every frame on every OS.

use anyhow::Result;
use std::{future::Future, pin::Pin};
use tokio::sync::watch;

#[cfg(all(
    any(target_os = "macos", target_os = "windows"),
    feature = "experimental-live"
))]
mod stream;

/// A window's event watch. `run` raises `changes` until the window or its
/// stream goes away. A sampled source never raises it.
pub struct Source {
    pub name: &'static str,
    /// A native media stream, whose startup can move windows.
    pub native: bool,
    pub changes: watch::Receiver<u64>,
    pub run: Pin<Box<dyn Future<Output = ()> + Send>>,
}

impl Source {
    /// X11 needs a backing store *before* the very first actor frame.
    /// Never fall back to an unredirected GetImage of an obscured window.
    /// On a native media backend, authorize a display-only read first.
    /// Starting capture can change window decorations, bounds and the
    /// list of windows. Mint the action frame only after startup.
    pub async fn prepare(driver: &super::Driver, window: u64) -> Result<Self> {
        driver.target.verify()?;
        let pid = driver.target.pid;
        let (pulse, changes) = watch::channel(0);
        #[cfg(all(target_os = "linux", feature = "experimental-live"))]
        if platform_linux::desktop::desktop() == platform_linux::desktop::Desktop::X11 {
            use anyhow::Context;
            use platform_linux::input::focus_guard::live::WindowWatch;
            let feed = WindowWatch::open(pid, window).await.context(
                "live X11 needs a fully painted, owned window with Composite, Damage and XFixes",
            )?;
            return Ok(Self {
                name: "XDamage",
                native: false,
                changes,
                run: Box::pin(async move {
                    let _ = feed.run(pulse).await;
                }),
            });
        }
        #[cfg(all(
            any(target_os = "macos", target_os = "windows"),
            feature = "experimental-live"
        ))]
        {
            super::camera::preview(driver, window).await?;
            match stream::WindowWatch::open(pid, window).await {
                Ok(feed) => {
                    return Ok(Self {
                        name: stream::NAME,
                        native: true,
                        changes,
                        run: Box::pin(async move {
                            let _ = feed.run(pulse).await;
                        }),
                    })
                }
                Err(error) => eprintln!(
                    "cua-driver live: {} unavailable ({error}), sampling instead",
                    stream::NAME
                ),
            }
        }
        let _ = (pid, window);
        Ok(Self {
            name: "sampled",
            native: false,
            changes,
            run: Box::pin(async move { pulse.closed().await }),
        })
    }

    pub fn sampled(&self) -> bool {
        self.name == "sampled"
    }
}
