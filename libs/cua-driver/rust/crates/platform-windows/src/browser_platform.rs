// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Where Windows keeps browsers, their profiles and their process facts.

use crate::standard_user_launch::{app_launch_token, create_process};
use crate::standard_user_token::OwnedHandle;
use async_trait::async_trait;
use cua_driver_core::browser::platform::BrowserChild;
use cua_driver_core::browser::{
    BrowserClassification, BrowserPlatform, BrowserProcess, BrowserProduct, NativeWindow,
    ProcessFingerprint, Rect,
};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, FILETIME, HWND, RECT, WAIT_TIMEOUT};
use windows::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, TCP_TABLE_OWNER_PID_LISTENER,
};
use windows::Win32::Networking::WinSock::AF_INET;
use windows::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, OpenProcess, TerminateProcess, WaitForSingleObject,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible, SW_SHOWNOACTIVATE,
};

/// How long a starting browser may not take the foreground.
const LAUNCH_GUARD: Duration = Duration::from_secs(3);

#[derive(Clone, Default)]
pub struct WindowsBrowserPlatform;

struct Child(OwnedHandle);

impl BrowserChild for Child {
    fn failure(&mut self) -> Option<String> {
        let mut code = 0;
        // SAFETY: the handle is owned and `code` outlives the call.
        unsafe {
            if WaitForSingleObject(self.0.raw(), 0) == WAIT_TIMEOUT {
                return None;
            }
            GetExitCodeProcess(self.0.raw(), &mut code).ok()?;
        }
        (code != 0).then(|| format!("exit code {code}"))
    }

    fn ran_as(&mut self, pid: i64) {
        let access = PROCESS_TERMINATE | PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
        // SAFETY: opening a process by id takes no pointers.
        if let Ok(process) = unsafe { OpenProcess(access, false, pid as u32) } {
            self.0 = OwnedHandle::new(process);
        }
    }

    fn close(&mut self) {
        // SAFETY: the handle is owned.
        unsafe {
            let _ = TerminateProcess(self.0.raw(), 1);
            WaitForSingleObject(self.0.raw(), 5000);
        }
    }
}

/// The loopback ports `pid` listens on, from a `MIB_TCPTABLE_OWNER_PID`: a
/// row count, then rows of state, local address and port, remote address and
/// port, and owner.
fn loopback_ports(table: &[u32], pid: u32) -> Vec<u16> {
    let Some((count, rows)) = table.split_first() else {
        return Vec::new();
    };
    rows.chunks_exact(6)
        .take(*count as usize)
        .filter(|row| row[5] == pid && row[1].to_ne_bytes()[0] == 127)
        .map(|row| u16::from_be(row[2] as u16))
        .collect()
}

// Window activity is not a click. Keep the indicator near the top of the
// browser, using physical coordinates throughout, even on a scaled display
// whose origin is negative or falls beyond a differently scaled monitor.
fn indicator(rect: RECT) -> Option<(f64, f64)> {
    let (left, top) = (f64::from(rect.left), f64::from(rect.top));
    let (width, height) = (f64::from(rect.right) - left, f64::from(rect.bottom) - top);
    (width > 0.0 && height > 0.0).then(|| (left + width / 2.0, top + (height / 2.0).min(64.0)))
}

pub(crate) fn anchor(pid: i64, window: u64) -> Option<(f64, f64)> {
    let hwnd = HWND(window as *mut _);
    let mut owner = 0;
    let mut rect = RECT::default();
    // SAFETY: these queries borrow only local output buffers. A closed or
    // recycled HWND cannot establish a matching visible browser window.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return None;
        }
        GetWindowRect(hwnd, &mut rect).ok()?;
        if GetWindowThreadProcessId(hwnd, Some(&mut owner)) == 0 || i64::from(owner) != pid {
            return None;
        }
    }
    indicator(rect)
}

pub(crate) fn indicate(
    cursors: &cursor_overlay::CursorRegistry,
    session: &str,
    pid: i64,
    window: u64,
) {
    use cursor_overlay::{OverlayCommand, OVERLAY};
    if !OVERLAY.is_enabled(session) || !cursor_overlay::draws_cursor(session) {
        return;
    }
    let Some((x, y)) = anchor(pid, window) else {
        return;
    };
    if OVERLAY.send(session, OverlayCommand::BrowserAim { pid, window, x, y }) {
        cursors.update_position(session, x, y);
    }
}

/// A window's outer rectangle in the unscaled pixels Chromium reports.
fn bounds(hwnd: u64) -> Option<Rect> {
    let hwnd = HWND(hwnd as *mut _);
    let mut rect = RECT::default();
    // SAFETY: a stale handle makes these calls fail, and `rect` outlives them.
    let scale = unsafe {
        GetWindowRect(hwnd, &mut rect).ok()?;
        f64::from(GetDpiForWindow(hwnd).max(1)) / 96.0
    };
    Some(Rect {
        x: f64::from(rect.left) / scale,
        y: f64::from(rect.top) / scale,
        width: f64::from(rect.right - rect.left) / scale,
        height: f64::from(rect.bottom - rect.top) / scale,
    })
}

#[async_trait]
impl BrowserPlatform for WindowsBrowserPlatform {
    fn executables(&self) -> Vec<PathBuf> {
        let roots = ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"];
        [
            r"Google\Chrome\Application\chrome.exe",
            r"Microsoft\Edge\Application\msedge.exe",
            r"BraveSoftware\Brave-Browser\Application\brave.exe",
            r"Chromium\Application\chrome.exe",
        ]
        .iter()
        .flat_map(|app| {
            roots
                .iter()
                .filter_map(move |root| Some(PathBuf::from(std::env::var_os(root)?).join(app)))
        })
        .collect()
    }

    fn default_profile(&self, product: BrowserProduct) -> Option<PathBuf> {
        let name = match product {
            BrowserProduct::GoogleChrome => r"Google\Chrome",
            BrowserProduct::MicrosoftEdge => r"Microsoft\Edge",
            BrowserProduct::Chromium => "Chromium",
            BrowserProduct::Brave => r"BraveSoftware\Brave-Browser",
            BrowserProduct::Vivaldi => "Vivaldi",
            _ => return None,
        };
        let root = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
        Some(root.join(name).join("User Data"))
    }

    async fn process(&self, pid: i64) -> Option<BrowserProcess> {
        let target = u32::try_from(pid).ok()?;
        let (name, path) = crate::win32::apps::process_name_and_path(target)?;
        let args = crate::win32::apps::process_arguments(target).unwrap_or_default();
        let executable = PathBuf::from(path.unwrap_or(name));
        Some(BrowserProcess {
            classification: BrowserClassification::of_executable(&executable, &args),
            args,
        })
    }

    async fn process_fingerprint(&self, pid: i64) -> Option<ProcessFingerprint> {
        let target = u32::try_from(pid).ok()?;
        // SAFETY: opening a process by id takes no pointers.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, target) };
        let process = OwnedHandle::new(process.ok()?);
        let mut times = [FILETIME::default(); 4];
        let [created, exited, kernel, user] = &mut times;
        // SAFETY: the handle is owned and the four times outlive the call.
        unsafe { GetProcessTimes(process.raw(), created, exited, kernel, user) }.ok()?;
        let path = crate::win32::apps::image_path(process.raw(), &mut vec![0; 32_768])
            .map(String::from_utf16_lossy);
        Some(ProcessFingerprint {
            pid,
            start_time: Some(
                u64::from(times[0].dwHighDateTime) << 32 | u64::from(times[0].dwLowDateTime),
            ),
            // Capability manifests name executables by their canonical path.
            executable: path.map(|path| match std::fs::canonicalize(&path) {
                Ok(canonical) => canonical.to_string_lossy().into_owned(),
                Err(_) => path,
            }),
        })
    }

    async fn windows(&self, pid: i64) -> Option<Vec<NativeWindow>> {
        let target = u32::try_from(pid).ok()?;
        let list = move || crate::win32::list_windows(Some(target));
        let windows = tokio::task::spawn_blocking(list).await.unwrap_or_default();
        let native = |window: crate::win32::WindowInfo| {
            Some(NativeWindow {
                bounds: bounds(window.hwnd)?,
                id: window.hwnd,
                title: window.title,
            })
        };
        Some(windows.into_iter().filter_map(native).collect())
    }

    async fn listening_ports(&self, pid: i64) -> Vec<u16> {
        let mut size = 0;
        // The table can grow between the call that sizes it and the read.
        for _ in 0..4 {
            let mut table = vec![0u32; (size as usize).div_ceil(4)];
            // SAFETY: `table` holds the `size` bytes it is said to.
            let status = unsafe {
                GetExtendedTcpTable(
                    Some(table.as_mut_ptr().cast()),
                    &mut size,
                    false,
                    AF_INET.0.into(),
                    TCP_TABLE_OWNER_PID_LISTENER,
                    0,
                )
            };
            if status == 0 {
                return loopback_ports(&table, pid as u32);
            }
            if status != ERROR_INSUFFICIENT_BUFFER.0 {
                break;
            }
        }
        Vec::new()
    }

    /// An elevated driver starts the browser as a standard user.
    fn launch(&self, command: Command) -> std::io::Result<Box<dyn BrowserChild>> {
        let args: Vec<Vec<u16>> = command
            .get_args()
            .map(|arg| arg.encode_wide().collect())
            .collect();
        let hold = (!cua_driver_core::desktop_state::DesktopMode::foreground())
            .then(crate::focus::hold_foreground);
        let program: Vec<u16> = command.get_program().encode_wide().collect();
        let (_, process) = app_launch_token()
            .and_then(|token| {
                let line = crate::launch_token::windows_command_line(&program, &args)?;
                create_process(&token, &program, line, SW_SHOWNOACTIVATE.0)
            })
            .map_err(std::io::Error::other)?;
        std::thread::spawn(move || {
            std::thread::sleep(LAUNCH_GUARD);
            drop(hold);
        });
        Ok(Box::new(Child(process)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_indicator_uses_physical_window_coordinates() {
        let mut rect = RECT {
            left: 3840,
            top: -400,
            right: 5440,
            bottom: 800,
        };
        assert_eq!(indicator(rect), Some((4640.0, -336.0)));
        rect = RECT {
            left: -1600,
            top: 0,
            right: 0,
            bottom: 100,
        };
        assert_eq!(indicator(rect), Some((-800.0, 50.0)));
        assert_eq!(indicator(RECT::default()), None);
    }

    #[test]
    fn only_this_process_loopback_listeners_count() {
        let row = |address: [u8; 4], port: u16, pid| {
            let address = u32::from_ne_bytes(address);
            [2, address, u32::from(port.to_be()), 0, 0, pid]
        };
        let rows = [
            row([127, 0, 0, 1], 9222, 7),
            row([0, 0, 0, 0], 80, 7),
            row([127, 0, 0, 1], 9223, 8),
        ];
        let table: Vec<u32> = std::iter::once(3).chain(rows.concat()).collect();
        assert_eq!(loopback_ports(&table, 7), [9222]);
        assert_eq!(loopback_ports(&[], 7), [0u16; 0]);
    }

    #[tokio::test]
    async fn a_process_owns_only_the_ports_it_listens_on() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let pid = i64::from(std::process::id());
        assert!(WindowsBrowserPlatform
            .listening_ports(pid)
            .await
            .contains(&port));
    }

    #[tokio::test]
    async fn process_facts_come_from_the_process_itself() {
        let pid = i64::from(std::process::id());
        let process = WindowsBrowserPlatform.process(pid).await.unwrap();
        assert_eq!(process.args, std::env::args().collect::<Vec<_>>());
        assert!(!process.classification.is_browser());
        let first = WindowsBrowserPlatform
            .process_fingerprint(pid)
            .await
            .unwrap();
        assert!(first.matches(
            &WindowsBrowserPlatform
                .process_fingerprint(pid)
                .await
                .unwrap()
        ));
    }
}
