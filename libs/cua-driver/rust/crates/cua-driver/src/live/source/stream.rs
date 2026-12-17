// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Blocking native stream ownership. Never move a capture object between
//! threads or let a stuck native completion block a model turn indefinitely.

use anyhow::{Context, Result};
use std::sync::mpsc;
use std::time::Duration;
use tokio::sync::{oneshot, watch, Semaphore};

#[cfg(target_os = "macos")]
use platform_macos::capture::live as platform;
#[cfg(target_os = "windows")]
use platform_windows::wgc::live as platform;

pub(super) const NAME: &str = platform::Surface::NAME;

// A stalled native completion must not accumulate workers or subscriptions.
static OWNER: Semaphore = Semaphore::const_new(1);

// Only a hint for deciding whether to retire a working sampled camera.
// Every actual subscription must still acquire and hold the permit.
pub(super) fn worker_available() -> bool {
    OWNER.available_permits() != 0
}

async fn acquire_owner(owner: &Semaphore) -> Result<tokio::sync::SemaphorePermit<'_>> {
    // Camera::close stops the async publisher. Its native worker still has
    // to close the frame pool and release COM objects on its own thread.
    // Allow a short handoff without queuing threads behind a hung provider.
    Ok(
        tokio::time::timeout(Duration::from_millis(250), owner.acquire())
            .await
            .context("previous capture worker is still busy")??,
    )
}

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
        let owner = acquire_owner(&OWNER).await?;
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
                let _owner = owner;
                let mut surface = match platform::subscribe(pid, window, paint, stop, &ready) {
                    Ok(surface) => surface,
                    Err(error) => {
                        eprintln!("cua-driver live: {NAME} subscription failed: {error:#}");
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_window_switch_allows_native_teardown_but_bounds_a_stuck_worker() {
        use super::super::Media;
        let owner = &OWNER;
        let old = owner.try_acquire().unwrap();
        let pending = Media::RetryOnce;
        assert!(!pending.retry_ready());
        let release = async {
            tokio::task::yield_now().await;
            drop(old);
        };
        let (next, ()) = tokio::join!(acquire_owner(owner), release);
        let next = next.unwrap();
        assert_eq!(
            acquire_owner(owner).await.unwrap_err().to_string(),
            "previous capture worker is still busy"
        );
        assert!(!pending.retry_ready());
        drop(next);
        assert!(pending.retry_ready());
        assert!(!Media::Off.retry_ready());
        assert!(!Media::Running.retry_ready());
    }
}
