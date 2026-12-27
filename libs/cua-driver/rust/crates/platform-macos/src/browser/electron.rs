// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Electron identity and main-process input for background drag and hover.

use super::MacOsBrowserPlatform;
use crate::apps::{ProcessMetadataCache, ProcessStartStamp};
use cua_driver_core::browser::{node_inspector_ws_url, BrowserPlatform, CdpConnection};
use cua_driver_core::desktop_state::check_abort;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

fn electron_cache() -> &'static Mutex<ProcessMetadataCache<bool>> {
    static CACHE: OnceLock<Mutex<ProcessMetadataCache<bool>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(ProcessMetadataCache::new()))
}

fn is_electron_cached_with(
    cache: &Mutex<ProcessMetadataCache<bool>>,
    pid: i32,
    read_stamp: impl Fn(i32) -> Option<ProcessStartStamp>,
    probe: impl FnOnce(i32) -> Option<bool>,
) -> bool {
    ProcessMetadataCache::get_or_probe(cache, pid, read_stamp, probe).unwrap_or(false)
}

/// Returns `Some(flag)` when `pid`'s Electron identity was resolved, or `None`
/// when the probe was inconclusive (unreadable executable command, or a bundle
/// name matching an installed Electron app that did not appear in
/// `list_running_apps`) so the caller returns `false` without caching.
fn probe_is_electron(pid: i32) -> Option<bool> {
    let executable = crate::apps::process_command(pid);
    let contents = executable
        .as_deref()
        .and_then(|path| Path::new(path).parent()?.parent());
    if contents.is_some_and(links_electron) {
        return Some(true);
    }
    if crate::apps::bundle_name_for_pid(pid).is_some_and(|name| installed_electron(&name)) {
        let listed = crate::apps::list_running_apps()
            .iter()
            .any(|app| app.pid == pid && installed_electron(&app.name));
        return listed.then_some(true);
    }
    executable.is_some().then_some(false)
}

/// Whether `pid` is an Electron app, by its own bundle or the installed
/// bundle of the same name. Listing every running app costs tens of
/// milliseconds, so only an app that is probably Electron is looked up there.
///
/// Resolved results are cached in a bounded LRU map keyed by
/// `(pid, process_start_stamp)`; inconclusive probes and processes whose start
/// stamp cannot be read or changes mid-probe bypass the cache.
pub fn is_electron(pid: i32) -> bool {
    is_electron_cached_with(
        electron_cache(),
        pid,
        crate::ax::enablement::process_start_stamp,
        probe_is_electron,
    )
}

/// Whether the bundle with this `Contents` directory links Electron.
fn links_electron(contents: &Path) -> bool {
    contents
        .join("Frameworks/Electron Framework.framework")
        .exists()
}

fn installed_electron(name: &str) -> bool {
    let home = std::env::var("HOME").unwrap_or_default();
    [
        "/Applications",
        "/Applications/Utilities",
        "/System/Applications",
        &format!("{home}/Applications"),
    ]
    .iter()
    .map(|dir| PathBuf::from(format!("{dir}/{name}.app")))
    .find(|bundle| bundle.exists())
    .is_some_and(|bundle| links_electron(&bundle.join("Contents")))
}

/// Send a native input script to the application's Node inspector once.
pub(crate) async fn execute_main(javascript: &str, pid: i32) -> anyhow::Result<String> {
    let url = inspector(pid).await?;
    let connection = CdpConnection::connect(&url).await?;
    let reply = connection
        .call_for_caller(
            None,
            "Runtime.evaluate",
            serde_json::json!({
                "expression": javascript,
                "returnByValue": true,
                "awaitPromise": true
            }),
            Duration::from_secs(10),
        )
        .await?;
    reply["result"]["value"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("Electron input returned no result"))
}

async fn inspector(pid: i32) -> anyhow::Result<String> {
    let ports = || MacOsBrowserPlatform.listening_ports(i64::from(pid));
    let before = ports().await;
    for &port in &before {
        if let Some(url) = node_inspector_ws_url(port).await {
            return Ok(url);
        }
    }
    request_inspector(pid)?;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        for port in ports().await {
            if !before.contains(&port) {
                if let Some(url) = node_inspector_ws_url(port).await {
                    return Ok(url);
                }
            }
        }
    }
    anyhow::bail!("no Node inspector for Electron pid {pid} (the app may disable it)")
}

/// Ask `pid` to open its Node inspector with SIGUSR1. Electron installs no
/// handler when the app's inspector fuse is off, and the signal's default
/// action would then end the app, so it is sent only to a process that
/// catches it.
fn request_inspector(pid: i32) -> anyhow::Result<()> {
    if !catches_signal(pid, libc::SIGUSR1) {
        anyhow::bail!("Electron pid {pid} does not open a Node inspector (the app may disable it)");
    }
    check_abort()?;
    // SAFETY: kill takes no pointers.
    unsafe {
        libc::kill(pid, libc::SIGUSR1);
    }
    Ok(())
}

/// Whether `pid` has a handler for `signal`, from `kp_proc.p_sigcatch` in the
/// `kinfo_proc` that `KERN_PROC_PID` returns. False when it cannot be read.
fn catches_signal(pid: i32, signal: libc::c_int) -> bool {
    // sizeof(struct kinfo_proc) and offsetof(kp_proc.p_sigcatch) in
    // <sys/sysctl.h>, the same on arm64 and x86_64. libc does not define it.
    const KINFO_PROC_SIZE: usize = 648;
    const P_SIGCATCH: usize = 236;

    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
    let mut info = [0_u8; KINFO_PROC_SIZE];
    let mut size = KINFO_PROC_SIZE;
    // SAFETY: `info` holds `size` writable bytes, on a stack MIB of length 4.
    let status = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            4,
            info.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 || size != KINFO_PROC_SIZE {
        return false;
    }
    let caught = info[P_SIGCATCH..P_SIGCATCH + 4]
        .try_into()
        .map_or(0, u32::from_ne_bytes);
    caught & (1 << (signal - 1)) != 0
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};

    use super::*;

    /// A shell that runs `setup`, then waits about 10 s to be signalled.
    /// Returns once `setup` has taken effect.
    fn waiting_shell(setup: &str) -> Child {
        let script = format!("{setup} echo ready; for _ in $(seq 100); do sleep 0.1; done");
        let mut child = Command::new("/bin/sh")
            .args(["-c", &script])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line, "ready\n");
        child
    }

    #[test]
    fn never_signal_a_process_without_a_handler() {
        let mut app = waiting_shell("");
        assert!(request_inspector(app.id() as i32).is_err());
        assert!(app.try_wait().unwrap().is_none());
        let _ = app.kill();
        let _ = app.wait();
    }

    #[test]
    fn requests_an_inspector_only_with_a_handler() {
        let mut app = waiting_shell("trap 'exit 7' USR1;");
        request_inspector(app.id() as i32).unwrap();
        assert_eq!(app.wait().unwrap().code(), Some(7));
    }

    #[test]
    fn is_electron_cache_hits_evicts_and_invalidates_on_pid_reuse_or_missing_stamp() {
        use std::cell::{Cell, RefCell};
        use std::collections::HashMap;

        let cache = Mutex::new(ProcessMetadataCache::<bool>::with_capacity(2));
        let stamps = RefCell::new(HashMap::from([
            (1, (10u64, 1u64)),
            (2, (10u64, 2u64)),
            (3, (10u64, 3u64)),
        ]));
        let read_stamp = |pid| stamps.borrow().get(&pid).copied();
        let probes = Cell::new(0usize);

        // Both `false` and `true` cache and hit for matching `(pid, stamp)`.
        assert!(!is_electron_cached_with(&cache, 1, read_stamp, |_| {
            probes.set(probes.get() + 1);
            Some(false)
        }));
        assert!(!is_electron_cached_with(&cache, 1, read_stamp, |_| {
            panic!("cached negative must hit")
        }));
        assert!(is_electron_cached_with(&cache, 2, read_stamp, |_| {
            probes.set(probes.get() + 1);
            Some(true)
        }));
        assert!(is_electron_cached_with(&cache, 2, read_stamp, |_| {
            panic!("cached positive must hit")
        }));
        assert_eq!(probes.get(), 2);

        // Inconclusive `None` returns `false` without caching.
        assert!(!is_electron_cached_with(&cache, 3, read_stamp, |_| {
            probes.set(probes.get() + 1);
            None
        }));
        assert!(is_electron_cached_with(&cache, 3, read_stamp, |_| {
            probes.set(probes.get() + 1);
            Some(true)
        }));
        assert_eq!(probes.get(), 4);

        // Inserting pid 3 evicted LRU pid 1 while pid 2 remained cached.
        assert!(is_electron_cached_with(&cache, 2, read_stamp, |_| {
            panic!("pid 2 should still be cached")
        }));
        assert!(!is_electron_cached_with(&cache, 1, read_stamp, |_| {
            probes.set(probes.get() + 1);
            Some(false)
        }));
        assert_eq!(probes.get(), 5);

        // PID reuse (changed start stamp) invalidates the cached classification.
        stamps.borrow_mut().insert(1, (20, 1));
        assert!(is_electron_cached_with(&cache, 1, read_stamp, |_| {
            probes.set(probes.get() + 1);
            Some(true)
        }));
        assert_eq!(probes.get(), 6);

        // Missing start stamp bypasses the cache without storing.
        assert!(is_electron_cached_with(&cache, 99, read_stamp, |_| {
            probes.set(probes.get() + 1);
            Some(true)
        }));
        assert!(is_electron_cached_with(&cache, 99, read_stamp, |_| {
            probes.set(probes.get() + 1);
            Some(true)
        }));
        assert_eq!(probes.get(), 8);
    }
}
