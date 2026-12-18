// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Keep blocking writes off the live actor and its cancellation path.

use anyhow::{Context, Result};
use std::io::{self, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

// A client can ask for a multi-megabyte preview and then stop reading.
// Never block the actor's cancellation path on the OS pipe. Only this
// actor enqueues lines. Bound both small bursts and outstanding image
// bytes, allowing one large replay to cross the high-water mark.
const HIGH_WATER: usize = 8 * 1024 * 1024;

pub(super) struct Output {
    lines: mpsc::Sender<Vec<u8>>,
    pending: Arc<AtomicUsize>,
    drained: oneshot::Receiver<io::Result<()>>,
}

impl Output {
    pub(super) fn open(mut writer: impl Write + Send + 'static) -> Result<Self> {
        let (lines, mut rx) = mpsc::channel::<Vec<u8>>(16);
        let (done, drained) = oneshot::channel();
        let pending = Arc::new(AtomicUsize::new(0));
        let count = pending.clone();
        std::thread::Builder::new()
            .name("cua-live-output".into())
            .spawn(move || {
                let mut write = || -> io::Result<()> {
                    while let Some(line) = rx.blocking_recv() {
                        if done.is_closed() {
                            break;
                        }
                        writer.write_all(&line)?;
                        writer.flush()?;
                        count.fetch_sub(line.len(), Ordering::Release);
                    }
                    Ok(())
                };
                let result = write();
                let _ = done.send(result);
            })?;
        Ok(Self {
            lines,
            pending,
            drained,
        })
    }

    pub(super) fn open_async(mut writer: impl AsyncWrite + Unpin + Send + 'static) -> Self {
        let (lines, mut rx) = mpsc::channel::<Vec<u8>>(16);
        let (done, drained) = oneshot::channel();
        let pending = Arc::new(AtomicUsize::new(0));
        let count = pending.clone();
        tokio::spawn(async move {
            let result: io::Result<()> = async {
                while let Some(line) = rx.recv().await {
                    if done.is_closed() {
                        break;
                    }
                    writer.write_all(&line).await?;
                    writer.flush().await?;
                    count.fetch_sub(line.len(), Ordering::Release);
                }
                Ok(())
            }
            .await;
            let _ = done.send(result);
        });
        Self {
            lines,
            pending,
            drained,
        }
    }

    pub(super) fn send(&self, reply: impl serde::Serialize) -> Result<()> {
        let slot = self
            .lines
            .try_reserve()
            .context("live output stalled or closed")?;
        let mut line = serde_json::to_vec(&reply)?;
        line.push(b'\n');
        // One legitimate replay may exceed the limit. Keep room for
        // notifications and Stop receipts behind it, but refuse more large replies.
        anyhow::ensure!(
            line.len() <= 64 * 1024 || self.pending.load(Ordering::Acquire) < HIGH_WATER,
            "live output stalled"
        );
        self.pending.fetch_add(line.len(), Ordering::Relaxed);
        slot.send(line);
        Ok(())
    }

    pub(super) async fn closed(&self) {
        self.lines.closed().await;
    }

    pub(super) async fn finish(self) -> Result<()> {
        drop(self.lines);
        let result = tokio::time::timeout(Duration::from_secs(2), self.drained)
            .await
            .context("live output did not drain")?
            .context("live writer stopped")?;
        result.map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_full_pipe_cannot_block_the_actor_or_accumulate_frames() {
        let (mut reader, writer) = io::pipe().unwrap();
        let out = Output::open(writer).unwrap();
        let frame = "x".repeat(HIGH_WATER / 4);
        // Leave the OS pipe full. The actor can still receive Stop, but
        // must not queue an unbounded number of unread multi-MiB replies.
        for _ in 0..4 {
            out.send(&frame).unwrap();
        }
        assert_eq!(
            out.send(&frame).unwrap_err().to_string(),
            "live output stalled"
        );
        out.send("stop").unwrap();
        let drain = std::thread::spawn(move || io::copy(&mut reader, &mut io::sink()).unwrap());
        out.finish().await.unwrap();
        assert_eq!(drain.join().unwrap(), (HIGH_WATER + 12 + 7) as u64);
    }
}
