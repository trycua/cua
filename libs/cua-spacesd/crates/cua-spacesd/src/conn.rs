// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What the legacy listeners share: surviving a failed `accept`, giving up on
//! a peer that stopped reading, and reading packets without losing bytes.

use std::error::Error;
use std::future::Future;
use std::time::Duration;

use cua_media_protocol::WireHeader;
use cua_media_transport::read_packet;
use tokio::io::AsyncRead;
use tokio::sync::mpsc;

/// How long a peer may take to open a connection and authenticate.
#[cfg(not(cua_headless))]
pub(crate) const AUTH_DEADLINE: Duration = Duration::from_secs(10);

/// Pause after a failed `accept`.
pub(crate) const ACCEPT_RETRY: Duration = Duration::from_millis(250);

/// Longest wait for a peer that reads nothing at all.
const SEND_GRACE: Duration = Duration::from_secs(10);
/// The slowest link a large packet is still delivered over.
const SLOWEST_BYTES_PER_SEC: u64 = 64 * 1024;

/// Pauses after a failed `accept`. Running out of file descriptors, or a peer
/// that hung up in the queue, passes; the listener must outlive it, and must
/// not spin meanwhile.
pub async fn accept_failed(listener: &str, error: &std::io::Error) {
    tracing::warn!(listener, %error, "accept failed; retrying");
    tokio::time::sleep(ACCEPT_RETRY).await;
}

/// How long sending `bytes` may take before the peer counts as stalled.
fn send_budget(bytes: usize) -> Duration {
    SEND_GRACE + Duration::from_secs(bytes as u64 / SLOWEST_BYTES_PER_SEC)
}

/// Runs a send of `bytes`, failing when the peer has stopped reading.
pub(crate) async fn send_within<T, E>(
    bytes: usize,
    send: impl Future<Output = Result<T, E>>,
) -> Result<T, Box<dyn Error + Send + Sync>>
where
    E: Into<Box<dyn Error + Send + Sync>>,
{
    match tokio::time::timeout(send_budget(bytes), send).await {
        Ok(sent) => sent.map_err(Into::into),
        Err(_) => Err("the peer stopped reading".into()),
    }
}

pub(crate) enum PacketEvent {
    Packet(WireHeader, Vec<u8>),
    Closed,
    Error(String),
}

/// Reads length-prefixed packets on its own task. `read_packet` is not
/// cancel-safe: polled directly in a `select!`, any other branch that wins
/// drops the bytes already read and the stream never lines up again.
///
/// At most one packet waits here, so a peer that sends faster than it is
/// served is held back by the transport. Dropping the reader ends the task
/// and releases the stream.
pub(crate) struct PacketReader {
    events: mpsc::Receiver<PacketEvent>,
    task: tokio::task::JoinHandle<()>,
}

impl PacketReader {
    pub(crate) fn spawn<R>(mut stream: R) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
    {
        let (sender, events) = mpsc::channel(1);
        let task = tokio::spawn(async move {
            loop {
                let event = match read_packet(&mut stream).await {
                    Ok(Some((header, payload))) => PacketEvent::Packet(header, payload),
                    Ok(None) => PacketEvent::Closed,
                    Err(error) => PacketEvent::Error(error.to_string()),
                };
                let last = !matches!(event, PacketEvent::Packet(..));
                if sender.send(event).await.is_err() || last {
                    break;
                }
            }
        });
        Self { events, task }
    }

    /// The next event. Cancel-safe.
    pub(crate) async fn recv(&mut self) -> PacketEvent {
        self.events.recv().await.unwrap_or(PacketEvent::Closed)
    }
}

impl Drop for PacketReader {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_media_protocol::ClientMessage;
    use cua_media_transport::encode_packet;
    use tokio::io::AsyncWriteExt as _;

    fn packet() -> Vec<u8> {
        encode_packet(
            &WireHeader::Client(ClientMessage::ListWindows {
                on_screen_only: true,
            }),
            &[],
        )
        .unwrap()
    }

    #[tokio::test]
    async fn a_partial_packet_survives_other_wakeups() {
        let (mut writer, reader) = tokio::io::duplex(1024);
        let mut reader = PacketReader::spawn(reader);
        let packet = packet();
        let split = packet.len() / 2;
        writer.write_all(&packet[..split]).await.unwrap();
        tokio::select! {
            biased;
            _ = tokio::task::yield_now() => {}
            _ = reader.recv() => panic!("partial packet must not be emitted"),
        }
        writer.write_all(&packet[split..]).await.unwrap();
        let PacketEvent::Packet(header, payload) = reader.recv().await else {
            panic!("complete packet was not emitted");
        };
        assert_eq!(
            header,
            WireHeader::Client(ClientMessage::ListWindows {
                on_screen_only: true,
            })
        );
        assert!(payload.is_empty());
    }

    /// A peer that floods an unserved connection is held back, not buffered.
    #[tokio::test]
    async fn unserved_packets_are_not_buffered_without_limit() {
        let packet = packet();
        let (mut writer, stream) = tokio::io::duplex(packet.len());
        let _reader = PacketReader::spawn(stream);
        let flood = async {
            for _ in 0..100 {
                writer.write_all(&packet).await.unwrap();
            }
        };
        assert!(tokio::time::timeout(Duration::from_millis(500), flood)
            .await
            .is_err());
    }

    #[test]
    fn large_packets_get_longer_than_small_ones() {
        assert_eq!(send_budget(0), SEND_GRACE);
        assert!(send_budget(64 * 1024 * 1024) > Duration::from_secs(600));
    }
}
