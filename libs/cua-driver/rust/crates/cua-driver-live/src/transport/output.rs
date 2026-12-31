// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Keep blocking writes off the live actor and its cancellation path.

use super::media::{self, Attachments, Media, Preview, Receipt};
use anyhow::{Context, Result};
use cua_driver_core::ipc::lanes::{FrameWriter, Message, Sequence, TargetEpoch};
use cua_driver_core::protocol::{Response, ResponseBody};
use serde_json::json;
use std::io::{self, Write};
use std::sync::atomic::AtomicU64;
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
const OUTPUT_QUEUE_CAPACITY: usize = 256;

enum Line {
    Ready(Vec<u8>),
    Images(Receipt),
}

impl Line {
    fn size(&self) -> usize {
        match self {
            Self::Ready(bytes) => bytes.len(),
            Self::Images(receipt) => receipt.pending_bytes(),
        }
    }

    fn render(self) -> io::Result<Vec<u8>> {
        match self {
            Self::Ready(bytes) => Ok(bytes),
            Self::Images(receipt) => {
                let Some(value) = receipt.inline() else {
                    return Ok(Vec::new());
                };
                let mut line = serde_json::to_vec(&value)?;
                line.push(b'\n');
                Ok(line)
            }
        }
    }
}

pub(super) struct Raw {
    lines: mpsc::Sender<Line>,
    pending: Arc<AtomicUsize>,
    drained: oneshot::Receiver<io::Result<()>>,
}

impl Raw {
    pub(super) fn open(mut writer: impl Write + Send + 'static) -> Result<Self> {
        let (lines, mut rx) = mpsc::channel::<Line>(OUTPUT_QUEUE_CAPACITY);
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
                        let size = line.size();
                        writer.write_all(&line.render()?)?;
                        writer.flush()?;
                        count.fetch_sub(size, Ordering::Release);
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
        let (lines, mut rx) = mpsc::channel::<Line>(OUTPUT_QUEUE_CAPACITY);
        let (done, drained) = oneshot::channel();
        let pending = Arc::new(AtomicUsize::new(0));
        let count = pending.clone();
        tokio::spawn(async move {
            let mut done = done;
            let run = async {
                while let Some(line) = rx.recv().await {
                    let size = line.size();
                    let bytes = match line {
                        Line::Ready(bytes) => bytes,
                        Line::Images(_) => {
                            tokio::task::spawn_blocking(move || line.render()).await??
                        }
                    };
                    writer.write_all(&bytes).await?;
                    writer.flush().await?;
                    count.fetch_sub(size, Ordering::Release);
                }
                Ok(())
            };
            tokio::select! {
                _ = done.closed() => {},
                result = run => { let _ = done.send(result); }
            }
        });
        Self {
            lines,
            pending,
            drained,
        }
    }

    pub(super) fn send(&self, reply: impl serde::Serialize) -> Result<()> {
        let mut line = serde_json::to_vec(&reply)?;
        line.push(b'\n');
        self.enqueue(Line::Ready(line))
    }

    fn enqueue(&self, line: Line) -> Result<()> {
        let slot = self
            .lines
            .try_reserve()
            .context("live output stalled or closed")?;
        let size = line.size();
        // One legitimate replay may exceed the limit. Keep room for
        // notifications and Stop receipts behind it, but refuse more large replies.
        anyhow::ensure!(
            size <= 64 * 1024 || self.pending.load(Ordering::Acquire) < HIGH_WATER,
            "live output stalled"
        );
        self.pending.fetch_add(size, Ordering::Relaxed);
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

/// The actor never waits on an OS writer or frame conversion. Only the
/// compatibility adapters serialize raw MCP. A single task assigns wire
/// sequence numbers to receipts, notices and ready frame descriptors.
pub(super) enum Output {
    Raw(Raw),
    Stream {
        control: mpsc::Sender<Message>,
        media: Media,
        epoch: AtomicU64,
        drained: oneshot::Receiver<Result<()>>,
    },
}

impl Output {
    pub(super) fn open(writer: impl Write + Send + 'static) -> Result<Self> {
        Ok(Self::Raw(Raw::open(writer)?))
    }

    pub(super) fn open_async(
        mut writer: impl AsyncWrite + Unpin + Send + 'static,
        frames: Option<FrameWriter>,
    ) -> Self {
        let Some(frames) = frames else {
            return Self::Raw(Raw::open_async(writer));
        };
        let (control, mut rx) = mpsc::channel(OUTPUT_QUEUE_CAPACITY);
        let (mut done, drained) = oneshot::channel();
        let media = Media::start(frames, control.clone());
        tokio::spawn(async move {
            let write = async {
                let mut sequence = Sequence::default();
                while let Some(message) = rx.recv().await {
                    writer.write_all(&sequence.encode(message)?).await?;
                    writer.flush().await?;
                }
                Ok(())
            };
            tokio::select! {
                _ = done.closed() => {},
                result = write => { let _ = done.send(result); }
            }
        });
        Self::Stream {
            control,
            media,
            epoch: AtomicU64::new(0),
            drained,
        }
    }

    pub(super) fn epoch(&self, id: u64) {
        if let Self::Stream { epoch, media, .. } = self {
            if epoch.swap(id, Ordering::Relaxed) != id || id == 0 {
                media.preview(None);
            }
        }
    }

    pub(super) fn send(&self, reply: Response) -> Result<()> {
        self.send_with(reply, Attachments::Forwarded)
    }

    pub(super) fn send_with(&self, reply: Response, attachments: Attachments) -> Result<()> {
        if let (Self::Raw(raw), Attachments::Forwarded) = (self, &attachments) {
            return raw.send(reply);
        }
        let mut value = json!({"id":reply.id,"jsonrpc":reply.jsonrpc});
        match reply.body {
            ResponseBody::Result { result } => value["result"] = result,
            ResponseBody::Error { error } => value["error"] = serde_json::to_value(error)?,
        }
        if matches!(attachments, Attachments::Forwarded) && !media::has_images(&mut value) {
            return self.event(Message::Reply(value));
        }
        let receipt = Receipt { value, attachments };
        match self {
            Self::Raw(raw) => raw.enqueue(Line::Images(receipt)),
            Self::Stream { media, epoch, .. } => {
                media.receipt(TargetEpoch(epoch.load(Ordering::Relaxed)), receipt)
            }
        }
    }

    pub(super) fn event(&self, message: Message) -> Result<()> {
        match self {
            Self::Stream { control, .. } => {
                control.try_send(message).context("daemon control stalled")
            }
            Self::Raw(raw) => {
                if let Some(value) = media::to_stdio(message, None, &mut vec![])? {
                    raw.send(value)?;
                }
                Ok(())
            }
        }
    }

    pub(super) fn snapshot(&self, state: Option<super::preview::Snapshot>) -> Result<()> {
        let (Self::Stream { epoch, .. }, Some(state)) = (self, state) else {
            return Ok(());
        };
        let epoch = TargetEpoch(epoch.load(Ordering::Relaxed));
        self.event(Message::Focus {
            epoch,
            window: state.focus,
        })?;
        self.event(Message::Windows {
            epoch,
            modals: state.modals,
            popups: state.popups,
        })?;
        if state.blocked {
            self.event(Message::Interrupted {
                epoch,
                reason: "modal".into(),
            })?;
        }
        Ok(())
    }

    pub(super) fn clear_preview(&self) {
        if let Self::Stream { media, .. } = self {
            media.preview(None);
        }
    }

    pub(super) fn update(&self, update: super::preview::Update) -> Result<()> {
        use super::preview::Update;
        let notice = match update {
            Update::State(state) => return self.snapshot(state),
            Update::Preview(notice) => notice,
        };
        let Some(frame) = notice else {
            self.clear_preview();
            return self.event(Message::Notice(
                json!({"jsonrpc":"2.0","method":"notifications/resources/updated",
                "params":{"uri":super::preview::URI}}),
            ));
        };
        match self {
            Self::Raw(raw) => raw.enqueue(Line::Images(Receipt {
                value: json!({"jsonrpc":"2.0","method":"notifications/cua/frame",
                    "params":{"window":frame.window,"sequence":frame.sequence,
                    "display_only":true,"image":{"type":"image","mimeType":"image/png","data":null}}}),
                attachments: Attachments::Preview(frame.payload),
            })),
            Self::Stream { media, epoch, .. } => {
                media.preview(Some(Preview {
                    epoch: TargetEpoch(epoch.load(Ordering::Relaxed)),
                    frame,
                }));
                Ok(())
            }
        }
    }

    pub(super) async fn closed(&self) {
        match self {
            Self::Raw(raw) => raw.closed().await,
            Self::Stream { control, .. } => control.closed().await,
        }
    }

    pub(super) async fn finish(self) -> Result<()> {
        match self {
            Self::Raw(raw) => raw.finish().await,
            Self::Stream {
                control,
                media,
                drained,
                ..
            } => {
                drop((control, media));
                tokio::time::timeout(Duration::from_secs(2), drained)
                    .await
                    .context("daemon output did not drain")?
                    .context("daemon writer stopped")?
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_full_pipe_cannot_block_the_actor_or_accumulate_frames() {
        let (mut reader, writer) = io::pipe().unwrap();
        let out = Raw::open(writer).unwrap();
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
