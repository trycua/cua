//! The host's own reads and writes in the directories job members write to.
//!
//! A member can replace anything in its work directory, its run's data and
//! its caches at any time, so a path in them is never followed by name:
//! every step from the directory down is opened without following links
//! ([`std::io::ErrorKind`] says which failed), and only regular files are
//! read. The directory itself (`root`) is one the host made, under parents
//! no member can write to.

use std::ffi::OsString;
use std::io;
use std::path::{Component, Path};

/// The steps of the relative path `rel`: names only, never `..`, a root or a
/// drive.
fn steps(rel: &str) -> io::Result<Vec<OsString>> {
    let mut out = Vec::new();
    for c in Path::new(rel).components() {
        match c {
            Component::Normal(name) => out.push(name.to_os_string()),
            Component::CurDir => {}
            _ => return Err(outside()),
        }
    }
    if out.is_empty() {
        return Err(outside());
    }
    Ok(out)
}

fn outside() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "not a path inside the job's work directory",
    )
}

fn not_a_file() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "not a regular file")
}

/// Whether `rel` is a path [`open_file`] can be asked for.
pub fn is_inside(rel: &str) -> bool {
    steps(rel).is_ok()
}

/// Opens the regular file `rel` in `root` for reading.
pub fn open_file(root: &Path, rel: &str) -> io::Result<std::fs::File> {
    let steps = steps(rel)?;
    let file = imp::open_file(root, &steps)?;
    if !file.metadata()?.is_file() {
        return Err(not_a_file());
    }
    Ok(file)
}

/// Whether `rel` in `root` is a directory.
pub fn is_dir(root: &Path, rel: &str) -> bool {
    steps(rel).is_ok_and(|s| imp::is_dir(root, &s))
}

/// Whether `rel` in `root` exists (as anything).
pub fn exists(root: &Path, rel: &str) -> bool {
    steps(rel).is_ok_and(|s| imp::exists(root, &s))
}

/// Writes the file `rel` in `root` whole (readable by the member, whichever
/// user it runs as), making its directories. What had the name is replaced,
/// never written through.
pub fn write(root: &Path, rel: &str, data: &[u8]) -> io::Result<()> {
    imp::write(root, &steps(rel)?, data)
}

/// Makes the directory `rel` in `root` unless it is there; with `open`,
/// every user may write to it.
pub fn make_dir(root: &Path, rel: &str, open: bool) -> io::Result<()> {
    imp::make_dir(root, &steps(rel)?, open)
}

/// Opens `dir` and what is in it to every user (directories 0777, files
/// 0666 plus their execute bits). `dir` is an entry of a directory only the
/// host writes to.
pub fn open_tree(dir: &Path) -> io::Result<()> {
    if std::fs::symlink_metadata(dir)?.file_type().is_symlink() {
        return Ok(());
    }
    imp::open_tree(dir)
}

fn temp_name() -> OsString {
    format!(".cua-{:016x}.tmp", rand::random::<u64>()).into()
}

#[cfg(unix)]
mod imp {
    use std::ffi::{CStr, CString, OsStr, OsString};
    use std::io::{self, Write as _};
    use std::os::fd::{AsRawFd as _, FromRawFd as _, IntoRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    use std::path::Path;

    /// Deepest directory [`open_tree`] goes into: each level holds a file
    /// descriptor and a stack frame, and a member decides how many there are.
    const MAX_DEPTH: usize = 128;

    fn c(name: &OsStr) -> io::Result<CString> {
        CString::new(name.as_bytes()).map_err(|_| super::outside())
    }

    fn ok(r: libc::c_int) -> io::Result<()> {
        if r < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn root_fd(root: &Path) -> io::Result<OwnedFd> {
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(root)
            .map(OwnedFd::from)
    }

    /// `openat` in `dir`, never following a link.
    fn open_at(dir: &OwnedFd, name: &CStr, flags: libc::c_int, mode: u32) -> io::Result<OwnedFd> {
        let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        loop {
            // SAFETY: `dir` is open and `name` is a C string, both for the
            // length of the call.
            let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, mode) };
            if fd >= 0 {
                // SAFETY: `openat` just returned it, and nothing else has it.
                return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }

    fn mkdir_at(dir: &OwnedFd, name: &CStr) -> io::Result<()> {
        // SAFETY: as in `open_at`.
        match ok(unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o755) }) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            r => r,
        }
    }

    /// Down `steps` from `root`, making the directories that are missing when
    /// asked to.
    fn walk(root: &Path, steps: &[OsString], make: bool) -> io::Result<OwnedFd> {
        let mut at = root_fd(root)?;
        for s in steps {
            let name = c(s)?;
            if make {
                mkdir_at(&at, &name)?;
            }
            at = open_at(&at, &name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
        }
        Ok(at)
    }

    fn split(steps: &[OsString]) -> io::Result<(&[OsString], CString)> {
        let (last, dirs) = steps.split_last().ok_or_else(super::outside)?;
        Ok((dirs, c(last)?))
    }

    pub fn open_file(root: &Path, steps: &[OsString]) -> io::Result<std::fs::File> {
        let (dirs, name) = split(steps)?;
        let dir = walk(root, dirs, false)?;
        // Not blocking: a pipe a member left there has no writer.
        open_at(&dir, &name, libc::O_RDONLY | libc::O_NONBLOCK, 0).map(Into::into)
    }

    pub fn is_dir(root: &Path, steps: &[OsString]) -> bool {
        walk(root, steps, false).is_ok()
    }

    /// The type and permission bits of `name` in `dir`, of a link itself.
    #[allow(clippy::unnecessary_cast)] // `mode_t` is `u16` on macOS.
    fn kind_at(dir: &OwnedFd, name: &CStr) -> io::Result<(libc::mode_t, u32)> {
        // SAFETY: a zeroed `stat` is a valid one, and the call only writes it.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: as in `open_at`.
        ok(unsafe {
            libc::fstatat(
                dir.as_raw_fd(),
                name.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        })?;
        Ok((st.st_mode & libc::S_IFMT, st.st_mode as u32 & 0o777))
    }

    pub fn exists(root: &Path, steps: &[OsString]) -> bool {
        split(steps)
            .and_then(|(dirs, name)| kind_at(&walk(root, dirs, false)?, &name))
            .is_ok()
    }

    pub fn write(root: &Path, steps: &[OsString], data: &[u8]) -> io::Result<()> {
        let (dirs, name) = split(steps)?;
        let dir = walk(root, dirs, true)?;
        let tmp = c(&super::temp_name())?;
        let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL;
        let mut file = std::fs::File::from(open_at(&dir, &tmp, flags, 0o600)?);
        let done = file
            .write_all(data)
            .and_then(|()| file.set_permissions(std::fs::Permissions::from_mode(0o644)))
            .and_then(|()| {
                // SAFETY: as in `open_at`.
                ok(unsafe {
                    libc::renameat(
                        dir.as_raw_fd(),
                        tmp.as_ptr(),
                        dir.as_raw_fd(),
                        name.as_ptr(),
                    )
                })
            });
        if done.is_err() {
            // SAFETY: as in `open_at`.
            unsafe { libc::unlinkat(dir.as_raw_fd(), tmp.as_ptr(), 0) };
        }
        done
    }

    pub fn make_dir(root: &Path, steps: &[OsString], open: bool) -> io::Result<()> {
        let dir = std::fs::File::from(walk(root, steps, true)?);
        if open && dir.metadata()?.permissions().mode() & 0o777 != 0o777 {
            dir.set_permissions(std::fs::Permissions::from_mode(0o777))?;
        }
        Ok(())
    }

    pub fn open_tree(dir: &Path) -> io::Result<()> {
        // An entry only the host can replace: by name.
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o777))?;
        open_entries(root_fd(dir)?, 1)
    }

    fn open_entries(dir: OwnedFd, depth: usize) -> io::Result<()> {
        if depth > MAX_DEPTH {
            return Ok(());
        }
        for name in names(&dir)? {
            let Ok((kind, mode)) = kind_at(&dir, &name) else {
                continue;
            };
            if kind == libc::S_IFDIR {
                if mode != 0o777 {
                    let _ = chmod_at(&dir, &name, 0o777);
                }
                if let Ok(d) = open_at(&dir, &name, libc::O_RDONLY | libc::O_DIRECTORY, 0) {
                    let _ = open_entries(d, depth + 1);
                }
            } else if kind == libc::S_IFREG && mode | 0o666 != mode {
                let _ = chmod_at(&dir, &name, mode | 0o666);
            }
        }
        Ok(())
    }

    /// The mode of `name` in `dir`, never of what a link names.
    #[cfg(target_os = "linux")]
    fn chmod_at(dir: &OwnedFd, name: &CStr, mode: u32) -> io::Result<()> {
        // `O_PATH` needs no permission on the file, and `/proc/self/fd` then
        // names what was opened.
        let fd = open_at(dir, name, libc::O_PATH, 0)?;
        let at = format!("/proc/self/fd/{}", fd.as_raw_fd());
        let opened = std::fs::File::from(fd);
        if opened.metadata()?.file_type().is_symlink() {
            return Ok(());
        }
        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(mode))
    }

    #[cfg(not(target_os = "linux"))]
    fn chmod_at(dir: &OwnedFd, name: &CStr, mode: u32) -> io::Result<()> {
        // SAFETY: as in `open_at`.
        ok(unsafe {
            libc::fchmodat(
                dir.as_raw_fd(),
                name.as_ptr(),
                mode as libc::mode_t,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        })
    }

    /// What is in `dir`.
    fn names(dir: &OwnedFd) -> io::Result<Vec<CString>> {
        let fd = dir.try_clone()?.into_raw_fd();
        // SAFETY: `fd` is an open directory this function owns; `fdopendir`
        // takes it over when it succeeds.
        let stream = unsafe { libc::fdopendir(fd) };
        if stream.is_null() {
            let e = io::Error::last_os_error();
            // SAFETY: it was not taken over.
            drop(unsafe { OwnedFd::from_raw_fd(fd) });
            return Err(e);
        }
        let mut out = Vec::new();
        loop {
            // SAFETY: `stream` is open, and only this loop reads it.
            let entry = unsafe { libc::readdir(stream) };
            if entry.is_null() {
                break;
            }
            // SAFETY: an entry's name is a C string, valid until the next
            // `readdir`.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            if name != c"." && name != c".." {
                out.push(name.to_owned());
            }
        }
        // SAFETY: `stream` is open and not used again.
        unsafe { libc::closedir(stream) };
        Ok(out)
    }
}

/// Without `openat`: each step is looked at before it is used.
#[cfg(not(unix))]
mod imp {
    use std::ffi::OsString;
    use std::io;
    use std::path::{Path, PathBuf};

    fn walk(root: &Path, steps: &[OsString], make: bool) -> io::Result<PathBuf> {
        let mut at = root.to_path_buf();
        for s in steps {
            at.push(s);
            if make && std::fs::symlink_metadata(&at).is_err() {
                std::fs::create_dir(&at)?;
            }
            // A link (a junction too) is not a directory here.
            if !std::fs::symlink_metadata(&at)?.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "not a directory",
                ));
            }
        }
        Ok(at)
    }

    fn entry(root: &Path, steps: &[OsString], make: bool) -> io::Result<PathBuf> {
        let (last, dirs) = steps.split_last().ok_or_else(super::outside)?;
        Ok(walk(root, dirs, make)?.join(last))
    }

    pub fn open_file(root: &Path, steps: &[OsString]) -> io::Result<std::fs::File> {
        let p = entry(root, steps, false)?;
        if !std::fs::symlink_metadata(&p)?.is_file() {
            return Err(super::not_a_file());
        }
        std::fs::File::open(p)
    }

    pub fn is_dir(root: &Path, steps: &[OsString]) -> bool {
        walk(root, steps, false).is_ok()
    }

    pub fn exists(root: &Path, steps: &[OsString]) -> bool {
        entry(root, steps, false).is_ok_and(|p| std::fs::symlink_metadata(p).is_ok())
    }

    pub fn write(root: &Path, steps: &[OsString], data: &[u8]) -> io::Result<()> {
        let p = entry(root, steps, true)?;
        let tmp = p.with_file_name(super::temp_name());
        std::fs::write(&tmp, data)
            .and_then(|()| std::fs::rename(&tmp, &p))
            .inspect_err(|_| {
                let _ = std::fs::remove_file(&tmp);
            })
    }

    pub fn make_dir(root: &Path, steps: &[OsString], _open: bool) -> io::Result<()> {
        walk(root, steps, true).map(drop)
    }

    pub fn open_tree(_dir: &Path) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    /// A directory a member writes to, and a file of the host's next to it.
    fn setup() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let (root, host) = (dir.path().join("work"), dir.path().join("host"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&host).unwrap();
        std::fs::write(host.join("key"), b"private").unwrap();
        std::fs::set_permissions(host.join("key"), std::fs::Permissions::from_mode(0o600)).unwrap();
        (dir, root, host)
    }

    fn mode(p: &Path) -> u32 {
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn only_regular_files_inside_the_directory_are_read() {
        use std::io::Read as _;
        let (_dir, root, host) = setup();
        std::fs::create_dir_all(root.join("out")).unwrap();
        std::fs::write(root.join("out/r.bin"), b"mine").unwrap();
        let mut got = String::new();
        open_file(&root, "./out/r.bin")
            .unwrap()
            .read_to_string(&mut got)
            .unwrap();
        assert_eq!(got, "mine");
        symlink(host.join("key"), root.join("link")).unwrap();
        symlink(&host, root.join("dir")).unwrap();
        let absolute = host.join("key").display().to_string();
        for rel in [
            "link",
            "dir/key",
            "../host/key",
            "out/../../host/key",
            &absolute,
            "",
            "out",
        ] {
            assert!(open_file(&root, rel).is_err(), "{rel:?}");
        }
        assert!(exists(&root, "link") && !exists(&root, "dir/key"));
        assert!(is_dir(&root, "out") && !is_dir(&root, "dir"));
        // A pipe nobody writes to does not hold the host.
        let pipe = CString::new(root.join("pipe").display().to_string()).unwrap();
        // SAFETY: a C string, for the length of the call.
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o644) }, 0);
        assert!(open_file(&root, "pipe").is_err());
    }

    #[test]
    fn a_write_replaces_a_link_and_never_goes_through_one() {
        let (_dir, root, host) = setup();
        symlink(host.join("key"), root.join("go")).unwrap();
        write(&root, "go", b"go\n").unwrap();
        assert_eq!(std::fs::read(root.join("go")).unwrap(), b"go\n");
        assert!(!root.join("go").is_symlink());
        assert_eq!(std::fs::read(host.join("key")).unwrap(), b"private");
        symlink(&host, root.join("dir")).unwrap();
        assert!(write(&root, "dir/new", b"x").is_err());
        assert!(write(&root, "../host/new", b"x").is_err());
        assert!(make_dir(&root, "dir", true).is_err());
        assert!(!host.join("new").exists());
        assert_ne!(mode(&host), 0o777);
        write(&root, "a/b/c", b"x").unwrap();
        assert_eq!(std::fs::read(root.join("a/b/c")).unwrap(), b"x");
        // Nothing half written is left.
        let left = std::fs::read_dir(&root).unwrap().flatten();
        assert!(!left.map(|e| e.file_name()).any(|n| {
            let n = n.to_string_lossy().into_owned();
            n.ends_with(".tmp")
        }));
    }

    #[test]
    fn opening_a_tree_changes_nothing_a_link_in_it_names() {
        let (_dir, root, host) = setup();
        std::fs::create_dir_all(root.join("ro/deep")).unwrap();
        std::fs::write(root.join("ro/deep/run"), b"x").unwrap();
        std::fs::set_permissions(
            root.join("ro/deep/run"),
            std::fs::Permissions::from_mode(0o100),
        )
        .unwrap();
        std::fs::set_permissions(root.join("ro"), std::fs::Permissions::from_mode(0o500)).unwrap();
        symlink(host.join("key"), root.join("file")).unwrap();
        symlink(&host, root.join("dir")).unwrap();
        let before = mode(&host);
        open_tree(&root).unwrap();
        assert_eq!(mode(&root.join("ro")), 0o777);
        assert_eq!(mode(&root.join("ro/deep/run")), 0o766);
        assert_eq!(mode(&host.join("key")), 0o600);
        assert_eq!(mode(&host), before);
        // Nor one in place of the tree itself.
        open_tree(&root.join("dir")).unwrap();
        assert_eq!(mode(&host), before);
    }
}
