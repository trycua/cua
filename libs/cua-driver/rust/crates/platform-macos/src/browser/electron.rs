// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Electron identity and main-process input for background drag and hover.

use super::platform::loopback_ports_for_pid;
use cua_driver_core::browser::{cdp_ws::CdpConnection, node_inspector_ws_url};
use std::time::Duration;

/// Returns true if the process at `pid` is an Electron app.
pub(crate) fn is_electron(pid: i32) -> bool {
    // The executable check below is cheap and decides most apps, so it
    // runs first; the answer is the same either way round.
    if exe_has_electron_framework(pid) {
        return true;
    }

    // Look up the bundle path from list_running_apps. Listing every
    // running app costs tens of milliseconds, so first ask whether this
    // pid's listed name, if it is listed at all, could lead to an Electron
    // bundle; nearly every non-Electron app is decided here.
    let could_be_electron = crate::apps::bundle_name_for_pid(pid)
        .and_then(|name| find_bundle_path_for_app(&name))
        .is_some_and(|bp| {
            std::path::Path::new(&format!(
                "{bp}/Contents/Frameworks/Electron Framework.framework"
            ))
            .exists()
        });
    if !could_be_electron {
        return false;
    }
    let apps = crate::apps::list_running_apps();
    let app = apps.iter().find(|a| a.pid == pid);

    if let Some(app) = app {
        // Try to infer bundle path from app name.
        let bundle_path = find_bundle_path_for_app(&app.name);
        if let Some(bp) = bundle_path {
            let electron_fw = format!("{bp}/Contents/Frameworks/Electron Framework.framework");
            if std::path::Path::new(&electron_fw).exists() {
                return true;
            }
        }
    }

    false
}

/// Send a native input script to the application's Node inspector once.
pub(crate) async fn execute_main(javascript: &str, pid: i32) -> anyhow::Result<String> {
    let url = inspector(pid).await?;
    let connection = CdpConnection::connect(&url).await?;
    let reply = connection
        .call_with_timeout(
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
    let ports = || async {
        loopback_ports_for_pid(i64::from(pid))
            .await
            .map_err(|_| anyhow::anyhow!("cannot read Electron listeners"))
    };
    let before = ports().await?;
    for &port in &before {
        if let Some(url) = node_inspector_ws_url(port).await {
            return Ok(url);
        }
    }
    request_inspector(pid)?;
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        for port in ports().await? {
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

/// Whether the executable itself sits in a bundle that links Electron.
fn exe_has_electron_framework(pid: i32) -> bool {
    let Some(exe) = crate::apps::process_command(pid) else {
        return false;
    };
    // e.g. /Applications/Slack.app/Contents/MacOS/Slack → look for Frameworks sibling
    std::path::Path::new(&exe)
        .parent()
        .and_then(std::path::Path::parent)
        .is_some_and(|contents| {
            contents
                .join("Frameworks/Electron Framework.framework")
                .exists()
        })
}

/// Find the .app bundle path for an app by name (searches common locations).
fn find_bundle_path_for_app(name: &str) -> Option<String> {
    let dirs = [
        "/Applications",
        "/Applications/Utilities",
        "/System/Applications",
    ];
    let home = std::env::var("HOME").unwrap_or_default();
    let user_apps = format!("{home}/Applications");

    let mut all_dirs: Vec<&str> = dirs.to_vec();
    let user_str: &str = &user_apps;
    all_dirs.push(user_str);

    for dir in all_dirs {
        let candidate = format!("{dir}/{name}.app");
        if std::path::Path::new(&candidate).exists() {
            return Some(candidate);
        }
    }
    None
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
}
