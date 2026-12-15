// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Native events are only wakeups. The same SDK permission checks, exact
//! window selection and image transform apply to every frame on every OS.

use anyhow::Result;
use tokio::sync::watch;

#[cfg(all(
    any(target_os = "macos", target_os = "windows"),
    feature = "experimental-live"
))]
mod stream;

pub enum Source {
    #[cfg(all(target_os = "linux", feature = "experimental-live"))]
    X11(Box<platform_linux::input::focus_guard::live::WindowWatch>),
    #[cfg(all(
        any(target_os = "macos", target_os = "windows"),
        feature = "experimental-live"
    ))]
    Surface(stream::WindowWatch),
    Sampled,
}

impl Source {
    /// X11 needs a backing store *before* the very first actor frame.
    /// Never fall back to an unredirected GetImage of an obscured window.
    /// On a native media backend, authorize a display-only read first.
    /// Starting capture can change window decorations, bounds and the
    /// list of windows. Mint the action frame only after startup.
    pub async fn prepare(driver: &super::Driver, window: u64, background: bool) -> Result<Self> {
        driver.target.verify()?;
        let pid = driver.target.pid;
        #[cfg(all(target_os = "linux", feature = "experimental-live"))]
        if platform_linux::desktop::desktop() == platform_linux::desktop::Desktop::X11 {
            use anyhow::Context;
            let feed = platform_linux::input::focus_guard::live::WindowWatch::open(
                pid, window, background,
            )
            .await
            .context(
                "live X11 needs a fully painted, owned window with Composite, Damage and XFixes",
            )?;
            return Ok(Self::X11(Box::new(feed)));
        }
        #[cfg(all(
            any(target_os = "macos", target_os = "windows"),
            feature = "experimental-live"
        ))]
        {
            super::camera::preview(driver, window).await?;
            match stream::WindowWatch::open(pid, window).await {
                Ok(feed) => return Ok(Self::Surface(feed)),
                Err(error) => eprintln!(
                    "cua-driver live: {} unavailable ({error}), sampling instead",
                    stream::NAME
                ),
            }
        }
        let _ = (pid, window, background);
        Ok(Self::Sampled)
    }

    pub fn started_stream(&self) -> bool {
        #[cfg(all(
            any(target_os = "macos", target_os = "windows"),
            feature = "experimental-live"
        ))]
        if matches!(self, Self::Surface(_)) {
            return true;
        }
        false
    }

    pub fn name(&self) -> &'static str {
        match self {
            #[cfg(all(target_os = "linux", feature = "experimental-live"))]
            Self::X11(_) => "XDamage",
            #[cfg(all(
                any(target_os = "macos", target_os = "windows"),
                feature = "experimental-live"
            ))]
            Self::Surface(_) => stream::NAME,
            Self::Sampled => "sampled",
        }
    }

    pub async fn run(self, tx: watch::Sender<u64>) -> Result<()> {
        match self {
            #[cfg(all(target_os = "linux", feature = "experimental-live"))]
            Self::X11(feed) => feed.run(tx).await,
            #[cfg(all(
                any(target_os = "macos", target_os = "windows"),
                feature = "experimental-live"
            ))]
            Self::Surface(feed) => feed.run(tx).await,
            Self::Sampled => {
                tx.closed().await;
                Ok(())
            }
        }
    }
}
