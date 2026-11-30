// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Shared, one-shot standard-user shell launch entry point.
#![cfg(windows)]

use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStrExt;
use windows::core::PCWSTR;

/// First argument that turns this Driver executable into the shell launch
/// helper. Never a public command.
pub const SHELL_LAUNCH_HELPER_FLAG: &str = "--cua-driver-standard-user-shell-launch";

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().collect()
}

fn nul_terminated(mut value: Vec<u16>) -> Vec<u16> {
    value.push(0);
    value
}

/// Entry point for the helper. The Driver's `main` calls this first; it
/// returns `None` for every ordinary invocation.
pub fn run_shell_launch_helper_if_requested() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(OsStr::new(SHELL_LAUNCH_HELPER_FLAG)) {
        return None;
    }
    let rest: Vec<OsString> = args.collect();
    let result = match rest.as_slice() {
        [n_show, file, parameters] => match n_show.to_str().and_then(|v| v.parse::<i32>().ok()) {
            Some(n_show) => helper_shell_execute(file, parameters, n_show),
            None => Err("the launch helper received an invalid show state".to_owned()),
        },
        _ => Err("the launch helper received malformed arguments".to_owned()),
    };
    match result {
        Ok(pid) => {
            println!("ok {pid}");
            Some(0)
        }
        Err(message) => {
            println!("error {message}");
            Some(1)
        }
    }
}

fn helper_shell_execute(file: &OsStr, parameters: &OsStr, n_show: i32) -> Result<u32, String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Com::{
        CoInitializeEx, COINIT, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    };
    use windows::Win32::System::Threading::GetProcessId;
    use windows::Win32::UI::Shell::{
        ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    };

    // Shell verbs may be implemented by COM handlers.
    let _ = unsafe {
        CoInitializeEx(
            None,
            COINIT(COINIT_APARTMENTTHREADED.0 | COINIT_DISABLE_OLE1DDE.0),
        )
    };
    let verb = nul_terminated(wide(OsStr::new("open")));
    let file = nul_terminated(wide(file));
    let parameters_wide = nul_terminated(wide(parameters));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: if parameters.is_empty() {
            PCWSTR::null()
        } else {
            PCWSTR(parameters_wide.as_ptr())
        },
        nShow: n_show,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }.map_err(|error| error.to_string())?;
    if info.hProcess.is_invalid() {
        return Ok(0);
    }
    let pid = unsafe { GetProcessId(info.hProcess) };
    let _ = unsafe { CloseHandle(info.hProcess) };
    Ok(pid)
}
