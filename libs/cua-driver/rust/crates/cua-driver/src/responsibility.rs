// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

#[cfg(target_os = "macos")]
use std::ffi::CString;

#[cfg(target_os = "macos")]
use std::os::unix::ffi::{OsStrExt, OsStringExt};

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn responsibility_spawnattrs_setdisclaim(
        attr: *mut libc::posix_spawnattr_t,
        disclaim: libc::c_int,
    ) -> libc::c_int;
    fn responsibility_get_pid_responsible_for_pid(pid: libc::pid_t) -> libc::pid_t;
}

/// Whether macOS already treats this process as its own responsible process,
/// so TCC checks use this executable's identity. True for a daemon started by
/// LaunchServices or launchd; false for one started from a shell, a terminal,
/// or an agent host, which TCC attributes to that host. A bundled executable
/// is no proof: the installed `cua-driver` command links into the bundle.
#[cfg(target_os = "macos")]
fn is_own_responsible_process() -> bool {
    let pid = unsafe { libc::getpid() };
    let responsible = unsafe { responsibility_get_pid_responsible_for_pid(pid) };
    if responsible > 0 {
        return responsible == pid;
    }
    // The query failed: only a launchd child is known to be responsible
    // for itself.
    unsafe { libc::getppid() == 1 }
}

#[cfg(target_os = "macos")]
pub fn already_disclaimed() -> bool {
    crate::env_vars::var_os(cua_driver_core::RESPONSIBILITY_DISCLAIMED_ENV).is_some()
}

/// Split out from [`reexec_disclaimed_if_needed`] so the decision is
/// testable without spawning. Embedded mode must skip the disclaim:
/// disclaiming would make the driver its own responsible process and
/// break TCC inheritance from the host. A process that already is its own
/// responsible process has nothing to disclaim. Whether the executable sits
/// inside the app bundle does not decide it: `cua-driver serve` run from a
/// shell through the installed command is bundled, yet TCC would attribute it
/// to the shell's host, so its Accessibility and Screen Recording checks
/// would read that host's grants instead of Cua Driver's.
#[cfg(target_os = "macos")]
fn should_skip_disclaim(embedded: bool, already_disclaimed: bool, own_responsible: bool) -> bool {
    embedded || already_disclaimed || own_responsible
}

/// Relaunch `serve` as its own responsible process and exit with its status.
/// The child inherits `socket_lock`, so the socket stays claimed across the
/// relaunch.
#[cfg(target_os = "macos")]
pub fn reexec_disclaimed_if_needed(socket_lock: Option<&std::fs::File>) {
    if should_skip_disclaim(
        cua_driver_core::embedded_mode(),
        already_disclaimed(),
        is_own_responsible_process(),
    ) {
        return;
    }

    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            tracing::debug!("responsibility disclaim skipped: current_exe failed: {e}");
            return;
        }
    };

    let exe_c = match CString::new(exe.as_os_str().as_bytes()) {
        Ok(exe) => exe,
        Err(e) => {
            tracing::debug!("responsibility disclaim skipped: executable path contains NUL: {e}");
            return;
        }
    };

    let argv: Vec<CString> = match std::env::args_os()
        .map(|arg| CString::new(arg.as_bytes()))
        .collect::<Result<_, _>>()
    {
        Ok(argv) => argv,
        Err(e) => {
            tracing::debug!("responsibility disclaim skipped: argv contains NUL: {e}");
            return;
        }
    };
    let mut argv_ptrs: Vec<*mut libc::c_char> = argv
        .iter()
        .map(|arg| arg.as_ptr() as *mut libc::c_char)
        .collect();
    argv_ptrs.push(std::ptr::null_mut());

    let inherited_lock = socket_lock
        .filter(|lock| set_inheritable(lock, true))
        .map(InheritedLock);
    let env: Vec<CString> = match std::env::vars_os()
        .map(|(key, value)| {
            let mut entry = key.into_vec();
            entry.push(b'=');
            entry.extend(value.into_vec());
            CString::new(entry)
        })
        .chain(std::iter::once(CString::new(format!(
            "{}=1",
            cua_driver_core::RESPONSIBILITY_DISCLAIMED_ENV
        ))))
        .chain(inherited_lock.as_ref().map(|lock| {
            CString::new(format!(
                "{}={}",
                crate::serve::INHERITED_SOCKET_LOCK_FD_ENV,
                std::os::fd::AsRawFd::as_raw_fd(lock.0)
            ))
        }))
        .collect::<Result<_, _>>()
    {
        Ok(env) => env,
        Err(e) => {
            tracing::debug!("responsibility disclaim skipped: environment contains NUL: {e}");
            return;
        }
    };
    let mut env_ptrs: Vec<*mut libc::c_char> = env
        .iter()
        .map(|entry| entry.as_ptr() as *mut libc::c_char)
        .collect();
    env_ptrs.push(std::ptr::null_mut());

    let mut attr = std::mem::MaybeUninit::<libc::posix_spawnattr_t>::uninit();
    let init_result = unsafe { libc::posix_spawnattr_init(attr.as_mut_ptr()) };
    if init_result != 0 {
        tracing::debug!(
            "responsibility disclaim skipped: posix_spawnattr_init failed: {init_result}"
        );
        return;
    }
    let mut attr = unsafe { attr.assume_init() };

    let disclaim_result = unsafe { responsibility_spawnattrs_setdisclaim(&mut attr, 1) };
    if disclaim_result != 0 {
        tracing::debug!(
            "responsibility disclaim skipped: responsibility_spawnattrs_setdisclaim failed: {disclaim_result}"
        );
        unsafe {
            libc::posix_spawnattr_destroy(&mut attr);
        }
        return;
    }

    let mut block_set = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
    unsafe {
        libc::sigemptyset(block_set.as_mut_ptr());
    }
    let mut block_set = unsafe { block_set.assume_init() };
    for signal in TERMINATION_SIGNALS {
        unsafe {
            libc::sigaddset(&mut block_set, signal);
        }
    }
    let mut old_set = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
    let mask_result =
        unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &block_set, old_set.as_mut_ptr()) };
    if mask_result != 0 {
        tracing::debug!("responsibility disclaim skipped: pthread_sigmask failed: {mask_result}");
        unsafe {
            libc::posix_spawnattr_destroy(&mut attr);
        }
        return;
    }
    let old_set = unsafe { old_set.assume_init() };
    let signal_mask_guard = SignalMaskGuard(old_set);

    let mut flags: libc::c_short = 0;
    let getflags_result = unsafe { libc::posix_spawnattr_getflags(&attr, &mut flags) };
    let setflags_result = if getflags_result == 0 {
        unsafe {
            libc::posix_spawnattr_setflags(
                &mut attr,
                flags | (libc::POSIX_SPAWN_SETSIGMASK as libc::c_short),
            )
        }
    } else {
        getflags_result
    };
    let setsigmask_result = if setflags_result == 0 {
        unsafe { libc::posix_spawnattr_setsigmask(&mut attr, &old_set) }
    } else {
        setflags_result
    };
    if setsigmask_result != 0 {
        tracing::debug!(
            "responsibility disclaim skipped: configure spawn sigmask failed: {setsigmask_result}"
        );
        unsafe {
            libc::posix_spawnattr_destroy(&mut attr);
        }
        drop(signal_mask_guard);
        return;
    }

    let mut child_pid: libc::pid_t = 0;
    let spawn_result = unsafe {
        libc::posix_spawn(
            &mut child_pid,
            exe_c.as_ptr(),
            std::ptr::null(),
            &attr,
            argv_ptrs.as_ptr(),
            env_ptrs.as_ptr(),
        )
    };
    unsafe {
        libc::posix_spawnattr_destroy(&mut attr);
    }
    drop(inherited_lock);

    if spawn_result == 0 {
        relay_termination_signals(child_pid);
    }
    drop(signal_mask_guard);

    if spawn_result != 0 {
        tracing::debug!("responsibility disclaim skipped: posix_spawn failed: {spawn_result}");
        return;
    }

    // The disclaimed child is the real `serve` process. Block on it and mirror
    // its exit status so the launch keeps its original foreground semantics:
    // callers that wait on `serve`, forward
    // terminal signals to the foreground process group, or read `$?` still see
    // the same behavior. The child shares our process group (no
    // POSIX_SPAWN_SETPGROUP), so Ctrl-C reaches it directly.
    let mut status: libc::c_int = 0;
    let mut waited_ok = false;
    loop {
        let waited = unsafe { libc::waitpid(child_pid, &mut status, 0) };
        if waited == -1 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            // Can't reap the child (already reaped, or ECHILD). The child owns
            // the daemon either way; exit cleanly rather than fall through and
            // double-run `serve` in this process.
            tracing::debug!("responsibility disclaim: waitpid failed: {err}");
            break;
        }
        waited_ok = true;
        break;
    }
    SERVE_CHILD.store(0, std::sync::atomic::Ordering::SeqCst);
    if !waited_ok {
        std::process::exit(0);
    }

    let code = if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        0
    };
    std::process::exit(code);
}

#[cfg(target_os = "macos")]
const TERMINATION_SIGNALS: [libc::c_int; 3] = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP];

#[cfg(target_os = "macos")]
static SERVE_CHILD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

#[cfg(target_os = "macos")]
struct SignalMaskGuard(libc::sigset_t);

#[cfg(target_os = "macos")]
impl Drop for SignalMaskGuard {
    fn drop(&mut self) {
        unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &self.0, std::ptr::null_mut());
        }
    }
}

#[cfg(target_os = "macos")]
extern "C" fn relay_to_serve_child(signal: libc::c_int) {
    let saved_errno = unsafe { *libc::__error() };
    let child = SERVE_CHILD.load(std::sync::atomic::Ordering::SeqCst);
    if child > 1 {
        unsafe {
            libc::kill(child, signal);
        }
    }
    unsafe {
        *libc::__error() = saved_errno;
    }
}

/// Relay SIGTERM, SIGINT and SIGHUP sent to this launcher to `child`, so
/// stopping either pid stops the daemon. A signal inherited as ignored stays
/// ignored, as it does in the child.
#[cfg(target_os = "macos")]
fn relay_termination_signals(child: libc::pid_t) {
    if child <= 1 {
        SERVE_CHILD.store(0, std::sync::atomic::Ordering::SeqCst);
        return;
    }
    SERVE_CHILD.store(child, std::sync::atomic::Ordering::SeqCst);
    for signal in TERMINATION_SIGNALS {
        if crate::serve::signal_is_ignored(signal) {
            continue;
        }
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = relay_to_serve_child as *const () as libc::sighandler_t;
        unsafe {
            libc::sigemptyset(&mut action.sa_mask);
        }
        action.sa_flags = libc::SA_RESTART;
        unsafe {
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

/// A descriptor left open across the disclaimed spawn, closed on `exec`
/// again once dropped so later children never inherit it.
#[cfg(target_os = "macos")]
struct InheritedLock<'a>(&'a std::fs::File);

#[cfg(target_os = "macos")]
impl Drop for InheritedLock<'_> {
    fn drop(&mut self) {
        set_inheritable(self.0, false);
    }
}

/// Set whether `file` stays open across `exec`; false if that failed.
#[cfg(target_os = "macos")]
fn set_inheritable(file: &std::fs::File, inheritable: bool) -> bool {
    let fd = std::os::fd::AsRawFd::as_raw_fd(file);
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return false;
    }
    let flags = if inheritable {
        flags & !libc::FD_CLOEXEC
    } else {
        flags | libc::FD_CLOEXEC
    };
    unsafe { libc::fcntl(fd, libc::F_SETFD, flags) == 0 }
}

#[cfg(not(target_os = "macos"))]
pub fn reexec_disclaimed_if_needed(_socket_lock: Option<&std::fs::File>) {}

/// The startup warning for a daemon running outside CuaDriver.app, or `None`
/// when it is embedded or bundled (CUA-1777).
#[cfg(target_os = "macos")]
fn unbundled_warning(embedded: bool, inside_bundle: bool) -> Option<&'static str> {
    if embedded || inside_bundle {
        return None;
    }
    Some(
        "warning: running unbundled (outside CuaDriver.app). The daemon is its own responsible \
         process, so macOS gives it no valid WindowServer connection: background (no-raise) \
         focus steps fail with status 1002 and background actions will be refused. Run the \
         app-bundle daemon instead: `cua-driver permissions grant`.",
    )
}

/// Print the unbundled warning once at daemon startup.
#[cfg(target_os = "macos")]
pub fn warn_if_unbundled() {
    if let Some(message) = unbundled_warning(
        cua_driver_core::embedded_mode(),
        crate::bundle::is_executable_inside_cuadriver_app(),
    ) {
        eprintln!("cua-driver: {message}");
        tracing::warn!("{message}");
    }
}

#[cfg(not(target_os = "macos"))]
pub fn warn_if_unbundled() {}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn unbundled_daemon_gets_a_startup_warning_and_bundled_or_embedded_does_not() {
        let message = unbundled_warning(false, false).expect("warns when unbundled");
        assert!(message.contains("cua-driver permissions grant"));
        assert!(!message.contains("-a CuaDriver"));
        assert!(unbundled_warning(false, true).is_none());
        assert!(unbundled_warning(true, false).is_none());
    }

    #[test]
    fn a_test_process_started_by_cargo_is_not_its_own_responsible_process() {
        // cargo, a shell or an agent host started this test binary, so TCC
        // attributes it to that host: a daemon started the same way must
        // disclaim, bundled or not.
        assert!(!is_own_responsible_process());
    }

    #[test]
    fn signal_relay_ignores_non_child_pids_and_preserves_errno() {
        struct ResetServeChild;
        impl Drop for ResetServeChild {
            fn drop(&mut self) {
                SERVE_CHILD.store(0, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let _reset = ResetServeChild;

        for invalid_pid in [-1, 0, 1] {
            SERVE_CHILD.store(invalid_pid, std::sync::atomic::Ordering::SeqCst);
            unsafe {
                *libc::__error() = libc::EAGAIN;
            }
            relay_to_serve_child(libc::SIGTERM);
            assert_eq!(unsafe { *libc::__error() }, libc::EAGAIN);

            relay_termination_signals(invalid_pid);
            assert_eq!(SERVE_CHILD.load(std::sync::atomic::Ordering::SeqCst), 0);
        }

        // Send an invalid signal number (-1) to our own pid so kill(2) fails
        // with EINVAL without signaling any process, verifying errno restore.
        let self_pid = unsafe { libc::getpid() };
        assert!(self_pid > 1);
        SERVE_CHILD.store(self_pid, std::sync::atomic::Ordering::SeqCst);
        unsafe {
            *libc::__error() = libc::EAGAIN;
        }
        relay_to_serve_child(-1);
        assert_eq!(unsafe { *libc::__error() }, libc::EAGAIN);
    }
}
