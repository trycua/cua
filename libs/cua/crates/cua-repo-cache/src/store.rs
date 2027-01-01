//! The cache on disk: one bare mirror per repository, a record of it, and
//! the files the Space reads (`.ok`, `.url`, `.fresh`, `gitconfig`, the
//! helper).
//!
//! ```text
//! <root>/m/<key>.git     the mirror (heads and tags)
//! <root>/m/<key>.json    its record (Entry)
//! <root>/m/<key>.url     the normalized URL it mirrors
//! <root>/m/<key>.ok      the size of each pack that passed verification
//! <root>/m/<key>.fresh   unix seconds the remote's tip was last confirmed
//! <root>/gitconfig       the system git config a Space includes
//! <root>/bin/git-remote-cuarepo
//! <root>/tmp/            fills in progress
//! <root>/trash/          mirrors on their way out
//! <root>/home/           an empty home for the daemon's own git runs
//! <root>/stats.jsonl     what the last week saved
//! <root>/off             there while the cache is turned off
//! <root>.lock            held by the process that changes mirrors (beside the
//!                        root, where no Space can open and hold it)
//! ```
//!
//! Only this machine's user writes here. What a Space reads is readable by
//! every user (its own is another one), the rest is the user's alone.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// One verified pack of a mirror.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pack {
    /// `pack-<hash>.pack`.
    pub name: String,
    /// Its size in bytes when it was verified.
    pub size: u64,
}

/// What the cache knows of one mirror.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// The normalized URL.
    pub url: String,
    /// The key (16 hex digits).
    pub key: String,
    /// When the first fill finished (Unix ms).
    pub filled_ms: u64,
    /// When the remote's tip was last confirmed and the delta fetched.
    pub refreshed_ms: u64,
    /// When it was last used (a clone seen or reported; Unix ms): what
    /// least-recently-used eviction orders by.
    pub used_ms: u64,
    /// The mirror's size on disk.
    pub bytes: u64,
    /// How long the network clone that filled it took: what a repeat clone
    /// is credited with saving.
    pub fill_secs: f64,
    /// The commit `HEAD` pointed at when verified.
    pub head: String,
    /// The packs that passed verification.
    pub packs: Vec<Pack>,
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub fn m_dir(root: &Path) -> PathBuf {
    root.join("m")
}

pub fn mirror_dir(root: &Path, key: &str) -> PathBuf {
    m_dir(root).join(format!("{key}.git"))
}

pub fn side(root: &Path, key: &str, ext: &str) -> PathBuf {
    m_dir(root).join(format!("{key}.{ext}"))
}

pub fn tmp_dir(root: &Path) -> PathBuf {
    root.join("tmp")
}

pub fn home_dir(root: &Path) -> PathBuf {
    root.join("home")
}

pub fn trash_dir(root: &Path) -> PathBuf {
    root.join("trash")
}

fn off_marker(root: &Path) -> PathBuf {
    root.join("off")
}

/// Whether the cache was turned off, by whichever process did it. One that is
/// still at work with the setting it read before finds out here.
pub fn is_off(root: &Path) -> bool {
    std::fs::symlink_metadata(off_marker(root)).is_ok()
}

/// Records that the cache is turned off, or on again.
pub fn set_off(root: &Path, off: bool) -> std::io::Result<()> {
    if off == is_off(root) {
        Ok(())
    } else if off {
        write_atomic(&off_marker(root), b"")
    } else {
        remove_any(&off_marker(root))
    }
}

/// The right to change the mirrors in a root, for one holder on this machine
/// at a time: the daemon, the app and the `cua` command all write there. The
/// system takes it back when its process ends, however that ends.
pub struct RootLock(std::fs::File);

impl Drop for RootLock {
    fn drop(&mut self) {
        // Closing alone would leave it with a git that was being started.
        let _ = self.0.unlock();
    }
}

/// Takes the [`RootLock`] of `root`; `None` while somebody else has it.
pub fn try_lock(root: &Path) -> std::io::Result<Option<RootLock>> {
    let mut path = root.as_os_str().to_owned();
    path.push(".lock");
    let mut open = std::fs::OpenOptions::new();
    open.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = open.open(PathBuf::from(path))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(RootLock(file))),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        // A disk that knows no locks: its users have only the process's own.
        Err(std::fs::TryLockError::Error(e)) if e.kind() == std::io::ErrorKind::Unsupported => {
            Ok(Some(RootLock(file)))
        }
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Makes the cache's directories, each a real one with no write access for
/// anyone but this user.
pub fn make_dirs(root: &Path) -> std::io::Result<()> {
    if let Some(parent) = root.parent() {
        std::fs::create_dir_all(parent)?;
    }
    for d in [root.to_path_buf(), m_dir(root), root.join("bin")] {
        own_dir(&d, 0o755)?;
    }
    for d in [tmp_dir(root), trash_dir(root), home_dir(root)] {
        own_dir(&d, 0o700)?;
    }
    Ok(())
}

/// Makes the directory `path` with `mode`. A link (or anything else) with
/// its name is an error, never followed.
fn own_dir(path: &Path, mode: u32) -> std::io::Result<()> {
    if let Err(e) = std::fs::create_dir(path)
        && e.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(e);
    }
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a directory of the repo cache's own",
        ));
    }
    #[cfg(unix)]
    if std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o7777 != mode {
        set_mode(path, mode)?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    Ok(())
}

/// Sets the permission bits of `path` (one of the cache's own, not a link).
pub fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

/// Writes `data` to `path` through a rename, so a reader (a Space on the
/// read-only mount) never sees half a file.
pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    write_atomic_mode(path, data, 0o644)
}

/// [`write_atomic`] with the file's permission bits. The temporary file is a
/// new one beside `path` with a random name (made with `O_EXCL`, so nothing
/// that is there is opened or followed), on disk before it takes the name.
/// A link at `path` is replaced, not written through.
pub fn write_atomic_mode(path: &Path, data: &[u8], mode: u32) -> std::io::Result<()> {
    use std::io::Write as _;
    let dir = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    // `<key>.<random>.tmp`: swept with the mirror it belongs to.
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let mut tmp = tempfile::Builder::new()
        .prefix(&format!("{stem}."))
        .suffix(".tmp")
        .tempfile_in(dir)?;
    tmp.write_all(data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Removes whatever has the name `path`: a link itself, never what it names.
pub fn remove_any(path: &Path) -> std::io::Result<()> {
    let gone = match std::fs::symlink_metadata(path) {
        // Does not follow the links in it either.
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) => Err(e),
    };
    match gone {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

/// Empties the directory an older version kept the cache in, reading and
/// keeping nothing of it: the cache fills again in its own directory. The
/// empty directory stays, because Spaces and checkpoints made before name it
/// as a mount.
pub fn retire_legacy(dir: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.is_dir() && std::fs::read_dir(dir)?.next().is_none() => return Ok(()),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    }
    remove_any(dir)?;
    std::fs::create_dir(dir)
}

/// The size of everything under `path` (symlinks are not followed).
pub fn dir_size(path: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0;
    for e in rd.flatten() {
        let Ok(t) = e.file_type() else { continue };
        if t.is_dir() {
            total += dir_size(&e.path());
        } else if let Ok(m) = e.metadata() {
            total += m.len();
        }
    }
    total
}

/// Every mirror with a record and a verification stamp, least recently used
/// first.
pub fn entries(root: &Path) -> Vec<Entry> {
    let Ok(rd) = std::fs::read_dir(m_dir(root)) else {
        return Vec::new();
    };
    let mut out: Vec<Entry> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let key = name.strip_suffix(".json")?;
            let text = std::fs::read_to_string(e.path()).ok()?;
            let entry: Entry = serde_json::from_str(&text).ok()?;
            (entry.key == key && mirror_dir(root, key).is_dir() && side(root, key, "ok").is_file())
                .then_some(entry)
        })
        .collect();
    out.sort_by_key(|e| e.used_ms);
    out
}

pub fn entry(root: &Path, key: &str) -> Option<Entry> {
    entries(root).into_iter().find(|e| e.key == key)
}

/// Records `e` and the stamps a Space checks, last the `.ok` stamp (a mirror
/// without it is not used). `confirmed_ms`: when the remote's refs were read,
/// if the mirror has them.
pub fn publish(root: &Path, e: &Entry, confirmed_ms: Option<u64>) -> std::io::Result<()> {
    let key = &e.key;
    write_atomic(&side(root, key, "url"), e.url.as_bytes())?;
    write_atomic(
        &side(root, key, "json"),
        serde_json::to_string(e)
            .map_err(std::io::Error::other)?
            .as_bytes(),
    )?;
    let ok: String = e
        .packs
        .iter()
        .map(|p| format!("{} {}\n", p.size, p.name))
        .collect();
    write_atomic(&side(root, key, "ok"), ok.as_bytes())?;
    if let Some(ms) = confirmed_ms {
        stamp_fresh(root, key, ms)?;
    }
    Ok(())
}

/// Records that the mirror had what the remote had at `confirmed_ms`. A Space
/// is served from it without asking the remote for a while after that.
pub fn stamp_fresh(root: &Path, key: &str, confirmed_ms: u64) -> std::io::Result<()> {
    write_atomic(
        &side(root, key, "fresh"),
        format!("{}\n", confirmed_ms / 1000).as_bytes(),
    )
}

#[cfg(test)]
thread_local! {
    /// How often this thread called [`touch`].
    pub static TOUCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Records that `key` was used now.
pub fn touch(root: &Path, key: &str) {
    #[cfg(test)]
    TOUCHES.set(TOUCHES.get() + 1);
    if let Some(mut e) = entry(root, key) {
        e.used_ms = now_ms();
        let _ = write_atomic(
            &side(root, key, "json"),
            serde_json::to_string(&e).unwrap_or_default().as_bytes(),
        );
    }
}

/// Removes one mirror and everything beside it. The stamp goes first, so a
/// Space stops using it before its files go.
pub fn drop_entry(root: &Path, key: &str) {
    let _ = std::fs::remove_file(side(root, key, "ok"));
    let _ = std::fs::remove_file(side(root, key, "fresh"));
    let trash = trash_dir(root).join(format!("{key}-{}", now_ms()));
    let moved = own_dir(&trash_dir(root), 0o700)
        .and_then(|()| std::fs::rename(mirror_dir(root, key), &trash))
        .is_ok();
    let _ = std::fs::remove_file(side(root, key, "json"));
    let _ = std::fs::remove_file(side(root, key, "url"));
    if moved {
        let _ = std::fs::remove_dir_all(&trash);
    } else {
        let _ = std::fs::remove_dir_all(mirror_dir(root, key));
    }
}

/// Removes every mirror, unfinished fill and stamp. The daemon's counters
/// stay.
pub fn clear(root: &Path) {
    if let Ok(rd) = std::fs::read_dir(m_dir(root)) {
        // Stamps first: nothing is used while it goes.
        let all: Vec<_> = rd.flatten().map(|e| e.path()).collect();
        for p in all
            .iter()
            .filter(|p| p.extension().is_some_and(|x| x == "ok"))
        {
            let _ = std::fs::remove_file(p);
        }
        for p in all {
            let _ = remove_any(&p);
        }
    }
    empty_work_dirs(root);
}

/// Empties the directories of fills in progress and mirrors on their way out.
fn empty_work_dirs(root: &Path) {
    for d in [tmp_dir(root), trash_dir(root)] {
        let _ = remove_any(&d).and_then(|()| own_dir(&d, 0o700));
    }
}

/// Removes what an interrupted fill or eviction left. Only for the holder of
/// the [`RootLock`]: a fill at work looks the same.
pub fn sweep_leftovers(root: &Path) {
    empty_work_dirs(root);
    // Whatever belongs to no mirror [`entries`] lists: nothing uses it, counts
    // it against the cap or evicts it.
    let used: std::collections::HashSet<String> =
        entries(root).into_iter().map(|e| e.key).collect();
    let Ok(rd) = std::fs::read_dir(m_dir(root)) else {
        return;
    };
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        let Some((key, _)) = n.split_once('.') else {
            continue;
        };
        if !used.contains(key) {
            let _ = remove_any(&e.path());
        }
    }
}

/// Free bytes on the disk `path` is on.
pub fn free_bytes(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: `c` is a valid C string and `s` is written by statvfs.
        let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut s) } == 0 {
            return Some(s.f_bavail as u64 * s.f_frsize as u64);
        }
    }
    let _ = path;
    None
}
