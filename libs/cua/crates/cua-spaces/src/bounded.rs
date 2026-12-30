//! Reads of guest files that this host keeps in memory: a guest chooses how
//! big its files are, so each read says how much it takes.

use cua_spacesd_client::{DownloadOptions, DownloadSink, Error, Result, SpacesdClient};

/// Collects at most `limit` bytes: a spacesd that sends more than it was
/// asked for is an error, never a larger buffer.
struct Capped {
    data: Vec<u8>,
    limit: usize,
}

impl DownloadSink for Capped {
    async fn write(&mut self, chunk: bytes::Bytes) -> Result<()> {
        if chunk.len() > self.limit - self.data.len() {
            return Err(Error::Protocol(format!(
                "the Space sent more than the {} bytes asked for",
                self.limit
            )));
        }
        self.data.extend_from_slice(&chunk);
        Ok(())
    }
}

/// Up to `limit` bytes of the guest file `path`, from byte `offset`.
pub(crate) async fn read_range(
    client: &SpacesdClient,
    path: &str,
    offset: u64,
    limit: usize,
) -> Result<Vec<u8>> {
    // A length of 0 asks for the whole file.
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut sink = Capped {
        data: Vec::new(),
        limit,
    };
    let options = DownloadOptions {
        offset,
        length: limit as u64,
        ..Default::default()
    };
    client.download_with(path, options, &mut sink).await?;
    Ok(sink.data)
}

/// The last `limit` bytes of the guest file `path`.
pub(crate) async fn read_tail(client: &SpacesdClient, path: &str, limit: usize) -> Result<Vec<u8>> {
    let size = client.stat(path).await?.size;
    read_range(client, path, size.saturating_sub(limit as u64), limit).await
}
