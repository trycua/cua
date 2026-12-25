// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Where Linux keeps browsers, their profiles and their process facts.

use async_trait::async_trait;
use cua_driver_core::browser::{
    BrowserClassification, BrowserPlatform, BrowserProcess, BrowserProduct, BrowserRefusal,
    NativeWindow, ProcessFingerprint, Rect,
};
use std::path::PathBuf;

#[derive(Clone, Default)]
pub struct LinuxBrowserPlatform;

fn gone(pid: i64) -> BrowserRefusal {
    BrowserRefusal::binding_stale(format!("process {pid} is no longer available"))
}

/// Some Chromium builds join their arguments with spaces. Only a switch
/// marks where one of those starts, so a path may still hold spaces.
fn arguments(cmdline: &[u8]) -> Vec<String> {
    let args: Vec<_> = cmdline
        .split(|byte| *byte == 0)
        .filter(|arg| !arg.is_empty())
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect();
    match args.as_slice() {
        [joined] => joined
            .replace(" --", "\0--")
            .split('\0')
            .map(str::to_owned)
            .collect(),
        _ => args,
    }
}

/// The loopback listeners in a `/proc/net/tcp` table as port and inode.
fn loopback_listeners(table: &str) -> impl Iterator<Item = (u16, u64)> + '_ {
    table.lines().skip(1).filter_map(|line| {
        let fields: Vec<_> = line.split_whitespace().collect();
        let (address, port) = fields.get(1)?.split_once(':')?;
        let loopback = matches!(address, "0100007F" | "00000000000000000000000001000000");
        let listening = *fields.get(3)? == "0A";
        (loopback && listening).then_some((
            u16::from_str_radix(port, 16).ok()?,
            fields.get(9)?.parse().ok()?,
        ))
    })
}

#[async_trait]
impl BrowserPlatform for LinuxBrowserPlatform {
    fn executables(&self) -> Vec<PathBuf> {
        [
            "/opt/google/chrome/google-chrome",
            "/usr/lib/chromium/chromium",
            "/usr/lib/chromium-browser/chromium-browser",
            "/opt/microsoft/msedge/msedge",
            "/opt/brave.com/brave/brave",
        ]
        .map(PathBuf::from)
        .into()
    }

    fn default_profile(&self, product: BrowserProduct) -> Option<PathBuf> {
        let name = match product {
            BrowserProduct::GoogleChrome => "google-chrome",
            BrowserProduct::MicrosoftEdge => "microsoft-edge",
            BrowserProduct::Chromium => "chromium",
            BrowserProduct::Brave => "BraveSoftware/Brave-Browser",
            BrowserProduct::Vivaldi => "vivaldi",
            BrowserProduct::Helium => "net.imput.helium",
            _ => return None,
        };
        let config = match std::env::var_os("XDG_CONFIG_HOME").filter(|dir| !dir.is_empty()) {
            Some(dir) => PathBuf::from(dir),
            None => PathBuf::from(std::env::var_os("HOME")?).join(".config"),
        };
        Some(config.join(name))
    }

    async fn process(&self, pid: i64) -> Result<BrowserProcess, BrowserRefusal> {
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).map_err(|_| gone(pid))?;
        let args = arguments(&cmdline);
        // Another user's executable is unreadable, but its name is not.
        let executable = std::fs::read_link(format!("/proc/{pid}/exe"))
            .ok()
            .or_else(|| args.first().map(PathBuf::from))
            .ok_or_else(|| gone(pid))?;
        Ok(BrowserProcess {
            classification: BrowserClassification::of_executable(&executable, &args),
            args,
        })
    }

    async fn process_fingerprint(&self, pid: i64) -> Result<ProcessFingerprint, BrowserRefusal> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).map_err(|_| gone(pid))?;
        let start_time = crate::proc_fs::process_start_time_from_stat(&stat);
        Ok(ProcessFingerprint {
            pid,
            start_time: Some(start_time.ok_or_else(|| gone(pid))?),
            executable: std::fs::read_link(format!("/proc/{pid}/exe"))
                .ok()
                .map(|path| path.to_string_lossy().into_owned()),
        })
    }

    async fn windows(&self, pid: i64) -> Result<Vec<NativeWindow>, BrowserRefusal> {
        let owner = u32::try_from(pid).map_err(|_| gone(pid))?;
        let list = move || {
            let hyprland = crate::wayland::hyprland::is_session();
            let windows = crate::wayland::list_windows_dispatch(Some(owner)).into_iter();
            let windows = windows.map(|window| {
                let [x, y, width, height] = if hyprland {
                    crate::wayland::hyprland::browser_bounds(window.xid).unwrap_or_default()
                } else {
                    [
                        window.x,
                        window.y,
                        window.width as i32,
                        window.height as i32,
                    ]
                    .map(f64::from)
                };
                NativeWindow {
                    id: window.xid,
                    title: window.title,
                    bounds: Rect {
                        x,
                        y,
                        width,
                        height,
                    },
                }
            });
            windows.collect()
        };
        Ok(tokio::task::spawn_blocking(list).await.unwrap_or_default())
    }

    async fn listening_ports(&self, pid: i64) -> Vec<u16> {
        let sockets: Vec<u64> = std::fs::read_dir(format!("/proc/{pid}/fd"))
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let target = std::fs::read_link(entry.ok()?.path()).ok()?;
                let inode = target.to_str()?.strip_prefix("socket:[")?;
                inode.strip_suffix(']')?.parse().ok()
            })
            .collect();
        let mut ports = Vec::new();
        for table in ["tcp", "tcp6"] {
            let table = std::fs::read_to_string(format!("/proc/{pid}/net/{table}"));
            for (port, inode) in loopback_listeners(&table.unwrap_or_default()) {
                if sockets.contains(&inode) && !ports.contains(&port) {
                    ports.push(port);
                }
            }
        }
        ports
    }

    fn input_activates(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joined_arguments_split_only_at_switches() {
        assert_eq!(
            arguments(b"/opt/helium https://a.test --user-data-dir=/tmp/a b --type=gpu\0"),
            [
                "/opt/helium https://a.test",
                "--user-data-dir=/tmp/a b",
                "--type=gpu"
            ]
        );
        assert_eq!(arguments(b"chrome\0a --b\0"), ["chrome", "a --b"]);
    }

    #[test]
    fn only_loopback_listeners_count() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
            0: 0100007F:2406 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 111 1\n\
            1: 00000000:2407 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 222 1\n\
            2: 0100007F:2408 0100007F:2406 01 00000000:00000000 00:00000000 00000000  1000        0 333 1\n";
        assert_eq!(loopback_listeners(table).collect::<Vec<_>>(), [(9222, 111)]);
    }

    #[tokio::test]
    async fn a_process_owns_only_the_ports_it_listens_on() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let pid = i64::from(std::process::id());
        assert!(LinuxBrowserPlatform
            .listening_ports(pid)
            .await
            .contains(&port));
        drop(listener);
        assert!(!LinuxBrowserPlatform
            .listening_ports(pid)
            .await
            .contains(&port));
    }

    #[tokio::test]
    async fn a_fingerprint_names_this_process_instance() {
        let pid = i64::from(std::process::id());
        let first = LinuxBrowserPlatform.process_fingerprint(pid).await.unwrap();
        assert!(first.matches(&LinuxBrowserPlatform.process_fingerprint(pid).await.unwrap()));
        assert!(LinuxBrowserPlatform
            .process_fingerprint(i64::MAX)
            .await
            .is_err());
    }
}
