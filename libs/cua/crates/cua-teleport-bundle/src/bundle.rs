// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The [`SessionBundle`] on-wire format.
//!
//! A `SessionBundle` is a streamed tar archive whose **first** entry is
//! `manifest.json` (a serialized [`BundleHeader`]) followed by the file
//! entries the header describes. [`BundleWriter`] builds one and [`BundleReader`]
//! consumes one, verifying every entry's SHA-256 against the header and
//! enforcing a configurable total-size guard.
//!
//! The reader treats the archive as untrusted: it accepts only regular files,
//! in exactly the order, number and sizes the header declares, checks each
//! size before reading, and requires the end-of-archive marker, so a cut-off
//! archive is an error and never a shorter bundle.

use std::io::{Cursor, Read, Write};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tar::{Builder, EntryType, Header};

use crate::error::{Result, TeleportError};
use crate::types::TransferScope;

/// Marker for the `SessionBundle` on-wire format: a streamed tar archive
/// whose first entry is `manifest.json` (a [`BundleHeader`]) followed by the
/// checksummed file entries it declares. Produced by [`BundleWriter`] and
/// consumed by [`BundleReader`]; uploaded in chunks through
/// `cua.env.v1.TeleportService/ImportSession`.
pub struct SessionBundle;

impl SessionBundle {
    /// Recommended HTTP content type for the streamed tar body.
    pub const CONTENT_TYPE: &'static str = "application/x-tar";
}

/// Name of the mandatory first tar entry.
pub const MANIFEST_ENTRY: &str = "manifest.json";

/// Default maximum total (declared and materialized) bundle payload size.
pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Maximum size of the `manifest.json` entry. A manifest lists a few hundred
/// bytes per file, so this leaves room for tens of thousands of files.
pub const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;

/// Size of a tar header, and the alignment of entry data.
const TAR_BLOCK_BYTES: u64 = 512;

/// The permission bits an entry may carry: never setuid, setgid or sticky.
const MODE_BITS: u32 = 0o777;

/// A single file described in the bundle header.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleEntry {
    /// Path relative to the destination root; forward slashes, no `..`.
    pub rel_path: String,
    /// Unix file mode (permission bits).
    pub mode: u32,
    pub byte_len: u64,
    /// Lowercase hex SHA-256 of the entry's bytes.
    pub sha256: String,
}

/// The `manifest.json` payload that opens every bundle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleHeader {
    pub provider_id: String,
    pub app_display_name: String,
    pub scope: TransferScope,
    pub entries: Vec<BundleEntry>,
}

impl BundleHeader {
    /// Sum of the declared entry byte lengths, saturating at `u64::MAX`.
    pub fn declared_total_bytes(&self) -> u64 {
        self.entries
            .iter()
            .fold(0, |total, entry| total.saturating_add(entry.byte_len))
    }
}

fn hex_sha256(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Reject absolute paths, parent traversal, and empty components so an entry
/// cannot escape the destination root on import.
fn validate_rel_path(rel_path: &str) -> Result<()> {
    if rel_path.is_empty()
        || rel_path.starts_with('/')
        || rel_path.starts_with('\\')
        || rel_path.contains(':')
    {
        return Err(TeleportError::InvalidEntryPath(rel_path.to_string()));
    }
    for component in rel_path.split(['/', '\\']) {
        if component.is_empty() || component == "." || component == ".." {
            return Err(TeleportError::InvalidEntryPath(rel_path.to_string()));
        }
    }
    Ok(())
}

fn write_tar_file<W: Write>(
    builder: &mut Builder<W>,
    name: &str,
    mode: u32,
    bytes: &[u8],
) -> Result<()> {
    let mut header = Header::new_gnu();
    header.set_entry_type(EntryType::Regular);
    header.set_mode(mode);
    header.set_size(bytes.len() as u64);
    header.set_cksum();
    builder
        .append_data(&mut header, name, Cursor::new(bytes))
        .map_err(TeleportError::Io)
}

/// Builds a [`SessionBundle`] tar stream. Entries are buffered in memory so
/// the header (which must be the first tar entry) can enumerate every file
/// with its checksum before any file bytes are written.
pub struct BundleWriter<W: Write> {
    inner: Option<W>,
    provider_id: String,
    app_display_name: String,
    scope: TransferScope,
    entries: Vec<BundleEntry>,
    payloads: Vec<Vec<u8>>,
    total_bytes: u64,
    max_total_bytes: u64,
}

impl<W: Write> BundleWriter<W> {
    /// Create a writer with the default size guard.
    pub fn new(
        writer: W,
        provider_id: impl Into<String>,
        app_display_name: impl Into<String>,
        scope: TransferScope,
    ) -> Self {
        Self::with_limit(
            writer,
            provider_id,
            app_display_name,
            scope,
            DEFAULT_MAX_TOTAL_BYTES,
        )
    }

    /// Create a writer with an explicit total-size guard.
    pub fn with_limit(
        writer: W,
        provider_id: impl Into<String>,
        app_display_name: impl Into<String>,
        scope: TransferScope,
        max_total_bytes: u64,
    ) -> Self {
        Self {
            inner: Some(writer),
            provider_id: provider_id.into(),
            app_display_name: app_display_name.into(),
            scope,
            entries: Vec::new(),
            payloads: Vec::new(),
            total_bytes: 0,
            max_total_bytes,
        }
    }

    /// Add an entry from an in-memory byte slice.
    pub fn add_bytes(
        &mut self,
        rel_path: impl Into<String>,
        mode: u32,
        bytes: &[u8],
    ) -> Result<()> {
        let rel_path = rel_path.into();
        validate_rel_path(&rel_path)?;
        self.total_bytes = self.total_bytes.saturating_add(bytes.len() as u64);
        if self.total_bytes > self.max_total_bytes {
            return Err(TeleportError::BundleTooLarge {
                limit_bytes: self.max_total_bytes,
            });
        }
        self.entries.push(BundleEntry {
            rel_path,
            mode: mode & MODE_BITS,
            byte_len: bytes.len() as u64,
            sha256: hex_sha256(bytes),
        });
        self.payloads.push(bytes.to_vec());
        Ok(())
    }

    /// Add an entry by reading a source to end. The source is buffered, and
    /// read no further than the size guard allows.
    pub fn add_reader(
        &mut self,
        rel_path: impl Into<String>,
        mode: u32,
        reader: &mut dyn Read,
    ) -> Result<()> {
        let mut bytes = Vec::new();
        let room = self.max_total_bytes.saturating_sub(self.total_bytes);
        // One byte past the guard is enough for `add_bytes` to refuse it.
        reader
            .take(room.saturating_add(1))
            .read_to_end(&mut bytes)?;
        self.add_bytes(rel_path, mode, &bytes)
    }

    /// Write the manifest and all buffered entries, returning the writer.
    pub fn finish(mut self) -> Result<W> {
        let writer = self.inner.take().expect("BundleWriter already finished");
        let header = BundleHeader {
            provider_id: std::mem::take(&mut self.provider_id),
            app_display_name: std::mem::take(&mut self.app_display_name),
            scope: self.scope,
            entries: std::mem::take(&mut self.entries),
        };
        let manifest = serde_json::to_vec(&header)?;
        check_manifest_size(manifest.len() as u64)?;

        let mut builder = Builder::new(writer);
        write_tar_file(&mut builder, MANIFEST_ENTRY, 0o644, &manifest)?;
        for (entry, payload) in header.entries.iter().zip(self.payloads.iter()) {
            write_tar_file(&mut builder, &entry.rel_path, entry.mode, payload)?;
        }
        let writer = builder.into_inner().map_err(TeleportError::Io)?;
        Ok(writer)
    }
}

fn check_manifest_size(size: u64) -> Result<()> {
    if size > MAX_MANIFEST_BYTES {
        return Err(TeleportError::InvalidBundle(format!(
            "{MANIFEST_ENTRY} is {size} bytes, at most {MAX_MANIFEST_BYTES} are allowed"
        )));
    }
    Ok(())
}

fn truncated(what: &str) -> TeleportError {
    TeleportError::InvalidBundle(format!("truncated archive: {what}"))
}

/// Counts the bytes read, which tells the end-of-archive marker (a block of
/// zeros) from a stream that just stops: `tar` ends the iteration for both.
struct CountingReader<R> {
    inner: R,
    count: u64,
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.count += n as u64;
        Ok(n)
    }
}

/// Reads the whole content of `entry`, which must be a regular file of at
/// most `limit` bytes. The size is checked before anything is read. Returns
/// the content and the offset of the next tar header.
fn read_regular<R: Read>(
    entry: &mut tar::Entry<'_, R>,
    name: &str,
    limit: u64,
) -> Result<(Vec<u8>, u64)> {
    let kind = entry.header().entry_type();
    if kind != EntryType::Regular {
        return Err(TeleportError::InvalidBundle(format!(
            "entry {name:?} is not a regular file ({kind:?})"
        )));
    }
    read_bounded(entry, name, limit)
}

fn read_bounded<R: Read>(
    entry: &mut tar::Entry<'_, R>,
    name: &str,
    limit: u64,
) -> Result<(Vec<u8>, u64)> {
    let size = entry.size();
    if size > limit {
        return Err(TeleportError::InvalidBundle(format!(
            "entry {name:?} is {size} bytes, at most {limit} are allowed"
        )));
    }
    let next_header = size
        .checked_next_multiple_of(TAR_BLOCK_BYTES)
        .and_then(|padded| padded.checked_add(entry.raw_file_position()))
        .ok_or_else(|| TeleportError::InvalidBundle("entry size overflow".into()))?;
    // Grows with the bytes that arrive: a size is a claim, not a reservation.
    let mut bytes = Vec::new();
    entry.take(limit).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != size {
        return Err(truncated(&format!(
            "entry {name:?} has {} of {size} bytes",
            bytes.len()
        )));
    }
    Ok((bytes, next_header))
}

/// The path stored in the entry's own header.
fn header_path<R: Read>(entry: &tar::Entry<'_, R>) -> String {
    String::from_utf8_lossy(&entry.path_bytes()).into_owned()
}

/// A verified entry yielded by [`BundleReader`]. `Debug` prints the size, never
/// the content: it can be a cookie store or a credential.
#[derive(Clone, PartialEq, Eq)]
pub struct VerifiedEntry {
    pub rel_path: String,
    pub mode: u32,
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for VerifiedEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedEntry")
            .field("rel_path", &self.rel_path)
            .field("mode", &format_args!("{:o}", self.mode))
            .field("bytes_len", &self.bytes.len())
            .finish()
    }
}

/// Reads and verifies a [`SessionBundle`] tar stream. Construct with
/// [`BundleReader::open`], which reads and returns the [`BundleHeader`], then
/// iterate [`BundleReader::next_entry`] to obtain checksum-verified files.
///
/// The `tar` crate's entry iterator borrows the archive, so a struct cannot
/// hold both. The bundle is therefore drained into memory at open time
/// (bounded by the size guard) and entries are verified lazily as they are
/// yielded.
pub struct BundleReader {
    header: BundleHeader,
    remaining: std::collections::VecDeque<RawEntry>,
    index: usize,
    seen_bytes: u64,
}

struct RawEntry {
    rel_path: String,
    mode: u32,
    bytes: Vec<u8>,
}

impl BundleReader {
    /// Open a bundle with the default size guard, reading its header.
    pub fn open<R: Read>(reader: R) -> Result<Self> {
        Self::open_with_limit(reader, DEFAULT_MAX_TOTAL_BYTES)
    }

    /// Open a bundle with an explicit total-size guard, reading its header.
    pub fn open_with_limit<R: Read>(reader: R, max_total_bytes: u64) -> Result<Self> {
        let mut archive = tar::Archive::new(CountingReader {
            inner: reader,
            count: 0,
        });
        // Raw: `tar` would otherwise expand sparse files and buffer extension
        // records of any size before this code sees the entry.
        let mut entries = archive.entries().map_err(TeleportError::Io)?.raw(true);

        let mut first = entries
            .next()
            .ok_or_else(|| TeleportError::InvalidBundle("empty archive".into()))?
            .map_err(TeleportError::Io)?;
        let first_path = header_path(&first);
        if first_path != MANIFEST_ENTRY {
            return Err(TeleportError::InvalidBundle(format!(
                "first entry is {first_path:?}, expected {MANIFEST_ENTRY:?}"
            )));
        }
        check_manifest_size(first.size())?;
        let (manifest_bytes, mut next_header) =
            read_regular(&mut first, MANIFEST_ENTRY, MAX_MANIFEST_BYTES)?;
        let header: BundleHeader = serde_json::from_slice(&manifest_bytes)?;
        drop(manifest_bytes);

        if header.declared_total_bytes() > max_total_bytes {
            return Err(TeleportError::BundleTooLarge {
                limit_bytes: max_total_bytes,
            });
        }

        // Every entry must have its declared size, so the declared total just
        // checked also bounds what the loop reads.
        let mut remaining = std::collections::VecDeque::new();
        let mut seen: u64 = 0;
        for declared in &header.entries {
            validate_rel_path(&declared.rel_path)?;
            let missing = || truncated(&format!("entry {:?} is missing", declared.rel_path));
            let mut entry = entries
                .next()
                .ok_or_else(missing)?
                .map_err(TeleportError::Io)?;
            // GNU tar puts a path that does not fit the header in a record of
            // its own, NUL-terminated, before the file.
            let long_path = if entry.header().entry_type() == EntryType::GNULongName {
                let limit = declared.rel_path.len() as u64 + 1;
                let (mut path, _) = read_bounded(&mut entry, "long path", limit)?;
                if path.last() == Some(&0) {
                    path.pop();
                }
                entry = entries
                    .next()
                    .ok_or_else(missing)?
                    .map_err(TeleportError::Io)?;
                Some(String::from_utf8_lossy(&path).into_owned())
            } else {
                None
            };
            let rel_path = long_path.unwrap_or_else(|| header_path(&entry));
            if rel_path != declared.rel_path {
                return Err(TeleportError::InvalidBundle(format!(
                    "entry {rel_path:?} does not match manifest entry {:?}",
                    declared.rel_path
                )));
            }
            // The manifest is what was agreed; a tar header that says
            // otherwise is not a bundle this format writes.
            let mode = entry.header().mode().map_err(TeleportError::Io)?;
            if mode != declared.mode || mode & !MODE_BITS != 0 {
                return Err(TeleportError::InvalidBundle(format!(
                    "entry {rel_path:?} has mode {mode:o}, the manifest declares {:o}",
                    declared.mode
                )));
            }
            let (bytes, next) = read_regular(&mut entry, &rel_path, declared.byte_len)?;
            if bytes.len() as u64 != declared.byte_len {
                return Err(TeleportError::InvalidBundle(format!(
                    "entry {rel_path:?} is {} bytes, the manifest declares {}",
                    bytes.len(),
                    declared.byte_len
                )));
            }
            next_header = next;
            seen += bytes.len() as u64;
            remaining.push_back(RawEntry {
                rel_path,
                mode,
                bytes,
            });
        }

        if let Some(extra) = entries.next() {
            let extra = extra.map_err(TeleportError::Io)?;
            return Err(TeleportError::InvalidBundle(format!(
                "archive has more entries than the manifest declares (at {})",
                header_path(&extra)
            )));
        }
        // The archive ends with two blocks of zeros; `tar` consumes the first.
        let mut reader = archive.into_inner();
        let mut block = [0u8; TAR_BLOCK_BYTES as usize];
        if reader.count != next_header + TAR_BLOCK_BYTES || reader.read_exact(&mut block).is_err() {
            return Err(truncated("the end-of-archive marker is missing"));
        }
        if block.iter().any(|byte| *byte != 0) {
            return Err(TeleportError::InvalidBundle(
                "malformed end-of-archive marker".into(),
            ));
        }

        Ok(Self {
            header,
            remaining,
            index: 0,
            seen_bytes: seen,
        })
    }

    /// The bundle header read at open time.
    pub fn header(&self) -> &BundleHeader {
        &self.header
    }

    /// Total materialized payload bytes buffered from the stream.
    pub fn seen_bytes(&self) -> u64 {
        self.seen_bytes
    }

    /// Yield the next checksum-verified entry, or `None` at end of stream.
    pub fn next_entry(&mut self) -> Result<Option<VerifiedEntry>> {
        let Some(entry) = self.remaining.pop_front() else {
            return Ok(None);
        };
        // `open_with_limit` matched the entries to the header one to one.
        let declared = &self.header.entries[self.index];
        self.index += 1;
        let actual = hex_sha256(&entry.bytes);
        if actual != declared.sha256 {
            return Err(TeleportError::ChecksumMismatch {
                rel_path: entry.rel_path.clone(),
            });
        }
        Ok(Some(VerifiedEntry {
            rel_path: entry.rel_path,
            mode: entry.mode,
            bytes: entry.bytes,
        }))
    }

    /// Convenience: drain all remaining verified entries.
    pub fn read_all(mut self) -> Result<Vec<VerifiedEntry>> {
        let mut out = Vec::new();
        while let Some(entry) = self.next_entry()? {
            out.push(entry);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_sample(max: u64) -> Vec<u8> {
        let mut writer = BundleWriter::with_limit(
            Vec::new(),
            "test.provider",
            "Test App",
            TransferScope::FullProfile,
            max,
        );
        writer
            .add_bytes("tabs.json", 0o644, b"[\"https://a\"]")
            .unwrap();
        writer
            .add_bytes("profile/Preferences", 0o600, b"{\"k\":1}")
            .unwrap();
        writer.finish().unwrap()
    }

    #[test]
    fn round_trip_verifies_sha256() {
        let bytes = write_sample(DEFAULT_MAX_TOTAL_BYTES);
        let mut reader = BundleReader::open(Cursor::new(bytes)).unwrap();
        assert_eq!(reader.header().provider_id, "test.provider");
        assert_eq!(reader.header().scope, TransferScope::FullProfile);
        assert_eq!(reader.header().entries.len(), 2);

        let first = reader.next_entry().unwrap().unwrap();
        assert_eq!(first.rel_path, "tabs.json");
        assert_eq!(first.bytes, b"[\"https://a\"]");
        let second = reader.next_entry().unwrap().unwrap();
        assert_eq!(second.rel_path, "profile/Preferences");
        assert_eq!(second.mode & 0o777, 0o600);
        assert!(reader.next_entry().unwrap().is_none());
    }

    #[test]
    fn debug_never_prints_an_entry_s_content() {
        let entry = VerifiedEntry {
            rel_path: "cookies.json".into(),
            mode: 0o600,
            bytes: b"AB".to_vec(),
        };
        let text = format!("{entry:?}");
        assert!(
            text.contains("cookies.json") && !text.contains("65, 66"),
            "{text}"
        );
    }

    /// A one-file bundle whose manifest and tar header state these modes.
    fn with_modes(declared: u32, in_tar: u32) -> Vec<u8> {
        let header = BundleHeader {
            provider_id: "p".into(),
            app_display_name: "P".into(),
            scope: TransferScope::FullProfile,
            entries: vec![BundleEntry {
                rel_path: "key".into(),
                mode: declared,
                byte_len: 1,
                sha256: hex_sha256(b"k"),
            }],
        };
        let mut builder = Builder::new(Vec::new());
        let manifest = serde_json::to_vec(&header).unwrap();
        write_tar_file(&mut builder, MANIFEST_ENTRY, 0o644, &manifest).unwrap();
        write_tar_file(&mut builder, "key", in_tar, b"k").unwrap();
        builder.into_inner().unwrap()
    }

    #[test]
    fn a_mode_is_the_declared_permission_bits_or_an_error() {
        let open = |bytes: Vec<u8>| BundleReader::open(Cursor::new(bytes));
        assert!(open(with_modes(0o600, 0o600)).is_ok());
        for (declared, in_tar) in [(0o600, 0o666), (0o755, 0o4755), (0o4755, 0o4755)] {
            assert!(
                matches!(
                    open(with_modes(declared, in_tar)),
                    Err(TeleportError::InvalidBundle(_))
                ),
                "{declared:o} {in_tar:o}"
            );
        }
        // The writer strips special bits instead of producing such a bundle.
        let mut writer = BundleWriter::new(Vec::new(), "p", "P", TransferScope::FullProfile);
        writer.add_bytes("tool", 0o6755, b"x").unwrap();
        let entries = open(writer.finish().unwrap()).unwrap().read_all().unwrap();
        assert_eq!(entries[0].mode, 0o755);
    }

    #[test]
    fn tampered_entry_fails_checksum() {
        // Build a bundle whose manifest declares a hash that will not match
        // the payload once a byte is flipped in the file entry.
        let mut writer = BundleWriter::new(
            Vec::new(),
            "test.provider",
            "Test App",
            TransferScope::TabsOnly,
        );
        writer
            .add_bytes("tabs.json", 0o644, b"hello world")
            .unwrap();
        let good = writer.finish().unwrap();

        // Flip a byte inside the tar payload region (after the two 512-byte
        // headers). The manifest entry comes first, so tampering the last
        // bytes of the archive hits the file payload, not the manifest.
        let mut tampered = good.clone();
        // Find the "hello world" payload and corrupt it.
        let needle = b"hello world";
        let pos = tampered
            .windows(needle.len())
            .position(|w| w == needle)
            .expect("payload present");
        tampered[pos] ^= 0xff;

        let mut reader = BundleReader::open(Cursor::new(tampered)).unwrap();
        let err = reader.next_entry().unwrap_err();
        assert!(
            matches!(err, TeleportError::ChecksumMismatch { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn oversize_guard_trips_on_write() {
        let mut writer = BundleWriter::with_limit(
            Vec::new(),
            "test.provider",
            "Test App",
            TransferScope::TabsOnly,
            8,
        );
        let err = writer
            .add_bytes("big", 0o644, b"way too many bytes")
            .unwrap_err();
        assert!(
            matches!(err, TeleportError::BundleTooLarge { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn oversize_guard_trips_on_read() {
        let bytes = write_sample(DEFAULT_MAX_TOTAL_BYTES);
        let result = BundleReader::open_with_limit(Cursor::new(bytes), 4).map(|_| ());
        assert!(
            matches!(result, Err(TeleportError::BundleTooLarge { .. })),
            "{result:?}"
        );
    }

    #[test]
    fn rejects_unsafe_paths() {
        let mut writer = BundleWriter::new(Vec::new(), "p", "A", TransferScope::TabsOnly);
        assert!(matches!(
            writer.add_bytes("../escape", 0o644, b"x").unwrap_err(),
            TeleportError::InvalidEntryPath(_)
        ));
        assert!(matches!(
            writer.add_bytes("/abs", 0o644, b"x").unwrap_err(),
            TeleportError::InvalidEntryPath(_)
        ));
    }

    #[test]
    fn missing_manifest_first_entry_is_invalid() {
        // A plain tar without a manifest first entry must be rejected.
        let mut builder = Builder::new(Vec::new());
        write_tar_file(&mut builder, "not-a-manifest", 0o644, b"x").unwrap();
        let raw = builder.into_inner().unwrap();
        let result = BundleReader::open(Cursor::new(raw)).map(|_| ());
        assert!(
            matches!(result, Err(TeleportError::InvalidBundle(_))),
            "{result:?}"
        );
    }

    fn manifest_for(entries: &[(&str, u64)]) -> Vec<u8> {
        serde_json::to_vec(&BundleHeader {
            provider_id: "p".into(),
            app_display_name: "A".into(),
            scope: TransferScope::TabsOnly,
            entries: entries
                .iter()
                .map(|(rel_path, byte_len)| BundleEntry {
                    rel_path: (*rel_path).into(),
                    mode: 0o644,
                    byte_len: *byte_len,
                    sha256: hex_sha256(b""),
                })
                .collect(),
        })
        .unwrap()
    }

    fn raw_header(name: &str, kind: EntryType, size: u64) -> Header {
        let mut header = Header::new_gnu();
        header.set_path(name).unwrap();
        header.set_entry_type(kind);
        header.set_mode(0o644);
        header.set_size(size);
        header.set_cksum();
        header
    }

    /// An archive that declares `entries` and stops after its manifest, so a
    /// test can append whatever it wants.
    fn archive_start(entries: &[(&str, u64)]) -> Vec<u8> {
        let mut builder = Builder::new(Vec::new());
        write_tar_file(&mut builder, MANIFEST_ENTRY, 0o644, &manifest_for(entries)).unwrap();
        let mut raw = builder.into_inner().unwrap();
        raw.truncate(raw.len() - 1024);
        raw
    }

    /// Fails the test when more than `budget` bytes are read.
    struct Budget<R> {
        inner: R,
        budget: usize,
    }

    impl<R: Read> Read for Budget<R> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.budget = self.budget.checked_sub(n).expect("read past the budget");
            Ok(n)
        }
    }

    fn open_error(raw: impl Read, max: u64) -> TeleportError {
        match BundleReader::open_with_limit(raw, max) {
            Ok(_) => panic!("the bundle was accepted"),
            Err(error) => error,
        }
    }

    #[test]
    fn every_truncation_is_refused() {
        let good = write_sample(DEFAULT_MAX_TOTAL_BYTES);
        assert!(BundleReader::open(Cursor::new(&good)).is_ok());
        for len in 0..good.len() {
            assert!(
                BundleReader::open(Cursor::new(&good[..len])).is_err(),
                "accepted {len} of {} bytes",
                good.len()
            );
        }
    }

    #[test]
    fn a_cut_between_entries_names_the_missing_file() {
        let raw = archive_start(&[("tabs.json", 0)]);
        let error = open_error(Cursor::new(raw), 100).to_string();
        assert!(error.contains("truncated"), "{error}");
        assert!(error.contains("tabs.json"), "{error}");
    }

    #[test]
    fn a_complete_archive_missing_a_declared_file_is_refused() {
        let mut raw = archive_start(&[("tabs.json", 0)]);
        raw.extend_from_slice(&[0; 1024]);
        let error = open_error(Cursor::new(raw), 100);
        assert!(
            matches!(error, TeleportError::InvalidBundle(_)),
            "{error:?}"
        );
    }

    #[test]
    fn undeclared_entries_are_refused() {
        let mut raw = archive_start(&[]);
        raw.extend_from_slice(raw_header("extra", EntryType::Regular, 0).as_bytes());
        raw.extend_from_slice(&[0; 1024]);
        let error = open_error(Cursor::new(raw), 100).to_string();
        assert!(error.contains("more entries"), "{error}");
    }

    #[test]
    fn only_regular_files_are_accepted() {
        for kind in [
            EntryType::GNUSparse,
            EntryType::Symlink,
            EntryType::Link,
            EntryType::Directory,
            EntryType::Fifo,
            EntryType::Char,
            EntryType::Block,
            EntryType::Continuous,
            EntryType::XHeader,
        ] {
            let mut raw = archive_start(&[("f", 0)]);
            raw.extend_from_slice(raw_header("f", kind, 0).as_bytes());
            raw.extend_from_slice(&[0; 1024]);
            let error = open_error(Cursor::new(raw), 100).to_string();
            assert!(error.contains("not a regular file"), "{kind:?}: {error}");
        }
    }

    #[test]
    fn a_sparse_manifest_is_not_expanded() {
        // A few hundred bytes that claim to unpack to 4 GiB of zeros.
        let mut header = raw_header(MANIFEST_ENTRY, EntryType::GNUSparse, 0);
        let huge = 1u64 << 32;
        {
            let gnu = header.as_gnu_mut().unwrap();
            gnu.set_real_size(huge);
            gnu.sparse[0]
                .offset
                .copy_from_slice(format!("{huge:011o}\0").as_bytes());
            gnu.sparse[0].numbytes.copy_from_slice(b"00000000000\0");
        }
        header.set_cksum();
        let mut raw = header.as_bytes().to_vec();
        raw.extend_from_slice(&[0; 1024]);
        let error = open_error(Cursor::new(raw), DEFAULT_MAX_TOTAL_BYTES).to_string();
        assert!(error.contains("not a regular file"), "{error}");
    }

    #[test]
    fn an_oversized_manifest_is_refused_before_it_is_read() {
        let header = raw_header(MANIFEST_ENTRY, EntryType::Regular, MAX_MANIFEST_BYTES + 1);
        let stream = Cursor::new(header.as_bytes().to_vec()).chain(std::io::repeat(b' '));
        let reader = Budget {
            inner: stream,
            budget: 512,
        };
        let error = open_error(reader, DEFAULT_MAX_TOTAL_BYTES).to_string();
        assert!(error.contains("manifest.json"), "{error}");
    }

    #[test]
    fn an_entry_larger_than_declared_is_refused_before_it_is_read() {
        let mut raw = archive_start(&[("f", 4)]);
        raw.extend_from_slice(raw_header("f", EntryType::Regular, 1 << 30).as_bytes());
        let budget = raw.len();
        let reader = Budget {
            inner: Cursor::new(raw).chain(std::io::repeat(0)),
            budget,
        };
        let error = open_error(reader, DEFAULT_MAX_TOTAL_BYTES).to_string();
        assert!(error.contains("at most 4"), "{error}");
    }

    #[test]
    fn an_entry_smaller_than_declared_is_refused() {
        let mut raw = archive_start(&[("f", 4)]);
        raw.extend_from_slice(raw_header("f", EntryType::Regular, 0).as_bytes());
        raw.extend_from_slice(&[0; 1024]);
        let error = open_error(Cursor::new(raw), 100).to_string();
        assert!(error.contains("the manifest declares 4"), "{error}");
    }

    #[test]
    fn an_oversized_long_path_record_is_refused_before_it_is_read() {
        let mut raw = archive_start(&[("f", 0)]);
        raw.extend_from_slice(
            raw_header("././@LongLink", EntryType::GNULongName, 1 << 30).as_bytes(),
        );
        let budget = raw.len();
        let reader = Budget {
            inner: Cursor::new(raw).chain(std::io::repeat(b'a')),
            budget,
        };
        let error = open_error(reader, DEFAULT_MAX_TOTAL_BYTES).to_string();
        assert!(error.contains("long path"), "{error}");
    }

    #[test]
    fn declared_sizes_that_overflow_are_too_large() {
        let raw = archive_start(&[("a", u64::MAX), ("b", 2)]);
        let error = open_error(Cursor::new(raw), DEFAULT_MAX_TOTAL_BYTES);
        assert!(
            matches!(error, TeleportError::BundleTooLarge { .. }),
            "{error:?}"
        );
    }

    #[test]
    fn long_paths_round_trip() {
        let mut writer = BundleWriter::new(Vec::new(), "p", "A", TransferScope::TabsOnly);
        let paths: Vec<String> = [99, 100, 101, 511, 512, 2000]
            .iter()
            .map(|len| "d/".repeat(len / 2) + if len % 2 == 0 { "ff" } else { "f" })
            .collect();
        for path in &paths {
            writer.add_bytes(path.clone(), 0o600, b"content").unwrap();
        }
        let raw = writer.finish().unwrap();
        let entries = BundleReader::open(Cursor::new(raw))
            .unwrap()
            .read_all()
            .unwrap();
        assert_eq!(
            entries.iter().map(|e| &e.rel_path).collect::<Vec<_>>(),
            paths.iter().collect::<Vec<_>>()
        );
        assert!(entries.iter().all(|e| e.bytes == b"content"));
    }

    #[test]
    fn add_reader_stops_at_the_size_guard() {
        let mut writer = BundleWriter::with_limit(Vec::new(), "p", "A", TransferScope::TabsOnly, 8);
        let mut endless = Budget {
            inner: std::io::repeat(1),
            budget: 9,
        };
        let error = writer.add_reader("f", 0o644, &mut endless).unwrap_err();
        assert!(
            matches!(error, TeleportError::BundleTooLarge { .. }),
            "{error:?}"
        );
    }
}
