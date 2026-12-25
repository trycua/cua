// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Where macOS keeps browsers, their profiles and their process facts.

use crate::key_focus_guard::KEY_FOCUS;
use async_trait::async_trait;
use cua_driver_core::browser::platform::BrowserChild;
use cua_driver_core::browser::{
    BrowserClassification, BrowserPlatform, BrowserProcess, BrowserProduct, BrowserRefusal,
    NativeWindow, ProcessFingerprint, Rect,
};
use cua_driver_core::process::ManagedChild;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

/// Chromium activates itself late in its startup.
const LAUNCH_GUARD: Duration = Duration::from_millis(2800);

#[derive(Clone, Default)]
pub struct MacOsBrowserPlatform;

fn gone(pid: i64) -> BrowserRefusal {
    BrowserRefusal::binding_stale(format!("process {pid} is no longer available"))
}

/// Whether an app is a Chromium browser or Electron, by its name and bundle id.
pub(crate) fn is_chromium(name: &str, bundle_id: &str) -> bool {
    BrowserClassification::of(&format!("{name} {bundle_id}"), false, &[]).supports_cdp()
}

fn arguments(pid: i32) -> Option<Vec<String>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut read = |buffer: *mut libc::c_void, size: &mut usize| {
        // SAFETY: `buffer` is null or holds `size` writable bytes.
        unsafe { libc::sysctl(mib.as_mut_ptr(), 3, buffer, size, std::ptr::null_mut(), 0) == 0 }
    };
    let mut size = 0;
    read(std::ptr::null_mut(), &mut size).then_some(())?;
    let mut bytes = vec![0u8; size];
    read(bytes.as_mut_ptr().cast(), &mut size).then_some(())?;
    // argc, the executable path, padding, then the arguments and environment.
    let argc = i32::from_ne_bytes(bytes.get(..4)?.try_into().ok()?);
    let path_end = 4 + bytes[4..size].iter().position(|byte| *byte == 0)?;
    let start = path_end + bytes[path_end..size].iter().position(|byte| *byte != 0)?;
    let args = bytes[start..size].split(|byte| *byte == 0);
    Some(
        args.take(usize::try_from(argc).ok()?)
            .map(|arg| String::from_utf8_lossy(arg).into_owned())
            .collect(),
    )
}

fn parse_ports(lsof: &str) -> Vec<u16> {
    let mut ports: Vec<u16> = lsof
        .lines()
        .filter_map(|line| line.strip_prefix('n')?.rsplit_once(':'))
        .filter(|(host, _)| matches!(*host, "127.0.0.1" | "[::1]"))
        .filter_map(|(_, port)| port.parse().ok())
        .collect();
    ports.sort_unstable();
    ports.dedup();
    ports
}

#[async_trait]
impl BrowserPlatform for MacOsBrowserPlatform {
    fn executables(&self) -> Vec<PathBuf> {
        [
            "Google Chrome",
            "Microsoft Edge",
            "Brave Browser",
            "Chromium",
        ]
        .map(|app| format!("/Applications/{app}.app/Contents/MacOS/{app}").into())
        .into()
    }

    fn default_profile(&self, product: BrowserProduct) -> Option<PathBuf> {
        let name = match product {
            BrowserProduct::GoogleChrome => "Google/Chrome",
            BrowserProduct::MicrosoftEdge => "Microsoft Edge",
            BrowserProduct::Chromium => "Chromium",
            BrowserProduct::Brave => "BraveSoftware/Brave-Browser",
            BrowserProduct::Vivaldi => "Vivaldi",
            BrowserProduct::Dia => "Dia/User Data",
            BrowserProduct::Helium => "net.imput.helium",
            _ => return None,
        };
        let home = PathBuf::from(std::env::var_os("HOME")?);
        Some(home.join("Library/Application Support").join(name))
    }

    async fn process(&self, pid: i64) -> Result<BrowserProcess, BrowserRefusal> {
        let target = i32::try_from(pid).map_err(|_| gone(pid))?;
        tokio::task::spawn_blocking(move || {
            let args = arguments(target)?;
            // Electron apps ship under their own name and bundle id.
            let electron = super::is_electron(target);
            let name = crate::apps::get_app_name_for_pid(target).unwrap_or_default();
            let bundle_id = crate::apps::bundle_id_for_pid(target).unwrap_or_default();
            let identity = format!("{name} {bundle_id}");
            let classification = BrowserClassification::of(&identity, electron, &args);
            Some(BrowserProcess {
                classification,
                args,
            })
        })
        .await
        .ok()
        .flatten()
        .ok_or_else(|| gone(pid))
    }

    async fn process_fingerprint(&self, pid: i64) -> Result<ProcessFingerprint, BrowserRefusal> {
        let target = i32::try_from(pid).map_err(|_| gone(pid))?;
        let (seconds, micros) =
            crate::ax::enablement::process_start_stamp(target).ok_or_else(|| gone(pid))?;
        Ok(ProcessFingerprint {
            pid,
            start_time: Some(seconds * 1_000_000 + micros),
            executable: crate::apps::process_command(target),
        })
    }

    async fn windows(&self, pid: i64) -> Result<Vec<NativeWindow>, BrowserRefusal> {
        let windows = tokio::task::spawn_blocking(crate::windows::all_windows_without_spaces)
            .await
            .unwrap_or_default();
        Ok(windows
            .into_iter()
            // Untitled surfaces are popovers and shadows, not browser windows.
            .filter(|window| i64::from(window.pid) == pid && !window.title.trim().is_empty())
            .map(|window| NativeWindow {
                id: window.window_id.into(),
                title: window.title,
                bounds: Rect {
                    x: window.bounds.x,
                    y: window.bounds.y,
                    width: window.bounds.width,
                    height: window.bounds.height,
                },
            })
            .collect())
    }

    async fn listening_ports(&self, pid: i64) -> Vec<u16> {
        let output = tokio::process::Command::new("/usr/sbin/lsof")
            .args(["-a", "-nP", "-iTCP", "-sTCP:LISTEN", "-Fn", "-p"])
            .arg(pid.to_string())
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .await;
        output.map_or_else(
            |_| Vec::new(),
            |output| parse_ports(&String::from_utf8_lossy(&output.stdout)),
        )
    }

    fn launch(&self, mut command: Command) -> std::io::Result<Box<dyn BrowserChild>> {
        let prior = KEY_FOCUS.prior();
        let watch = cua_driver_core::desktop_state::UndoWatch::arm();
        let child = ManagedChild::builder()
            .kill_with_owner()
            .reap_on_drop()
            .spawn(&mut command)?;
        let pid = child.id() as i32;
        let lease = prior.and_then(|prior| {
            let origin = "browser_prepare.isolated";
            KEY_FOCUS.suppress(Some(pid), None, prior, origin, watch)
        });
        if lease.is_some() {
            std::thread::spawn(move || {
                std::thread::sleep(LAUNCH_GUARD);
                drop(lease);
            });
        }
        Ok(Box::new(child))
    }

    /// Chrome activates itself to show its prompt when a connection opens.
    fn prompt_activates(&self, pid: i64) -> bool {
        crate::apps::frontmost_pid().map(i64::from) != Some(pid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_come_from_the_process_itself() {
        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let args = arguments(child.id() as i32);
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(args.unwrap(), ["/bin/sleep", "30"]);
        assert_eq!(arguments(-1), None);
    }

    #[test]
    fn only_loopback_listeners_count() {
        let lsof =
            "p42\nf10\nn127.0.0.1:9222\nn[::1]:9223\nn*:80\nn192.0.2.1:81\nn127.0.0.1:9222\n";
        assert_eq!(parse_ports(lsof), [9222, 9223]);
    }

    #[test]
    fn chromium_apps_are_known_by_name_and_bundle_id() {
        assert!(is_chromium("Google Chrome", "com.google.Chrome"));
        assert!(is_chromium("Dia", "company.thebrowser.dia"));
        assert!(!is_chromium("Dia", "org.gnome.dia"));
        assert!(!is_chromium("Safari", "com.apple.Safari"));
    }

    #[tokio::test]
    async fn a_process_owns_only_the_ports_it_listens_on() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let pid = i64::from(std::process::id());
        assert!(MacOsBrowserPlatform
            .listening_ports(pid)
            .await
            .contains(&port));
    }

    #[tokio::test]
    async fn a_fingerprint_names_this_process_instance() {
        let pid = i64::from(std::process::id());
        let first = MacOsBrowserPlatform.process_fingerprint(pid).await.unwrap();
        assert!(first.matches(&MacOsBrowserPlatform.process_fingerprint(pid).await.unwrap()));
    }
}
