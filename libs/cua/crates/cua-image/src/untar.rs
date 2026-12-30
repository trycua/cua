//! Reading an untrusted tar without reading a header of any size into memory.

use std::cell::Cell;
use std::io::{BufRead, Error, ErrorKind, Read, Result};
use std::rc::Rc;

/// The tar in layer blob `blob`: gunzipped or unzstd-ed when it starts as one
/// of them, whatever its media type says.
///
/// A gzip blob may be several members, one after the other (eStargz starts one
/// for each file), and all of them are the layer: a reader that stops after
/// the first leaves out the rest of the files without an error.
pub(crate) fn decompressed(mut blob: impl BufRead + 'static) -> Result<Box<dyn Read>> {
    let magic = blob.fill_buf()?;
    if magic.starts_with(&[0x1f, 0x8b]) {
        Ok(Box::new(flate2::bufread::MultiGzDecoder::new(blob)))
    } else if magic.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        Ok(Box::new(zstd::stream::read::Decoder::with_buffer(blob)?))
    } else {
        Ok(Box::new(blob))
    }
}

/// The most the headers of one entry may take: its long name and link name,
/// its PAX records and its sparse map. Real ones take a few KiB. The `tar`
/// crate holds them in memory whole, and a layer of a few KiB can unpack to
/// one of any size.
const HEADERS: u64 = 8 << 20;

/// What has been read of an archive, and how far it may be read now.
#[derive(Default)]
struct Position {
    read: Cell<u64>,
    end: Cell<u64>,
}

/// The reader under a [`tar::Archive`], for [`Entries`].
pub(crate) struct Limited<R> {
    inner: R,
    at: Rc<Position>,
}

impl<R: Read> Read for Limited<R> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let left = self.at.end.get().saturating_sub(self.at.read.get());
        if left == 0 && !buf.is_empty() {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "refused an archive entry whose headers are too large",
            ));
        }
        let max = usize::try_from(left).unwrap_or(usize::MAX).min(buf.len());
        let n = self.inner.read(&mut buf[..max])?;
        self.at.read.set(self.at.read.get() + n as u64);
        Ok(n)
    }
}

/// An archive over `inner`, and what [`entries`] needs to read it.
pub(crate) struct Untar<R: Read> {
    pub archive: tar::Archive<Limited<R>>,
    at: Rc<Position>,
}

impl<R: Read> Untar<R> {
    pub fn new(inner: R) -> Self {
        let at = Rc::new(Position::default());
        let archive = tar::Archive::new(Limited {
            inner,
            at: at.clone(),
        });
        Self { archive, at }
    }

    /// [`tar::Archive::entries`], each with headers of at most [`HEADERS`]
    /// bytes. An entry's content is not limited here.
    pub fn entries(&mut self) -> Result<Entries<'_, R>> {
        Ok(Entries {
            at: self.at.clone(),
            data_end: 0,
            inner: self.archive.entries()?,
        })
    }
}

pub(crate) struct Entries<'a, R: Read> {
    inner: tar::Entries<'a, Limited<R>>,
    at: Rc<Position>,
    /// Where the content of the last entry ends.
    data_end: u64,
}

impl<'a, R: Read> Iterator for Entries<'a, R> {
    type Item = Result<tar::Entry<'a, Limited<R>>>;

    fn next(&mut self) -> Option<Self::Item> {
        // What is left of the last entry is skipped first.
        let from = self.data_end.max(self.at.read.get());
        self.at.end.set(from.saturating_add(HEADERS));
        let entry = self.inner.next()?;
        self.at.end.set(u64::MAX);
        if let Ok(e) = &entry {
            // Of a sparse file, `size` counts the holes, which are not here.
            let size = match e.header().entry_type().is_gnu_sparse() {
                true => e.header().entry_size().unwrap_or(0),
                false => e.size(),
            };
            self.data_end = self.at.read.get().saturating_add(size);
        }
        Some(entry)
    }
}
