//! The cua home and the test guard.
//!
//! [`cua_home`] is `$CUA_HOME`, else `$HOME/.cua` (`%USERPROFILE%\.cua` on
//! Windows): the directory that holds the Spaces registry, sandbox state,
//! env tokens and credentials. A non-production `CUA_ENV` (see [`env`])
//! moves the default below it (`~/.cua/envs/staging`). The Local channel
//! (see [`channel`]) has a home of its own, `~/.cua-local` (its default
//! environment is staging), with production below it
//! (`~/.cua-local/envs/prod`).
//!
//! [`guard_write`] refuses a write under the user's *real* `~/.cua` (the
//! passwd home, or on Windows the account's profile directory; never
//! `$HOME` or `USERPROFILE`) from a test process, so a test that forgets to
//! isolate `CUA_HOME` fails loudly instead of leaking state into the user's
//! Spaces app. A process is a test process when:
//!
//! - `CUA_TEST` is set to anything but `0`/`false`/empty (the Python, TS
//!   and Swift harnesses set it), or
//! - a test runner marks it: `cargo nextest` (`NEXTEST`), pytest
//!   (`PYTEST_CURRENT_TEST`, the Python binding) or `node --test`
//!   (`NODE_TEST_CONTEXT`, the TypeScript binding), or
//! - its executable is a cargo test binary (every `cargo test` unit and
//!   integration test, see [`is_cargo_test_binary`]) or a Swift test bundle
//!   (`*.xctest`, `swift test`).
//!
//! Release binaries and `cargo run` are never test processes.

use std::io;
use std::path::{Path, PathBuf};

pub mod channel;
pub mod env;
pub mod experimental;
pub mod filetable;
pub mod memory;
pub mod plan_limit;
pub mod site;
pub mod version;

/// Environment variable that marks a test process.
pub const CUA_TEST_ENV: &str = "CUA_TEST";

/// The `cua` of the app this process runs in (symlinks resolved), when
/// there is one: the `cua` an app ships and expects its daemon to run.
/// `None` outside an app (a CLI on `PATH`, a Python host). The places an
/// app ships it:
///
/// - the SwiftUI Mac app: `<Name>.app/Contents/MacOS/cua`;
/// - the Electron app on macOS: `<Name>.app/Contents/Resources/native/cua`;
/// - the Electron app on Windows and Linux: `resources/native/cua[.exe]`
///   beside the app's executable.
pub fn bundled_cua() -> Option<PathBuf> {
    bundled_cua_of(&std::env::current_exe().ok()?)
}

/// The bundled CLI's file name on this platform.
const CUA_FILE: &str = if cfg!(windows) { "cua.exe" } else { "cua" };

/// [`bundled_cua`] for the executable `exe`: the app's executable, or a
/// helper or the `cua` inside it.
pub fn bundled_cua_of(exe: &Path) -> Option<PathBuf> {
    let exe = exe.canonicalize().unwrap_or_else(|_| exe.to_path_buf());
    let file = |p: PathBuf| p.canonicalize().ok().filter(|p| p.is_file());
    // macOS: the bundle's own `cua`. A helper app inside it (Electron's
    // `Contents/Frameworks/<Name> Helper.app`) belongs to the outer bundle.
    for bundle in exe
        .ancestors()
        .filter(|d| d.extension().is_some_and(|e| e == "app"))
    {
        let contents = bundle.join("Contents");
        if let Some(cua) = file(contents.join("MacOS").join(CUA_FILE))
            .or_else(|| file(contents.join("Resources/native").join(CUA_FILE)))
        {
            return Some(cua);
        }
    }
    // Windows and Linux (Electron): `<dir>/resources/native/cua`, for the
    // app's executable in `<dir>` or that `cua` itself.
    let named = |d: Option<&Path>, n: &str| {
        d.and_then(Path::file_name)
            .is_some_and(|f| f.to_string_lossy().eq_ignore_ascii_case(n))
    };
    let dir = exe.parent()?;
    if named(Some(dir), "native") && named(dir.parent(), "resources") {
        return file(dir.join(CUA_FILE));
    }
    file(dir.join("resources/native").join(CUA_FILE))
}

/// The cua home: `$CUA_HOME`, else the channel's home for the environment
/// ([`channel::CuaChannel::env_home_dir`]): `~/.cua` (Stable, production),
/// `~/.cua/envs/staging` (Stable, staging), `~/.cua-local` (Local, staging)
/// or `~/.cua-local/envs/prod` (Local, with the `CUA_ENV=prod` opt-in, which
/// is an opt-in to the production deployment, not to Stable's home).
pub fn cua_home() -> PathBuf {
    if let Some(h) = std::env::var_os("CUA_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(h);
    }
    let (channel, env) = channel::CuaChannel::current_with_env();
    channel.env_home_dir(env)
}

/// The user's real `~/.cua`, from the account database rather than `$HOME`
/// (a test that swaps `$HOME` still resolves the real one here).
pub fn real_cua_home() -> Option<PathBuf> {
    real_home().map(|h| h.join(".cua"))
}

#[cfg(unix)]
fn real_home() -> Option<PathBuf> {
    use std::ffi::CStr;
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: getpwuid_r writes into our buffers only; the result pointer is
    // either null or points at `pwd`, whose strings live in `buf`.
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut buf = vec![0 as libc::c_char; 16 * 1024];
        let mut out: *mut libc::passwd = std::ptr::null_mut();
        let rc = libc::getpwuid_r(
            libc::getuid(),
            &mut pwd,
            buf.as_mut_ptr(),
            buf.len(),
            &mut out,
        );
        if rc != 0 || out.is_null() || pwd.pw_dir.is_null() {
            return None;
        }
        let dir = CStr::from_ptr(pwd.pw_dir).to_bytes();
        if dir.is_empty() {
            return None;
        }
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(dir)))
    }
}

/// Windows: the account's profile directory from its token (the registry's
/// ProfileImagePath), never `USERPROFILE`: a test that points `USERPROFILE`
/// at a temp dir must not make that temp dir "the real home".
#[cfg(windows)]
fn real_home() -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::TOKEN_QUERY;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows_sys::Win32::UI::Shell::GetUserProfileDirectoryW;
    // SAFETY: the token handle is ours and closed below; the buffer is
    // sized from the first call and the second writes at most `len` units.
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let mut len = 0u32;
        GetUserProfileDirectoryW(token, std::ptr::null_mut(), &mut len);
        let mut buf = vec![0u16; len as usize];
        let ok = len > 0 && GetUserProfileDirectoryW(token, buf.as_mut_ptr(), &mut len) != 0;
        CloseHandle(token);
        if !ok {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        (end > 0).then(|| PathBuf::from(OsString::from_wide(&buf[..end])))
    }
}

#[cfg(not(any(unix, windows)))]
fn real_home() -> Option<PathBuf> {
    None
}

fn truthy(v: &str) -> bool {
    let v = v.trim();
    !(v.is_empty() || v == "0" || v.eq_ignore_ascii_case("false"))
}

/// Whether this process is a test (see the crate docs).
pub fn is_test_process() -> bool {
    if std::env::var(CUA_TEST_ENV).is_ok_and(|v| truthy(&v)) {
        return true;
    }
    // cargo nextest, pytest (the Python binding) and `node --test` (the
    // TypeScript binding) mark their test processes.
    for marker in ["NEXTEST", "PYTEST_CURRENT_TEST", "NODE_TEST_CONTEXT"] {
        if std::env::var(marker).is_ok_and(|v| truthy(&v)) {
            return true;
        }
    }
    std::env::current_exe()
        .ok()
        .is_some_and(|exe| is_cargo_test_binary(&exe) || is_swift_test_binary(&exe))
}

/// An XCTest bundle or the SwiftPM test helper (`swift test`).
pub fn is_swift_test_binary(exe: &Path) -> bool {
    let s = exe.to_string_lossy();
    s.contains(".xctest/")
        || exe
            .file_name()
            .is_some_and(|n| n == "xctest" || n == "swiftpm-testing-helper")
}

/// `<profile>/deps/<name>-<16 hex>`, or since Cargo 1.100
/// `<profile>/build/<package>/<16 hex>/out/<name>-<16 hex>` (with `.exe` on
/// Windows). There, only a test has a hash in its name: a build script and
/// an ordinary binary have none.
pub fn is_cargo_test_binary(exe: &Path) -> bool {
    let is_hash = |h: &str| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit());
    let hashed = exe
        .file_stem()
        .and_then(|s| s.to_str()?.rsplit_once('-'))
        .is_some_and(|(_, h)| is_hash(h));
    // The folders around it, innermost first.
    let mut dirs = exe
        .ancestors()
        .skip(1)
        .map(|d| d.file_name().and_then(|n| n.to_str()).unwrap_or_default());
    let mut dir = || dirs.next().unwrap_or_default();
    hashed
        && match dir() {
            "deps" => true,
            "out" => is_hash(dir()) && !dir().is_empty() && dir() == "build",
            _ => false,
        }
}

/// Where a write at `path` would land: made absolute, with every `..` and
/// symlink resolved (a dangling one too), and its nearest existing ancestor
/// canonicalized (its case, and macOS `/var` -> `/private/var`).
fn normalize(path: &Path) -> PathBuf {
    let path = resolve(&std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()));
    let existing = path
        .ancestors()
        .find_map(|a| Some((a.canonicalize().ok()?, path.strip_prefix(a).ok()?)));
    match existing {
        Some((dir, rest)) if rest.as_os_str().is_empty() => dir,
        Some((dir, rest)) => dir.join(rest),
        None => path,
    }
}

/// `path` with `.`, `..` and symlinks resolved one component at a time, as
/// the file system does it, whether or not the components exist.
fn resolve(path: &Path) -> PathBuf {
    use std::path::Component;
    let parts = |p: &Path| -> Vec<PathBuf> {
        p.components()
            .rev()
            .map(|c| PathBuf::from(c.as_os_str()))
            .collect()
    };
    let mut todo = parts(path);
    let mut out = PathBuf::new();
    // The kernel gives up on a longer chain of links too.
    let mut links = 0;
    while let Some(part) = todo.pop() {
        match part.components().next() {
            None | Some(Component::CurDir) => {}
            Some(Component::ParentDir) => {
                out.pop();
            }
            Some(Component::Prefix(_) | Component::RootDir) => out.push(&part),
            Some(Component::Normal(name)) => {
                out.push(name);
                if links < 40
                    && let Ok(target) = std::fs::read_link(&out)
                {
                    links += 1;
                    out.pop();
                    todo.extend(parts(&target));
                }
            }
        }
    }
    out
}

/// Whether `path` is one of the user's real cua homes (`~/.cua`, and the
/// Local channel's `~/.cua-local`) or inside it.
pub fn is_under_real_home(path: &Path) -> bool {
    let Some(home) = real_home() else {
        return false;
    };
    let normal = normalize(path);
    channel::CuaChannel::ALL.iter().any(|c| {
        let real = home.join(c.home_dir_name());
        path.starts_with(&real) || normal.starts_with(normalize(&real))
    })
}

/// Refuses (`PermissionDenied`) a write at `path` when this is a test
/// process and `path` is under one of the user's real cua homes. Call it before any
/// file system change to host state (registry, sandbox state, tokens,
/// credentials). The refusal is also printed to stderr so a swallowed error
/// still shows in the test output.
pub fn guard_write(path: &Path) -> io::Result<()> {
    guard_write_for(path, is_test_process())
}

/// [`guard_write`] with the test-process decision given.
pub fn guard_write_for(path: &Path, test_process: bool) -> io::Result<()> {
    if !test_process || !is_under_real_home(path) {
        return Ok(());
    }
    let msg = format!(
        "refusing to write {} from a test: it is the user's real cua home. \
         Isolate the test with a temporary CUA_HOME (and HOME).",
        path.display()
    );
    eprintln!("cua-home guard: {msg}");
    Err(io::Error::new(io::ErrorKind::PermissionDenied, msg))
}

/// Writes `data` to `path` so it is readable by the owner only from the
/// moment it exists: a fresh, uniquely named temp file beside `path` is
/// created exclusively (never reusing or following an existing file or
/// symlink) with mode 0600 on Unix, synced, then renamed over `path`, and the
/// rename synced too. Missing parent directories are created 0700. Use it for
/// anything holding a token or a credential.
pub fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    use std::io::Write as _;
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    create_private_dirs(dir)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    // Bounded: each attempt uses a fresh name; a collision only means
    // another name is tried.
    let mut last = None;
    for _ in 0..16 {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".{name}.{}.{nanos:x}.{n}.tmp", std::process::id()));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut f = match opts.open(&tmp) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                last = Some(e);
                continue;
            }
            Err(e) => return Err(e),
        };
        let written = f.write_all(data).and_then(|()| f.sync_all());
        drop(f);
        if let Err(e) = written.and_then(|()| rename_replacing(&tmp, path)) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        // `path` is already replaced, so a file system that cannot sync a
        // directory is not a failed write.
        #[cfg(unix)]
        let _ = std::fs::File::open(dir).and_then(|d| d.sync_all());
        return Ok(());
    }
    Err(last.unwrap_or_else(|| io::Error::other("no free temp name")))
}

/// Creates `dir` and its missing parents, each 0700 on Unix from the moment
/// it exists. Directories already there keep their mode.
pub fn create_private_dirs(dir: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Creates `dir` itself, 0700 on Unix; an error when something is already
/// there (`AlreadyExists`) or its parent is not.
pub fn create_new_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Whether the Unix socket at `path`, which refused a connection with `err`,
/// is a leftover nobody serves: only then may a new server remove it. Any
/// other failure (no permission, a full backlog, no free descriptor) says
/// nothing about the server, which may well be alive. macOS reports a full
/// backlog as a refused connection too, so a refusal alone is not enough: no
/// process may hold the socket either.
#[cfg(unix)]
pub fn is_stale_socket(path: &Path, err: &io::Error) -> bool {
    use std::os::unix::fs::FileTypeExt as _;
    match err.kind() {
        io::ErrorKind::NotFound => true,
        io::ErrorKind::ConnectionRefused if is_unheld_socket(path) => true,
        _ => std::fs::metadata(path).is_ok_and(|m| !m.file_type().is_socket()),
    }
}

/// Whether no process holds the stream socket at `path`. A datagram socket
/// can never connect to it: the kernel answers `EPROTOTYPE` while a process
/// holds it, however full its backlog, and refuses only when none does. The
/// attempt does not wait and is never seen by the server.
#[cfg(unix)]
fn is_unheld_socket(path: &Path) -> bool {
    std::os::unix::net::UnixDatagram::unbound()
        .and_then(|probe| probe.connect(path))
        .is_err_and(|e| {
            matches!(
                e.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            )
        })
}

/// Opens `path` with `opts` without following a symlink at its last
/// component. What was opened is what the returned handle's metadata says, so
/// a caller that checks it there leaves no gap between check and use. On Unix
/// a symlink is an error; on Windows the link itself is opened and its handle
/// reports one. Opening a FIFO does not wait for its other end.
pub fn open_no_follow(path: &Path, opts: &mut std::fs::OpenOptions) -> io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // FILE_FLAG_OPEN_REPARSE_POINT, and FILE_FLAG_BACKUP_SEMANTICS so a
        // directory opens (and is then seen to be one).
        opts.custom_flags(0x0020_0000 | 0x0200_0000);
    }
    opts.open(path)
}

/// Opens `path` to write with `opts` (which say whether to create, truncate
/// or append), as a file only its owner reads: created 0600 on Unix, and an
/// existing one that others can read is made so. A symlink, or anything that
/// is not a regular file, is an error.
pub fn open_private(path: &Path, opts: &mut std::fs::OpenOptions) -> io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let f = open_no_follow(path, opts)?;
    let meta = f.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if meta.permissions().mode() & 0o077 != 0 {
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(f)
}

/// Creates `dir` and its missing parents for their owner only (0700 on Unix).
/// A folder that exists keeps its mode.
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        b.mode(0o700);
    }
    b.create(dir)
}

/// Renames `from` over `to`, briefly retrying transient Windows sharing /
/// access violations (e.g., an antivirus scan or concurrent reader).
fn rename_replacing(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        for attempt in 0..5u64 {
            match std::fs::rename(from, to) {
                Ok(()) => return Ok(()),
                Err(e) if attempt < 4 && matches!(e.raw_os_error(), Some(5 | 32)) => {
                    std::thread::sleep(std::time::Duration::from_millis(15 * (attempt + 1)));
                }
                Err(e) => return Err(e),
            }
        }
        unreachable!()
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(from, to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn open_private_is_owner_only_and_refuses_what_is_not_a_file() {
        use std::os::unix::fs::PermissionsExt as _;
        let d = tempfile::tempdir().unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let open = |p: &Path| {
            open_private(p, std::fs::OpenOptions::new().create(true).append(true)).map(drop)
        };
        let dir = d.path().join("a/b");
        create_private_dir(&dir).unwrap();
        assert_eq!((mode(&d.path().join("a")), mode(&dir)), (0o700, 0o700));
        let f = dir.join("log");
        open(&f).unwrap();
        assert_eq!(mode(&f), 0o600);
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        open(&f).unwrap();
        assert_eq!(mode(&f), 0o600, "an older, looser file is tightened");
        let link = dir.join("link");
        std::os::unix::fs::symlink(d.path().join("elsewhere"), &link).unwrap();
        assert!(open(&link).is_err());
        assert!(!d.path().join("elsewhere").exists());
        assert!(open(&dir).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn write_private_is_owner_only_and_ignores_planted_temp_files() {
        use std::os::unix::fs::PermissionsExt as _;
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("secret.json");
        // A pre-existing, world-readable file and a symlink where a naive
        // writer would put its temp file are neither reused nor followed.
        let decoy = d.path().join("decoy");
        std::fs::write(&decoy, b"untouched").unwrap();
        std::os::unix::fs::symlink(&decoy, d.path().join("secret.tmp")).unwrap();
        std::fs::write(
            d.path().join(format!("secret.tmp-{}", std::process::id())),
            b"x",
        )
        .unwrap();
        write_private(&target, b"token").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"token");
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(std::fs::read(&decoy).unwrap(), b"untouched");
        // Overwriting an existing, looser file leaves it 0600.
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&target, b"rotated").unwrap();
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(std::fs::read(&target).unwrap(), b"rotated");
        // No temp files are left behind.
        let leftovers: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name().to_string_lossy().ends_with(".tmp")
                    && e.file_name().to_string_lossy().starts_with(".secret")
            })
            .collect();
        assert!(leftovers.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn open_no_follow_refuses_a_symlink_and_opens_a_file() {
        let d = tempfile::tempdir().unwrap();
        let (file, link) = (d.path().join("file"), d.path().join("link"));
        std::fs::write(&file, b"x").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let read = || {
            let mut opts = std::fs::OpenOptions::new();
            opts.read(true);
            opts
        };
        let f = open_no_follow(&file, &mut read()).unwrap();
        assert!(f.metadata().unwrap().is_file());
        let e = open_no_follow(&link, &mut read()).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::ELOOP), "{e}");
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_socket_is_stale_only_when_no_process_holds_it() {
        use std::os::unix::net::UnixListener;
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("s");
        let refused = io::Error::from(io::ErrorKind::ConnectionRefused);
        let server = UnixListener::bind(&path).unwrap();
        assert!(!is_stale_socket(&path, &refused), "a server holds it");
        drop(server);
        assert!(is_stale_socket(&path, &refused), "its server is gone");
        std::fs::remove_file(&path).unwrap();
        assert!(is_stale_socket(&path, &refused), "removed meanwhile");
        std::fs::write(&path, b"").unwrap();
        assert!(is_stale_socket(&path, &refused), "not a socket");
    }

    /// macOS refuses a connection to a server that is behind with accepting,
    /// exactly as it does for a socket nobody serves.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_server_with_a_full_backlog_is_not_stale() {
        use std::os::unix::net::{UnixListener, UnixStream};
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("s");
        let server = UnixListener::bind(&path).unwrap();
        let mut waiting = Vec::new();
        let err = loop {
            assert!(waiting.len() < 4096, "the backlog never filled");
            match UnixStream::connect(&path) {
                Ok(s) => waiting.push(s),
                Err(e) => break e,
            }
        };
        assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);
        assert!(!is_stale_socket(&path, &err), "{} waiting", waiting.len());
        // It is still the server: the first in line is served.
        server.accept().unwrap();
        UnixStream::connect(&path).unwrap();
    }

    #[test]
    fn this_unit_test_is_a_test_process() {
        assert!(is_test_process(), "cargo test binaries are detected");
    }

    #[test]
    fn detects_cargo_test_binaries_only() {
        assert!(is_cargo_test_binary(Path::new(
            "/w/target/debug/deps/topologies-0123456789abcdef"
        )));
        assert!(is_cargo_test_binary(Path::new(
            "C:/w/target/debug/deps/cua_sdk-0123456789abcdef.exe"
        )));
        // Cargo 1.100 and later.
        assert!(is_cargo_test_binary(Path::new(
            "/w/target/debug/build/cua-home/fedcba9876543210/out/cua_home-0123456789abcdef"
        )));
        assert!(is_cargo_test_binary(Path::new(
            "C:/w/target/x86_64-pc-windows-msvc/debug/build/cua-sdk/fedcba9876543210/out/fail_closed-0123456789abcdef.exe"
        )));
        for other in [
            "/w/target/debug/build/cua-cli/fedcba9876543210/out/cua",
            "/w/target/debug/build/cua-cli/fedcba9876543210/out/build-script-build",
            "/w/target/debug/build/cua-cli-fedcba9876543210/out/tool-0123456789abcdef",
            "/srv/out/cua-0123456789abcdef",
        ] {
            assert!(!is_cargo_test_binary(Path::new(other)), "{other}");
        }
        assert!(!is_cargo_test_binary(Path::new("/w/target/debug/cua")));
        assert!(!is_cargo_test_binary(Path::new("/usr/local/bin/cua")));
        assert!(!is_cargo_test_binary(Path::new(
            "/w/target/debug/deps/libfoo.rlib"
        )));
        assert!(is_swift_test_binary(Path::new(
            "/w/.build/debug/CuaSpacesMacPackageTests.xctest/Contents/MacOS/CuaSpacesMacPackageTests"
        )));
        assert!(!is_swift_test_binary(Path::new(
            "/Applications/Cua Spaces.app/Contents/MacOS/CuaSpacesMac"
        )));
    }

    #[test]
    fn truthy_values() {
        assert!(truthy("1") && truthy("yes") && truthy("true"));
        assert!(!truthy("") && !truthy("0") && !truthy("FALSE"));
    }

    /// The real home comes from the account, so the guard still knows it
    /// when a test has pointed `USERPROFILE` elsewhere.
    #[cfg(windows)]
    #[test]
    fn the_windows_real_home_is_the_account_profile() {
        let home = real_home().expect("the account has a profile directory");
        assert!(home.is_absolute() && home.is_dir(), "{}", home.display());
    }

    #[test]
    fn a_temp_home_is_allowed_and_the_real_one_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        guard_write_for(&tmp.path().join("spaces.json"), true).unwrap();
        let Some(real) = real_cua_home() else { return };
        let err = guard_write_for(&real.join("spaces.json"), true).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(err.to_string().contains("CUA_HOME"), "{err}");
        guard_write_for(&real, true).unwrap_err();
        guard_write_for(&real.join("sandboxes/x.json"), true).unwrap_err();
        // Outside a test, the real home is the point.
        guard_write_for(&real.join("spaces.json"), false).unwrap();
        // A sibling that merely shares the prefix is not inside it.
        let sibling = real.with_file_name(".cua-other").join("x");
        guard_write_for(&sibling, true).unwrap();
    }

    /// Paths that reach the real home by another name.
    #[cfg(unix)]
    #[test]
    fn the_guard_sees_through_links_dots_and_relative_paths() {
        let Some(real) = real_cua_home() else { return };
        let home = real.parent().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let refused = |p: &Path| {
            assert!(guard_write_for(p, true).is_err(), "{}", p.display());
        };
        // Through a directory that does not exist yet.
        refused(&home.join("cua-home-test-missing/../.cua/spaces.json"));
        // A dangling symlink: the write would create its target.
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(real.join("cua-home-test-missing"), &link).unwrap();
        refused(&link);
        refused(&link.join("x"));
        // Relative to the working directory.
        let cwd = std::env::current_dir().unwrap();
        let up: PathBuf = cwd.components().skip(1).map(|_| "..").collect();
        refused(&up.join(real.strip_prefix("/").unwrap()).join("x"));
        // The Local channel's home is as real.
        refused(&home.join(".cua-local/spaces.json"));
        guard_write_for(Path::new("cua-home-test-missing/x"), true).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn write_private_creates_private_parents() {
        use std::os::unix::fs::PermissionsExt as _;
        let d = tempfile::tempdir().unwrap();
        write_private(&d.path().join("a/b/token"), b"t").unwrap();
        for dir in ["a", "a/b"] {
            let mode = std::fs::metadata(d.path().join(dir)).unwrap().permissions();
            assert_eq!(mode.mode() & 0o777, 0o700, "{dir}");
        }
    }

    /// Without a usable `HOME` the cua home is the account's, never a folder
    /// relative to wherever the process runs.
    #[test]
    fn without_home_the_account_decides() {
        const CHILD: &str = "CUA_HOME_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let home = cua_home();
            assert!(home.is_absolute(), "{}", home.display());
            return;
        }
        if real_home().is_none() {
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::without_home_the_account_decides"])
            .env(CHILD, "1")
            .env_remove("CUA_HOME")
            .env("HOME", "")
            .env("USERPROFILE", "")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}
