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
    /// This stage does not read any pixels.
    pub async fn prepare(pid: u32, window: u64, background: bool) -> Result<Self> {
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
        let _ = (pid, window, background);
        Ok(Self::Sampled)
    }

    /// Only start a native media stream after the first authorized SDK capture.
    pub async fn activate(self, pid: u32, window: u64) -> Self {
        #[cfg(all(
            any(target_os = "macos", target_os = "windows"),
            feature = "experimental-live"
        ))]
        match stream::WindowWatch::open(pid, window).await {
            Ok(feed) => return Self::Surface(feed),
            Err(error) => eprintln!(
                "cua-driver live: {} unavailable ({error}), sampling instead",
                stream::NAME
            ),
        }
        let _ = (pid, window);
        self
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
