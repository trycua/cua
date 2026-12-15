// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Blocking native stream ownership. Never move a capture object between
//! threads or let a stuck native completion block a model turn indefinitely.

use anyhow::{Context, Result};
use std::sync::{mpsc, Mutex};
use std::time::Duration;
use tokio::sync::{oneshot, watch};

#[cfg(target_os = "macos")]
use platform_macos::capture::live as platform;
#[cfg(target_os = "windows")]
use platform_windows::wgc::live as platform;

pub(super) const NAME: &str = platform::Surface::NAME;

// A stalled native completion must not accumulate workers or subscriptions.
static OWNER: Mutex<()> = Mutex::new(());

pub struct WindowWatch {
    stop: mpsc::SyncSender<()>,
    frames: watch::Receiver<u64>,
}

impl Drop for WindowWatch {
    fn drop(&mut self) {
        let _ = self.stop.try_send(());
    }
}

impl WindowWatch {
    pub async fn open(pid: u32, window: u64) -> Result<Self> {
        let (stop, exit) = mpsc::sync_channel(1);
        let (paint, frames) = watch::channel(0);
        let (ready, start) = oneshot::channel();
        let mut worker = Self {
            stop: stop.clone(),
            frames,
        };
        std::thread::Builder::new()
            .name("cua-live-window".into())
            .spawn(move || {
                let Ok(_owner) = OWNER.try_lock() else {
                    eprintln!("cua-driver live: {NAME} worker is still busy");
                    return;
                };
                let mut surface = match platform::subscribe(pid, window, paint, stop, &ready) {
                    Ok(surface) => surface,
                    Err(error) => {
                        eprintln!("cua-driver live: {NAME} subscription failed: {error}");
                        return;
                    }
                };
                if ready.send(()).is_ok() {
                    while let Err(mpsc::RecvTimeoutError::Timeout) =
                        exit.recv_timeout(platform::Surface::PERIOD)
                    {
                        if !surface.tick() {
                            break;
                        }
                    }
                }
                // Drop on the owner thread, including after cancellation
                // during native startup. The next session can then acquire it.
            })?;
        // A successful start is insufficient on some virtual displays. Do
        // not advertise a native feed until at least one frame has arrived.
        tokio::time::timeout(Duration::from_secs(3), start)
            .await
            .context("start timed out")?
            .context("worker exited during startup")?;
        tokio::time::timeout(Duration::from_secs(2), worker.frames.changed())
            .await
            .context("no usable frame arrived")?
            .context("stream ended before the first frame")?;
        Ok(worker)
    }

    pub async fn run(mut self, pulse: watch::Sender<u64>) -> Result<()> {
        pulse.send_replace(*self.frames.borrow_and_update());
        loop {
            tokio::select! {
                _ = pulse.closed() => return Ok(()),
                change = self.frames.changed() => {
                    change?;
                    pulse.send_replace(*self.frames.borrow_and_update());
                }
            }
        }
    }
}
