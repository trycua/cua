// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Mount points a root process can take from a less trusted caller.
//!
//! A path means something else every time the kernel resolves it: the caller
//! may own a folder on the way and swap it, or the target, for a symbolic
//! link between a check and the mount. So the path is resolved once, one
//! folder at a time from `/`, following no link ([`walk`]). Every check reads
//! the folder that was opened, and the mount is made on that folder
//! ([`MountPoint`]), whatever its path names by then.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

/// Mode of the folders [`Walk::create`] makes.
const CREATED_MODE: libc::mode_t = 0o755;

/// The folder names of `path`: absolute, not `/`, with no `.` or `..`, no
/// control characters (a NUL ends a C string; a newline ends a record in a
/// list of paths) and valid UTF-8.
pub fn components(path: &Path) -> Result<Vec<CString>, String> {
    let refuse =
        || format!("{path:?}: use an absolute path without `.`, `..` or control characters");
    let text = path
        .to_str()
        .filter(|t| t.starts_with('/') && !t.bytes().any(|b| b.is_ascii_control()))
        .ok_or_else(refuse)?;
    let names = names(text).ok_or_else(refuse)?;
    if names.is_empty() {
        return Err(refuse());
    }
    Ok(names)
}

fn names(text: &str) -> Option<Vec<CString>> {
    text.split('/')
        .filter(|name| !name.is_empty())
        .map(|name| match name {
            "." | ".." => None,
            name => CString::new(name).ok(),
        })
        .collect()
}

fn check(rc: libc::c_int) -> io::Result<libc::c_int> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}

/// Opens the folder `name` in `dir` (`None`: the root folder), never through
/// a symbolic link.
fn open_dir(dir: Option<&OwnedFd>, name: &CString) -> io::Result<OwnedFd> {
    let at = dir.map_or(libc::AT_FDCWD, |d| d.as_raw_fd());
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: a live descriptor (or AT_FDCWD) and a NUL-terminated name.
    let fd = check(unsafe { libc::openat(at, name.as_ptr(), flags) })?;
    // SAFETY: a descriptor just opened, owned by nobody else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn open_root() -> Result<OwnedFd, String> {
    open_dir(None, &CString::new("/").expect("no NUL")).map_err(|e| format!("/: {e}"))
}

fn explain(at: &Path, e: &io::Error) -> String {
    match e.raw_os_error() {
        // O_DIRECTORY | O_NOFOLLOW on a link is one or the other, by system.
        Some(libc::ENOTDIR | libc::ELOOP) => format!(
            "{} is not a directory (symbolic links are not followed)",
            at.display()
        ),
        _ => format!("{}: {e}", at.display()),
    }
}

fn stat(dir: &OwnedFd) -> io::Result<libc::stat> {
    // SAFETY: an all-zero stat is a valid value to be filled in.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: a live descriptor and a stat to fill.
    check(unsafe { libc::fstat(dir.as_raw_fd(), &mut st) })?;
    Ok(st)
}

fn stat_at(dir: &OwnedFd, name: &CString) -> io::Result<libc::stat> {
    // SAFETY: an all-zero stat is a valid value to be filled in.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: a live descriptor, a NUL-terminated name and a stat to fill.
    check(unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })?;
    Ok(st)
}

fn same(a: &libc::stat, b: &libc::stat) -> bool {
    a.st_dev == b.st_dev && a.st_ino == b.st_ino
}

fn is_empty(dir: &OwnedFd) -> io::Result<bool> {
    use std::os::fd::IntoRawFd as _;
    // A descriptor of its own: `closedir` closes it.
    let fd = open_dir(Some(dir), &CString::new(".").expect("no NUL"))?.into_raw_fd();
    // SAFETY: an open directory descriptor, handed over to the stream.
    let stream = unsafe { libc::fdopendir(fd) };
    if stream.is_null() {
        let e = io::Error::last_os_error();
        // SAFETY: `fdopendir` failed, so the descriptor is still ours.
        unsafe { libc::close(fd) };
        return Err(e);
    }
    let mut empty = true;
    loop {
        // SAFETY: a live stream used by this thread only.
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            break;
        }
        // SAFETY: an entry of the stream, whose name is NUL-terminated.
        let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
        if name.to_bytes() != b"." && name.to_bytes() != b".." {
            empty = false;
            break;
        }
    }
    // SAFETY: a live stream, not used after this.
    unsafe { libc::closedir(stream) };
    Ok(empty)
}

/// Makes the folder `name` in `parent` and gives it to `owner`.
fn make_dir(
    parent: &OwnedFd,
    name: &CString,
    owner: Option<(u32, u32)>,
) -> Result<OwnedFd, String> {
    let text = |e: io::Error| e.to_string();
    // Private until it has been checked.
    // SAFETY: a live descriptor and a NUL-terminated name.
    check(unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) }).map_err(text)?;
    let dir = open_dir(Some(parent), name).map_err(text)?;
    // Whoever may write to the parent can have put another folder here since.
    // One that is empty and private to this process is no different from the
    // one just made (they could have removed it and made their own); any
    // other must not be given away.
    let st = stat(&dir).map_err(text)?;
    // SAFETY: geteuid never fails.
    let me = unsafe { libc::geteuid() };
    if st.st_uid != me || st.st_mode & 0o077 != 0 || !is_empty(&dir).map_err(text)? {
        return Err("the folder was replaced while it was being made".into());
    }
    if let Some((uid, gid)) = owner {
        // SAFETY: a live descriptor.
        check(unsafe { libc::fchown(dir.as_raw_fd(), uid, gid) }).map_err(text)?;
    }
    // SAFETY: a live descriptor.
    check(unsafe { libc::fchmod(dir.as_raw_fd(), CREATED_MODE) }).map_err(text)?;
    Ok(dir)
}

/// A path opened as far as it exists.
#[derive(Debug)]
pub struct Walk {
    path: PathBuf,
    /// The deepest folder that exists, and where it is.
    dir: OwnedFd,
    at: PathBuf,
    /// The folder it is in, and its name there (`None` for `/`).
    parent: Option<(OwnedFd, CString)>,
    /// What is missing below it.
    missing: Vec<CString>,
}

/// Opens `path` one folder at a time from `/`. A symbolic link anywhere on
/// the way is an error; folders missing at the end are not.
pub fn walk(path: &Path) -> Result<Walk, String> {
    let names = components(path)?;
    let mut walk = Walk {
        path: path.to_path_buf(),
        dir: open_root()?,
        at: PathBuf::from("/"),
        parent: None,
        missing: vec![],
    };
    let mut names = names.into_iter();
    while let Some(name) = names.next() {
        match open_dir(Some(&walk.dir), &name) {
            Ok(dir) => walk.enter(dir, name),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                walk.missing = std::iter::once(name).chain(names).collect();
                break;
            }
            Err(e) => return Err(explain(&walk.join(&name), &e)),
        }
    }
    Ok(walk)
}

impl Walk {
    fn join(&self, name: &CString) -> PathBuf {
        self.at.join(std::ffi::OsStr::from_bytes(name.as_bytes()))
    }

    fn enter(&mut self, dir: OwnedFd, name: CString) {
        self.at = self.join(&name);
        let parent = std::mem::replace(&mut self.dir, dir);
        self.parent = Some((parent, name));
    }

    /// Whether the whole path exists.
    pub fn exists(&self) -> bool {
        self.missing.is_empty()
    }

    /// The deepest folder that exists: the target, or what it would be
    /// created in.
    pub fn nearest(&self) -> &Path {
        &self.at
    }

    /// Who owns [`Walk::nearest`].
    pub fn nearest_uid(&self) -> Result<u32, String> {
        stat(&self.dir)
            .map(|st| st.st_uid)
            .map_err(|e| format!("{}: {e}", self.at.display()))
    }

    /// The mount point, once the folders that are missing are made (each
    /// owned by `owner`, or by this process).
    pub fn create(mut self, owner: Option<(u32, u32)>) -> Result<MountPoint, String> {
        for name in std::mem::take(&mut self.missing) {
            let dir = make_dir(&self.dir, &name, owner)
                .map_err(|e| format!("{}: {e}", self.join(&name).display()))?;
            self.enter(dir, name);
        }
        let (parent, leaf) = self.parent.ok_or("/ is not a mount point")?;
        Ok(MountPoint {
            path: self.path,
            parent,
            leaf,
            dir: self.dir,
        })
    }
}

/// A folder to mount on, held open together with the folder it is in.
#[derive(Debug)]
pub struct MountPoint {
    path: PathBuf,
    parent: OwnedFd,
    leaf: CString,
    /// The folder itself: under the mount, once there is one.
    dir: OwnedFd,
}

impl MountPoint {
    /// The path it was opened at.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Opens the folder `below` this one (empty: this one) as it is now, so
    /// inside a mount made here. Follows no symbolic link.
    pub fn open_below(&self, below: &Path) -> Result<OwnedFd, String> {
        let names = below
            .to_str()
            .filter(|t| !t.starts_with('/'))
            .and_then(names)
            .ok_or_else(|| format!("{below:?}: not a folder below a mount point"))?;
        let mut at = self.path.clone();
        let mut dir = open_dir(Some(&self.parent), &self.leaf).map_err(|e| explain(&at, &e))?;
        for name in names {
            at.push(std::ffi::OsStr::from_bytes(name.as_bytes()));
            dir = open_dir(Some(&dir), &name).map_err(|e| explain(&at, &e))?;
        }
        Ok(dir)
    }

    /// An error when the folder is no longer where it was opened. What is
    /// mounted here is unmounted by its place in the parent folder, so a
    /// folder moved away must not be mounted on.
    fn still_in_place(&self) -> io::Result<()> {
        if same(&stat(&self.dir)?, &stat_at(&self.parent, &self.leaf)?) {
            Ok(())
        } else {
            Err(io::Error::other("the folder was moved or replaced"))
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux::{bind, unmount};

#[cfg(target_os = "linux")]
mod linux {
    use std::ptr::null;

    use super::*;

    /// A path that names an open folder and nothing else: the kernel goes
    /// from the descriptor straight to the folder. The final `.` keeps the
    /// descriptor's own link out of the last place, where a call may refuse
    /// to follow one.
    fn fd_path(dir: &OwnedFd) -> CString {
        CString::new(format!("/proc/self/fd/{}/.", dir.as_raw_fd())).expect("no NUL")
    }

    /// `umount2` of `leaf` in `parent`. `UMOUNT_NOFOLLOW`: a link at `leaf`
    /// is an error. The link of the parent's descriptor is not in the last
    /// place, so it still resolves.
    fn unmount_in(parent: &OwnedFd, leaf: &CString, flags: libc::c_int) -> io::Result<()> {
        let mut path = format!("/proc/self/fd/{}/", parent.as_raw_fd()).into_bytes();
        path.extend_from_slice(leaf.as_bytes());
        let path = CString::new(path)?;
        // SAFETY: a NUL-terminated path.
        check(unsafe { libc::umount2(path.as_ptr(), flags | libc::UMOUNT_NOFOLLOW) }).map(|_| ())
    }

    /// Whether `e` says that nothing was mounted there.
    fn not_mounted(e: &io::Error) -> bool {
        matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOENT))
    }

    impl MountPoint {
        /// `st_mode` of the folder.
        #[cfg(feature = "fuse")]
        pub(crate) fn mode(&self) -> io::Result<u32> {
            stat(&self.dir).map(|st| st.st_mode)
        }

        /// `mount(2)` of a new filesystem on the folder.
        #[cfg(feature = "fuse")]
        pub(crate) fn mount(
            &self,
            source: &str,
            fstype: &str,
            flags: libc::c_ulong,
            data: &str,
        ) -> io::Result<()> {
            self.still_in_place()?;
            let (source, fstype, data) = (
                CString::new(source)?,
                CString::new(fstype)?,
                CString::new(data)?,
            );
            // SAFETY: NUL-terminated strings that outlive the call.
            check(unsafe {
                libc::mount(
                    source.as_ptr(),
                    fd_path(&self.dir).as_ptr(),
                    fstype.as_ptr(),
                    flags,
                    data.as_ptr().cast(),
                )
            })
            .map(|_| ())
        }

        /// Unmounts what is mounted here, lazily when it is busy. Fine when
        /// nothing is.
        pub fn unmount(&self) -> io::Result<()> {
            unmount_in(&self.parent, &self.leaf, 0)
                .or_else(|e| match e.raw_os_error() {
                    Some(libc::EBUSY) => unmount_in(&self.parent, &self.leaf, libc::MNT_DETACH),
                    _ => Err(e),
                })
                .or_else(|e| if not_mounted(&e) { Ok(()) } else { Err(e) })
        }
    }

    /// Bind-mounts the open folder `source` on `at`.
    pub fn bind(source: &OwnedFd, at: &MountPoint, read_only: bool) -> io::Result<()> {
        at.still_in_place()?;
        // SAFETY: NUL-terminated paths; null for the unused arguments.
        check(unsafe {
            libc::mount(
                fd_path(source).as_ptr(),
                fd_path(&at.dir).as_ptr(),
                null(),
                libc::MS_BIND,
                null(),
            )
        })?;
        if !read_only {
            return Ok(());
        }
        let made = remount_read_only(source, at);
        if made.is_err() {
            let _ = unmount_in(&at.parent, &at.leaf, libc::MNT_DETACH);
        }
        made
    }

    /// Makes the bind of `source` just made on `at` read-only.
    fn remount_read_only(source: &OwnedFd, at: &MountPoint) -> io::Result<()> {
        // The root of the new mount, which `at.dir` is now under.
        let root = open_dir(Some(&at.parent), &at.leaf)?;
        if !same(&stat(&root)?, &stat(source)?) {
            return Err(io::Error::other("the folder was moved or replaced"));
        }
        // Preserve nodev, nosuid, and noatime so a root bind remount never
        // strips those per-mount flags.
        let flags = libc::MS_BIND
            | libc::MS_REMOUNT
            | libc::MS_RDONLY
            | libc::MS_NODEV
            | libc::MS_NOSUID
            | libc::MS_NOATIME;
        // SAFETY: a NUL-terminated path; null for the unused arguments.
        check(unsafe { libc::mount(null(), fd_path(&root).as_ptr(), null(), flags, null()) })
            .map(|_| ())
    }

    /// Lazily unmounts what is mounted at `path`, following no symbolic link
    /// on the way there. Fine when nothing is.
    pub fn unmount(path: &Path) -> Result<(), String> {
        let mut names = components(path)?;
        let leaf = names.pop().expect("a path has a name");
        let mut dir = open_root()?;
        let mut at = PathBuf::from("/");
        for name in names {
            at.push(std::ffi::OsStr::from_bytes(name.as_bytes()));
            dir = match open_dir(Some(&dir), &name) {
                Ok(dir) => dir,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(explain(&at, &e)),
            };
        }
        // Not opened: a dead mount cannot be.
        match unmount_in(&dir, &leaf, libc::MNT_DETACH) {
            Err(e) if !not_mounted(&e) => Err(format!("{}: {e}", path.display())),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};

    /// A temporary folder by its real path (macOS: `/var` is a link).
    fn scratch() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        (dir, path)
    }

    fn inode(path: &Path) -> (u64, u64) {
        let m = std::fs::symlink_metadata(path).unwrap();
        (m.dev(), m.ino())
    }

    fn opened(dir: &OwnedFd) -> (u64, u64) {
        let m = std::fs::File::from(dir.try_clone().unwrap())
            .metadata()
            .unwrap();
        (m.dev(), m.ino())
    }

    #[test]
    fn only_plain_absolute_paths_are_taken() {
        for good in ["/a", "/a/b c", "/a//b/", "/a/..b", "/a/b."] {
            assert!(components(Path::new(good)).is_ok(), "{good}");
        }
        for bad in [
            "", "/", "//", "a", "a/b", ".", "/a/..", "/a/../b", "/..", "/a/./b", "/a/.", "/a\0b",
            "/a\n/etc", "/a\r", "/a\x7f",
        ] {
            assert!(components(Path::new(bad)).is_err(), "{bad:?}");
            assert!(walk(Path::new(bad)).is_err(), "{bad:?}");
        }
        let not_utf8 = std::ffi::OsStr::from_bytes(b"/a\xff");
        assert!(components(Path::new(not_utf8)).is_err());
    }

    #[test]
    fn a_link_is_refused_wherever_it_is_on_the_path() {
        let (_keep, dir) = scratch();
        let real = dir.join("real");
        std::fs::create_dir_all(real.join("sub")).unwrap();
        symlink(&real, dir.join("link")).unwrap();
        symlink("/etc", dir.join("etc")).unwrap();
        symlink(dir.join("nowhere"), dir.join("dangling")).unwrap();
        std::fs::write(dir.join("file"), b"x").unwrap();
        for bad in [
            "link",
            "link/",
            "link/sub",
            "link/new",
            "link/new/deeper",
            "etc",
            "etc/new",
            "dangling",
            "dangling/new",
            "file",
            "file/new",
        ] {
            let e = walk(&dir.join(bad)).unwrap_err();
            assert!(e.contains("not a directory"), "{bad}: {e}");
        }
        assert!(!real.join("new").exists());
        assert!(!dir.join("nowhere").exists());
        let ok = walk(&real.join("sub")).unwrap();
        assert!(ok.exists());
        assert_eq!(opened(&ok.dir), inode(&real.join("sub")));
    }

    #[test]
    fn missing_folders_are_made_in_the_folder_that_was_checked() {
        let (_keep, dir) = scratch();
        let (home, other) = (dir.join("home"), dir.join("other"));
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&other).unwrap();
        let target = home.join("a/b");
        let w = walk(&target).unwrap();
        assert!(!w.exists());
        assert_eq!(w.nearest(), home);
        assert_eq!(
            w.nearest_uid().unwrap(),
            std::fs::metadata(&home).unwrap().uid()
        );
        // The caller swaps the checked folder for a link to another one.
        std::fs::rename(&home, dir.join("moved")).unwrap();
        symlink(&other, &home).unwrap();
        let at = w.create(None).unwrap();
        assert_eq!(std::fs::read_dir(&other).unwrap().count(), 0);
        let made = dir.join("moved/a/b");
        assert_eq!(opened(&at.dir), inode(&made));
        let mode = std::fs::metadata(&made).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
    }

    #[test]
    fn a_name_taken_after_the_check_is_not_used() {
        let (_keep, dir) = scratch();
        let secret = dir.join("secret");
        std::fs::create_dir(&secret).unwrap();
        // A link and a folder planted where the missing one was to go.
        for plant_link in [true, false] {
            let target = dir.join(format!("new-{plant_link}"));
            let w = walk(&target).unwrap();
            if plant_link {
                symlink(&secret, &target).unwrap();
            } else {
                std::fs::create_dir(&target).unwrap();
            }
            assert!(w.create(None).is_err());
        }
        assert_eq!(std::fs::read_dir(&secret).unwrap().count(), 0);
    }

    #[test]
    fn a_folder_moved_away_is_noticed() {
        let (_keep, dir) = scratch();
        let target = dir.join("t");
        std::fs::create_dir(&target).unwrap();
        let at = walk(&target).unwrap().create(None).unwrap();
        at.still_in_place().unwrap();
        std::fs::rename(&target, dir.join("moved")).unwrap();
        assert!(at.still_in_place().is_err());
        symlink(dir.join("moved"), &target).unwrap();
        assert!(at.still_in_place().is_err());
        std::fs::remove_file(&target).unwrap();
        std::fs::create_dir(&target).unwrap();
        assert!(at.still_in_place().is_err());
    }

    #[test]
    fn folders_below_a_mount_point_are_opened_without_links() {
        let (_keep, dir) = scratch();
        std::fs::create_dir_all(dir.join("m/a/b")).unwrap();
        symlink("/etc", dir.join("m/a/etc")).unwrap();
        let at = walk(&dir.join("m")).unwrap().create(None).unwrap();
        let open = |p: &str| at.open_below(Path::new(p));
        assert_eq!(opened(&open("").unwrap()), inode(&dir.join("m")));
        assert_eq!(opened(&open("a/b").unwrap()), inode(&dir.join("m/a/b")));
        for bad in ["a/etc", "a/missing", "../m", "a/../a", "/etc"] {
            assert!(open(bad).is_err(), "{bad}");
        }
    }
}

/// Real mounts. They need root, so they are opt-in (CUA_VOLUME_MOUNT_TEST=1)
/// and run in a mount namespace of their own thread.
#[cfg(all(test, target_os = "linux"))]
mod mount_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// Runs `test` where its mounts are seen by nobody else.
    fn isolated(test: impl FnOnce(&Path) + Send + 'static) {
        if std::env::var("CUA_VOLUME_MOUNT_TEST").as_deref() != Ok("1") {
            eprintln!("skipped: set CUA_VOLUME_MOUNT_TEST=1 and run as root");
            return;
        }
        std::thread::spawn(move || {
            // SAFETY: plain system calls on constants.
            unsafe {
                check(libc::unshare(libc::CLONE_NEWNS | libc::CLONE_FS)).unwrap();
                check(libc::mount(
                    std::ptr::null(),
                    c"/".as_ptr(),
                    std::ptr::null(),
                    libc::MS_REC | libc::MS_PRIVATE,
                    std::ptr::null(),
                ))
                .unwrap();
            }
            let dir = tempfile::tempdir().unwrap();
            test(&dir.path().canonicalize().unwrap());
        })
        .join()
        .unwrap();
    }

    fn source(dir: &Path) -> OwnedFd {
        std::fs::create_dir(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/file"), b"x").unwrap();
        let src = walk(&dir.join("src")).unwrap().create(None).unwrap();
        src.open_below(Path::new("")).unwrap()
    }

    #[test]
    fn a_bind_lands_on_the_opened_folder_and_comes_off() {
        isolated(|dir| {
            let src = source(dir);
            for read_only in [false, true] {
                let target = dir.join(format!("t/{read_only}"));
                let at = walk(&target).unwrap().create(None).unwrap();
                bind(&src, &at, read_only).unwrap();
                assert!(target.join("file").exists());
                let wrote = std::fs::write(target.join("new"), b"y");
                assert_eq!(wrote.is_err(), read_only);
                unmount(&target).unwrap();
                assert!(!target.join("file").exists());
                // Nothing is mounted any more: fine.
                unmount(&target).unwrap();
                at.unmount().unwrap();
            }
            unmount(&dir.join("missing/x")).unwrap();
        });
    }

    #[test]
    fn a_swapped_target_is_not_mounted_on() {
        isolated(|dir| {
            let src = source(dir);
            let (target, victim) = (dir.join("t"), dir.join("victim"));
            std::fs::create_dir(&victim).unwrap();
            let at = walk(&target).unwrap().create(None).unwrap();
            std::fs::rename(&target, dir.join("moved")).unwrap();
            symlink(&victim, &target).unwrap();
            assert!(bind(&src, &at, false).is_err());
            assert!(!victim.join("file").exists());
            assert!(!dir.join("moved/file").exists());
        });
    }

    #[test]
    fn a_link_to_a_mount_does_not_unmount_it() {
        isolated(|dir| {
            let src = source(dir);
            let target = dir.join("real/t");
            let at = walk(&target).unwrap().create(None).unwrap();
            bind(&src, &at, false).unwrap();
            symlink(&target, dir.join("leaf")).unwrap();
            symlink(dir.join("real"), dir.join("middle")).unwrap();
            // The kernel refuses a link in the last place (EINVAL: not a
            // mount point), the walk one before it.
            let _ = unmount(&dir.join("leaf"));
            assert!(unmount(&dir.join("middle/t")).is_err());
            assert!(target.join("file").exists());
            unmount(&target).unwrap();
            assert!(!target.join("file").exists());
        });
    }

    #[test]
    fn a_busy_mount_is_detached() {
        isolated(|dir| {
            let src = source(dir);
            let target = dir.join("t");
            let at = walk(&target).unwrap().create(None).unwrap();
            bind(&src, &at, false).unwrap();
            let _open = std::fs::File::open(target.join("file")).unwrap();
            at.unmount().unwrap();
            assert!(!target.join("file").exists());
        });
    }
}
