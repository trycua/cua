// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A `WriteFile` call to another user's file helper (see [`super::runas`]).
//!
//! The helper publishes the file when the request stream ends, so the stream
//! may end only when the whole file was sent. A stream built directly on a
//! channel ends whenever its sender is dropped, which also happens when the
//! uploader disconnects: the helper then replaced the destination with the
//! part it had. Here the stream ends only after [`RelayedWrite::finish`].
//! Dropping a [`RelayedWrite`] cancels the call, and the helper discards the
//! partial file.

use std::pin::Pin;
use std::task::{Context, Poll};

use cua_proto::env::v1::filesystem_service_client::FilesystemServiceClient;
use cua_proto::env::v1::write_file_request::Message;
use cua_proto::env::v1::{WriteFileHeader, WriteFileRequest, WriteFileResponse};
use futures_util::Stream;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tonic::transport::Channel;
use tonic::{Response, Status};

enum Part {
    Message(WriteFileRequest),
    /// The file is complete.
    End,
}

/// The request stream. Pending, not ended, when the sender is gone.
struct Parts {
    rx: mpsc::Receiver<Part>,
    ended: bool,
}

impl Stream for Parts {
    type Item = WriteFileRequest;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.ended {
            return Poll::Ready(None);
        }
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(Part::Message(message))) => Poll::Ready(Some(message)),
            Poll::Ready(Some(Part::End)) => {
                self.ended = true;
                Poll::Ready(None)
            }
            // Dropped unfinished: the call is being cancelled.
            Poll::Ready(None) | Poll::Pending => Poll::Pending,
        }
    }
}

/// An in-progress write in a helper.
pub struct RelayedWrite {
    tx: mpsc::Sender<Part>,
    call: JoinHandle<Result<Response<WriteFileResponse>, Status>>,
}

impl Drop for RelayedWrite {
    fn drop(&mut self) {
        self.call.abort();
    }
}

fn gone() -> Status {
    crate::error::internal("file helper is gone")
}

impl RelayedWrite {
    /// Starts the call. The header's path is absolute and its `run_as` empty.
    pub async fn start(
        mut client: FilesystemServiceClient<Channel>,
        header: WriteFileHeader,
    ) -> Result<Self, Status> {
        let (tx, rx) = mpsc::channel(8);
        let call = tokio::spawn(async move { client.write_file(Parts { rx, ended: false }).await });
        let mut write = Self { tx, call };
        write
            .send(WriteFileRequest {
                message: Some(Message::Header(header)),
            })
            .await?;
        Ok(write)
    }

    /// Relays one message. Fails with the helper's status if it ended the
    /// call; the write is over then.
    pub async fn send(&mut self, message: WriteFileRequest) -> Result<(), Status> {
        if self.tx.send(Part::Message(message)).await.is_ok() {
            return Ok(());
        }
        Err(self.ended().await)
    }

    /// Waits for the helper to end the call before the file is complete, and
    /// says why it did. Nothing may be called after it returned.
    pub async fn ended(&mut self) -> Status {
        match (&mut self.call).await {
            Ok(Err(status)) => status,
            Ok(Ok(_)) | Err(_) => gone(),
        }
    }

    /// Ends the stream, so the helper verifies and publishes the file.
    pub async fn finish(mut self) -> Result<Response<WriteFileResponse>, Status> {
        // A failed send means the call already ended: its result says why.
        let _ = self.tx.send(Part::End).await;
        (&mut self.call).await.unwrap_or_else(|_| Err(gone()))
    }
}
