//! qcow2 backing chains, read from the image headers (no `qemu-img`
//! needed), so garbage collection knows which cached disks an overlay still
//! depends on.

use std::io::{Error, ErrorKind, Read, Result, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 4] = b"QFI\xfb";
/// Longest chain followed: as long as the VMs' own may be.
const MAX_DEPTH: usize = 256;

fn invalid(why: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Error {
    Error::new(ErrorKind::InvalidData, why)
}

/// Whether `path` starts as a qcow2 image does, and the backing file its
/// header names (relative names resolve against `path`'s directory). A
/// header that cannot be read to its end is an error: what is under that
/// image is not known.
fn header(path: &Path) -> Result<(bool, Option<PathBuf>)> {
    let mut f = std::fs::File::open(path)?;
    let mut hdr = Vec::with_capacity(20);
    (&mut f).take(20).read_to_end(&mut hdr)?;
    if !hdr.starts_with(MAGIC) {
        return Ok((false, None));
    }
    let hdr: [u8; 20] = hdr
        .try_into()
        .map_err(|_| invalid("its qcow2 header is cut short"))?;
    let off = u64::from_be_bytes(hdr[8..16].try_into().expect("8 bytes"));
    let len = u32::from_be_bytes(hdr[16..20].try_into().expect("4 bytes")) as usize;
    match (off, len) {
        (0, 0) => return Ok((true, None)),
        (0, _) | (_, 0) | (_, 4097..) => return Err(invalid("its qcow2 header is damaged")),
        _ => {}
    }
    f.seek(SeekFrom::Start(off))?;
    let mut name = vec![0u8; len];
    f.read_exact(&mut name)?;
    let name = PathBuf::from(String::from_utf8(name).map_err(invalid)?);
    let dir = path.parent().unwrap_or(Path::new("."));
    // An absolute name replaces the directory.
    Ok((true, Some(dir.join(name))))
}

/// `path`, a disk of a VM, and every file below it in its backing chain.
///
/// An error when that cannot be told: a header is damaged, the chain is
/// longer than a VM's may be, or a file below `own` (the directory of the
/// VMs' own disks) is missing or no qcow2 image. A file elsewhere may be
/// missing, or raw: nothing is under it.
pub fn chain(path: &Path, own: &Path) -> Result<Vec<PathBuf>> {
    let at = |p: &Path, e: Error| Error::new(e.kind(), format!("{}: {e}", p.display()));
    let real_own = std::fs::canonicalize(own).unwrap_or_else(|_| own.to_path_buf());
    let mut out: Vec<PathBuf> = vec![];
    let mut next = Some(path.to_path_buf());
    while let Some(cur) = next.take() {
        // A loop: all of it is known.
        if out.contains(&cur) {
            break;
        }
        if out.len() == MAX_DEPTH {
            return Err(at(path, invalid("its backing chain is too long")));
        }
        let ours = cur.starts_with(own) || cur.starts_with(&real_own);
        match header(&cur) {
            Ok((false, _)) if ours && !imported(&cur) => {
                return Err(at(&cur, invalid("not a qcow2 image")));
            }
            Ok((_, backing)) => next = backing,
            Err(e) if e.kind() == ErrorKind::NotFound && !ours => {}
            Err(e) => return Err(at(&cur, e)),
        }
        out.push(cur);
    }
    Ok(out)
}

/// Whether `path` is a base disk that came with an imported checkpoint, which
/// may be raw.
fn imported(path: &Path) -> bool {
    path.components().any(|c| c.as_os_str() == "_imported")
        && std::fs::metadata(path).is_ok_and(|m| m.len() > 0)
}

/// A minimal qcow2 header naming `backing` (tests and fixtures).
pub fn write_header(path: &Path, backing: Option<&Path>) -> std::io::Result<()> {
    let mut buf = vec![0u8; 512];
    buf[..4].copy_from_slice(MAGIC);
    buf[4..8].copy_from_slice(&3u32.to_be_bytes());
    if let Some(b) = backing {
        let name = b.to_string_lossy().into_owned().into_bytes();
        buf[8..16].copy_from_slice(&112u64.to_be_bytes());
        buf[16..20].copy_from_slice(&(name.len() as u32).to_be_bytes());
        buf.resize(112 + name.len().max(400), 0);
        buf[112..112 + name.len()].copy_from_slice(&name);
    }
    std::fs::write(path, buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_absolute_and_relative_backing_names() {
        let d = tempfile::tempdir().unwrap();
        let base = d.path().join("base.qcow2");
        let mid = d.path().join("mid.qcow2");
        let top = d.path().join("top.qcow2");
        write_header(&base, None).unwrap();
        write_header(&mid, Some(&base)).unwrap();
        write_header(&top, Some(Path::new("mid.qcow2"))).unwrap();
        let own = d.path();
        assert_eq!(
            chain(&top, own).unwrap(),
            vec![top.clone(), mid.clone(), base.clone()]
        );
        // Not one of the VMs' own disks: raw, or missing, it is the last.
        let elsewhere = Path::new("/elsewhere");
        let raw = d.path().join("raw.img");
        for text in [&b"not qcow2 at all....."[..], b"", b"QF"] {
            std::fs::write(&raw, text).unwrap();
            assert_eq!(chain(&raw, elsewhere).unwrap().len(), 1);
            assert!(chain(&raw, own).is_err());
        }
        std::fs::remove_file(&raw).unwrap();
        assert_eq!(chain(&raw, elsewhere).unwrap(), vec![raw.clone()]);
        assert!(chain(&raw, own).is_err());
        // A loop ends.
        write_header(&base, Some(&top)).unwrap();
        assert_eq!(chain(&top, own).unwrap().len(), 3);
    }

    #[test]
    fn a_chain_that_cannot_be_read_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        let disk = d.path().join("d.qcow2");
        write_header(&disk, Some(Path::new("base.qcow2"))).unwrap();
        let whole = std::fs::read(&disk).unwrap();
        let with = |at: usize, bytes: &[u8]| {
            let mut b = whole.clone();
            b[at..at + bytes.len()].copy_from_slice(bytes);
            b
        };
        for bad in [
            whole[..12].to_vec(),
            // The name is past the end, too long, empty, or no text.
            whole[..100].to_vec(),
            with(16, &5000u32.to_be_bytes()),
            with(16, &0u32.to_be_bytes()),
            with(112, &[0xff, 0xfe]),
        ] {
            std::fs::write(&disk, bad).unwrap();
            assert!(chain(&disk, Path::new("/elsewhere")).is_err());
        }
    }
}
