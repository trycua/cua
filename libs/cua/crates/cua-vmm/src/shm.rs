//! Directories of this user's own in `/dev/shm`, for VM memory on its way
//! from one process to another.
//!
//! `/dev/shm` is writable by every local user, so another one can make any
//! name in it first: as a symlink into a directory of theirs, or as a
//! directory they can write to. Guest memory never goes into either.

use std::path::PathBuf;

/// `/dev/shm/<prefix>-<uid>`, made when missing. `None` where there is no
/// `/dev/shm` (not Linux), or when that name is not this user's own private
/// directory; callers then stage on disk, under their own state root.
#[cfg(unix)]
pub(crate) fn user_dir(prefix: &str) -> Option<PathBuf> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let dir = PathBuf::from(format!("/dev/shm/{prefix}-{uid}"));
    match private_dir(&dir, uid) {
        Ok(()) => Some(dir),
        Err(e) => {
            tracing::warn!(dir = %dir.display(), error = %e, "not staging VM memory in /dev/shm");
            None
        }
    }
}

#[cfg(not(unix))]
pub(crate) fn user_dir(_prefix: &str) -> Option<PathBuf> {
    None
}

/// Makes `dir` as a directory only `uid` (this process's user) can use, or
/// checks that it is one: no symlink, owned by `uid`, mode 0700. One of
/// `uid`'s that others could only read (earlier versions made it with the
/// umask's mode) is closed to them; one others could write to is refused,
/// as its contents may be theirs. The parent has to keep other users from
/// replacing `dir` afterwards.
#[cfg(unix)]
fn private_dir(dir: &std::path::Path, uid: libc::uid_t) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};

    let refused = |why: String| {
        Err(Error::new(
            ErrorKind::PermissionDenied,
            format!("{} is refused: {why}", dir.display()),
        ))
    };
    let parent = std::fs::metadata(dir.parent().unwrap_or(dir))?;
    if parent.uid() != 0 && parent.uid() != uid {
        return refused(format!("its parent belongs to user {}", parent.uid()));
    }
    // Writable by others is fine only with the sticky bit, as `/dev/shm`.
    if parent.mode() & 0o022 != 0 && parent.mode() & 0o1000 == 0 {
        return refused("other users can replace it".into());
    }
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    // Checked and changed through one descriptor, never by name again.
    let open = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)
        .map_err(|e| {
            Error::new(
                e.kind(),
                format!(
                    "{} is refused: it is no directory this user can open (a symlink?): {e}",
                    dir.display()
                ),
            )
        })?;
    let is = open.metadata()?;
    if is.uid() != uid {
        return refused(format!("it belongs to user {}, not {uid}", is.uid()));
    }
    if is.mode() & 0o022 != 0 {
        return refused(format!(
            "other users can write to it (mode {:o})",
            is.mode() & 0o7777
        ));
    }
    if is.mode() & 0o7777 != 0o700 {
        open.set_permissions(std::fs::Permissions::from_mode(0o700))?;
        let now = open.metadata()?.mode() & 0o7777;
        if now != 0o700 {
            return refused(format!("its mode stays {now:o}"));
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::Path;

    fn me() -> libc::uid_t {
        // SAFETY: `geteuid` has no preconditions and cannot fail.
        unsafe { libc::geteuid() }
    }

    fn mode(p: &Path) -> u32 {
        std::fs::metadata(p).unwrap().mode() & 0o7777
    }

    fn chmod(p: &Path, mode: u32) {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_missing_directory_is_made_private_and_reused() {
        let shm = tempfile::tempdir().unwrap();
        chmod(shm.path(), 0o1777);
        let dir = shm.path().join("cua-qemu-1");
        private_dir(&dir, me()).unwrap();
        assert_eq!(mode(&dir), 0o700);
        std::fs::write(dir.join("vm.mig"), b"ram").unwrap();
        private_dir(&dir, me()).unwrap();
        assert!(dir.join("vm.mig").exists());
    }

    #[test]
    fn a_symlink_is_refused_and_its_target_left_alone() {
        let shm = tempfile::tempdir().unwrap();
        let target = shm.path().join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        chmod(&target, 0o755);
        let dir = shm.path().join("cua-qemu-1");
        std::os::unix::fs::symlink(&target, &dir).unwrap();
        let err = private_dir(&dir, me()).unwrap_err().to_string();
        assert!(err.contains("refused"), "{err}");
        assert_eq!(mode(&target), 0o755);
        // One that points at nothing makes nothing there either.
        let dangling = shm.path().join("cua-qemu-2");
        std::os::unix::fs::symlink(shm.path().join("nowhere"), &dangling).unwrap();
        assert!(private_dir(&dangling, me()).is_err());
        assert!(!shm.path().join("nowhere").exists());
    }

    #[test]
    fn a_plain_file_is_refused() {
        let shm = tempfile::tempdir().unwrap();
        let file = shm.path().join("cua-qemu-1");
        std::fs::write(&file, b"x").unwrap();
        assert!(private_dir(&file, me()).is_err());
    }

    #[test]
    fn one_others_can_write_to_is_refused() {
        let shm = tempfile::tempdir().unwrap();
        let dir = shm.path().join("cua-qemu-1");
        std::fs::create_dir(&dir).unwrap();
        for bad in [0o777, 0o1777, 0o770, 0o702] {
            chmod(&dir, bad);
            let err = private_dir(&dir, me()).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
            assert!(err.to_string().contains("can write to it"), "{err}");
            assert_eq!(mode(&dir), bad, "not adopted");
        }
    }

    #[test]
    fn one_others_can_only_read_is_closed_to_them() {
        let shm = tempfile::tempdir().unwrap();
        let dir = shm.path().join("cua-qemu-1");
        std::fs::create_dir(&dir).unwrap();
        chmod(&dir, 0o755);
        private_dir(&dir, me()).unwrap();
        assert_eq!(mode(&dir), 0o700);
    }

    /// The directory is this test's own, checked as if for another user.
    #[test]
    fn another_users_directory_is_refused() {
        // Under a directory of root's, so that only `dir`'s owner is wrong.
        if me() == 0 {
            return;
        }
        let shm = tempfile::tempdir_in("/tmp").unwrap();
        chmod(shm.path(), 0o755);
        let err = private_dir(shm.path(), me() + 1).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(
            err.to_string()
                .contains(&format!("it belongs to user {}", me())),
            "{err}"
        );
        assert_eq!(mode(shm.path()), 0o755, "left alone");
    }

    #[test]
    fn a_parent_that_lets_others_replace_it_is_refused() {
        let shm = tempfile::tempdir().unwrap();
        chmod(shm.path(), 0o777);
        let dir = shm.path().join("cua-qemu-1");
        let err = private_dir(&dir, me()).unwrap_err().to_string();
        assert!(err.contains("replace it"), "{err}");
        assert!(!dir.exists());
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn there_is_no_dev_shm_elsewhere() {
        assert_eq!(user_dir("cua-qemu"), None);
    }
}
