// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Enumerate running processes on Windows.
//!
//! Uses CreateToolhelp32Snapshot / Process32FirstW / Process32NextW (simpler
//! and more portable than NtQuerySystemInformation or EnumProcesses+psapi).

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};

pub use crate::process_selection::ProcessInfo;
use crate::process_selection::{descendants_from_processes, related_processes_from_processes};

/// Return all running processes (pid, parent_pid, executable name).
pub fn list_processes() -> Vec<ProcessInfo> {
    let mut result = Vec::new();
    unsafe {
        let snap = match CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            Ok(h) => h,
            Err(_) => return result,
        };

        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };

        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let name = decode_wstr(&entry.szExeFile);
                result.push(ProcessInfo {
                    pid: entry.th32ProcessID,
                    parent_pid: entry.th32ParentProcessID,
                    name,
                });
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    result
}

/// Query the full image path, including paths longer than MAX_PATH.
pub(crate) fn process_executable_path(pid: u32) -> Option<String> {
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let path = image_path(process, &mut vec![0; 32_768]).map(String::from_utf16_lossy);
        let _ = CloseHandle(process);
        path
    }
}

/// A browser fingerprint must query the image on the handle that supplied
/// the process creation time, even if the PID is reused during the read.
pub(crate) fn image_path(process: HANDLE, buffer: &mut [u16]) -> Option<&[u16]> {
    use windows::core::PWSTR;
    use windows::Win32::System::Threading::{QueryFullProcessImageNameW, PROCESS_NAME_FORMAT};

    let mut len = buffer.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buffer.as_mut_ptr()),
            &mut len,
        )
        .ok()?;
    }
    (len > 0 && (len as usize) < buffer.len()).then(|| &buffer[..len as usize])
}

/// Name one window owner without enumerating the process table. Toolhelp
/// can still supply a basename when Windows denies the image path query.
pub(crate) fn process_name_and_path(pid: u32) -> Option<(String, Option<String>)> {
    if let Some(path) = process_executable_path(pid) {
        if let Some(name) = std::path::Path::new(&path).file_name() {
            return Some((name.to_string_lossy().into_owned(), Some(path)));
        }
    }
    list_processes()
        .into_iter()
        .find(|process| process.pid == pid)
        .map(|process| (process.name, None))
}

/// The arguments `pid` was started with, its program first.
pub(crate) fn process_arguments(pid: u32) -> Option<Vec<String>> {
    use windows::core::PCWSTR;
    use windows::Wdk::System::Threading::{NtQueryInformationProcess, PROCESSINFOCLASS};
    use windows::Win32::Foundation::{LocalFree, HLOCAL, UNICODE_STRING};
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    use windows::Win32::UI::Shell::CommandLineToArgvW;

    const PROCESS_COMMAND_LINE_INFORMATION: PROCESSINFOCLASS = PROCESSINFOCLASS(60);

    // SAFETY: each buffer outlives the call that fills it and is as large as
    // that call is told, and Windows returns a string inside the buffer.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let read = |buffer: *mut std::ffi::c_void, size: u32, needed: &mut u32| {
            let class = PROCESS_COMMAND_LINE_INFORMATION;
            NtQueryInformationProcess(process, class, buffer, size, needed)
        };
        let mut size = 0;
        let _ = read(std::ptr::null_mut(), 0, &mut size);
        let mut buffer = vec![0u64; (size as usize).div_ceil(8).max(2)];
        let status = read(buffer.as_mut_ptr().cast(), size, &mut 0);
        let _ = CloseHandle(process);
        status.ok().ok()?;
        let text = &*buffer.as_ptr().cast::<UNICODE_STRING>();
        if text.Buffer.is_null() || text.Length == 0 {
            return None;
        }
        let mut line =
            std::slice::from_raw_parts(text.Buffer.0, usize::from(text.Length) / 2).to_vec();
        line.push(0);
        let mut count = 0;
        let list = CommandLineToArgvW(PCWSTR(line.as_ptr()), &mut count);
        if list.is_null() {
            return None;
        }
        let args = std::slice::from_raw_parts(list, count as usize)
            .iter()
            .map(|arg| String::from_utf16_lossy(arg.as_wide()))
            .collect();
        LocalFree(Some(HLOCAL(list.cast())));
        Some(args)
    }
}

/// Return `true` only when `pid` is positively known to have exited.
///
/// PID `0` (unknown/brokered) and processes that cannot be opened due to
/// access restrictions return `false` so callers fail safe and keep waiting.
pub(crate) fn is_process_exited(pid: u32) -> bool {
    use windows::Win32::Foundation::{ERROR_INVALID_PARAMETER, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };

    if pid == 0 {
        return false;
    }
    unsafe {
        match OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            Ok(handle) => {
                let exited = WaitForSingleObject(handle, 0) == WAIT_OBJECT_0;
                let _ = CloseHandle(handle);
                exited
            }
            Err(error) => error.code() == ERROR_INVALID_PARAMETER.to_hresult(),
        }
    }
}

/// Package identity Windows attests for a running process. Both fields are
/// `None` for an unpackaged (classic Win32) process.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageIdentity {
    /// Package family name, e.g. `Microsoft.WindowsNotepad_8wekyb3d8bbwe`.
    pub family_name: Option<String>,
    /// Application User Model ID, `{PackageFamilyName}!{AppId}`. `None` for a
    /// packaged process that was not activated as an application.
    pub app_user_model_id: Option<String>,
}

/// Read the package identity of `pid` from its process token. Unlike the
/// executable name, this cannot be claimed by an unpackaged process.
pub fn process_package_identity(pid: u32) -> PackageIdentity {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::Storage::Packaging::Appx::{
        GetApplicationUserModelId, GetPackageFamilyName,
    };
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    unsafe {
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return PackageIdentity::default();
        };
        // PACKAGE_FAMILY_NAME_MAX_LENGTH is 64 and
        // APPLICATION_USER_MODEL_ID_MAX_LENGTH is 130 (plus the terminator).
        let mut family = [0_u16; 128];
        let mut family_len = family.len() as u32;
        let family_name =
            (GetPackageFamilyName(process, &mut family_len, Some(PWSTR(family.as_mut_ptr())))
                == ERROR_SUCCESS)
                .then(|| decode_wstr(&family))
                .filter(|value| !value.is_empty());
        let mut aumid = [0_u16; 256];
        let mut aumid_len = aumid.len() as u32;
        let app_user_model_id =
            (GetApplicationUserModelId(process, &mut aumid_len, Some(PWSTR(aumid.as_mut_ptr())))
                == ERROR_SUCCESS)
                .then(|| decode_wstr(&aumid))
                .filter(|value| !value.is_empty());
        let _ = CloseHandle(process);
        PackageIdentity {
            family_name,
            app_user_model_id,
        }
    }
}

fn decode_wstr(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// Return all transitive descendants of `root_pid` (BFS through the process
/// tree). Includes processes that may have been spawned *after* `root_pid`
/// itself exited — useful for tracking launcher-stub chains where the
/// originally-launched binary re-execs into another process and exits (GIMP's
/// `gimp-3.exe` → `gimp-3.2.exe`; LibreOffice's `swriter.exe` → `soffice.bin`).
///
/// The result is in arrival order, which on Windows tends to correlate with
/// process-creation order — useful when picking the "main" descendant to
/// query for windows. Always includes `root_pid` itself first (even if it's
/// no longer alive, callers handle the empty-windows case the same way).
pub fn list_descendants(root_pid: u32) -> Vec<u32> {
    let all = list_processes();
    descendants_from_processes(root_pid, &all)
}

/// Whether `pid` names a process that has not exited. A process this one may
/// not open still counts.
pub fn process_exists(pid: u32) -> bool {
    use windows::Win32::Foundation::{ERROR_INVALID_PARAMETER, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };
    if pid == 0 {
        return false;
    }
    // SAFETY: the handle is owned below and only waited on, without blocking.
    unsafe {
        match OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            Ok(process) => {
                let process = windows::core::Owned::new(process);
                WaitForSingleObject(*process, 0) != WAIT_OBJECT_0
            }
            Err(error) => error.code() != ERROR_INVALID_PARAMETER.to_hresult(),
        }
    }
}

/// When `pid` started, as raw `FILETIME` ticks. With the pid it names one
/// process run, since Windows reuses pids.
pub(crate) fn process_started(pid: u32) -> Option<u64> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: the handle is owned below and the four times outlive the call.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let process = windows::core::Owned::new(process);
        GetProcessTimes(*process, &mut created, &mut exited, &mut kernel, &mut user).ok()?;
    }
    Some(u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime))
}

/// Return the launch receipt root and its transitive descendants, root first.
/// Executable-name similarity does not establish launch ancestry.
pub fn related_processes(root_pid: u32, _exe_basename: &str) -> Vec<u32> {
    related_processes_from_processes(root_pid, _exe_basename, &list_processes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_image_matches_the_running_executable() {
        let pid = std::process::id();
        let (name, path) = process_name_and_path(pid).expect("query own executable");
        let listed = list_processes().into_iter().find(|p| p.pid == pid).unwrap();
        assert_eq!(name, listed.name);
        assert_eq!(
            std::fs::canonicalize(path.unwrap()).unwrap(),
            std::env::current_exe().unwrap().canonicalize().unwrap()
        );
    }

    /// #10334: `launch_app` reports an app that has exited as not running.
    #[test]
    fn only_a_process_that_has_not_exited_exists() {
        assert!(process_exists(std::process::id()));
        assert!(!process_exists(0));
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/c", "exit 3"])
            .spawn()
            .unwrap();
        child.wait().unwrap();
        // `child` still holds the process object, so its pid is not reused.
        assert!(!process_exists(child.id()));
    }

    #[test]
    fn a_process_start_time_is_stable_and_tells_runs_apart() {
        let own = process_started(std::process::id()).expect("query own start time");
        assert_eq!(process_started(std::process::id()), Some(own));
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/c", "exit 0"])
            .spawn()
            .unwrap();
        let started = process_started(child.id()).expect("query child start time");
        child.wait().unwrap();
        assert!(started > own, "the child started after this process");
        assert_eq!(process_started(0), None);
    }

    #[test]
    fn unpackaged_test_process_has_no_package_identity() {
        assert_eq!(
            process_package_identity(std::process::id()),
            PackageIdentity::default()
        );
    }
}
