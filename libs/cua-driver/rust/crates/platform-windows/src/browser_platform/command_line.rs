// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Fresh process arguments for Windows browser classification and port discovery.

use super::{
    BrowserRefusal, GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, FILETIME,
    PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
};
use std::future::Future;
use std::mem::size_of;
use windows::core::{s, w, Owned, PWSTR};
use windows::Win32::Foundation::{HANDLE, STILL_ACTIVE, UNICODE_STRING};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Threading::GetExitCodeProcess;

// The CIM future is lazy: keep the original errors on unsupported systems
// without starting a PowerShell process for every successful lookup.
pub(super) async fn lookup(
    pid: u32,
    fallback: impl Future<Output = Result<String, BrowserRefusal>>,
) -> Result<String, BrowserRefusal> {
    match tokio::task::spawn_blocking(move || query(pid)).await {
        Ok(Some(line)) => Ok(line),
        _ => fallback.await,
    }
}

// ProcessCommandLineInformation returns a UNICODE_STRING followed by its
// UTF-16 storage. The length fields count bytes, not code units.
#[repr(C)]
struct CommandLine {
    header: UNICODE_STRING,
    text: [u16; 32768],
}

impl CommandLine {
    fn new() -> Self {
        Self {
            header: UNICODE_STRING::default(),
            text: [0; 32768],
        }
    }

    fn decode(&self, returned: usize) -> Option<String> {
        let length = usize::from(self.header.Length);
        let capacity = usize::from(self.header.MaximumLength);
        if returned > size_of::<Self>()
            || returned < size_of::<UNICODE_STRING>() + capacity
            || self.header.Buffer.0.cast_const() != self.text.as_ptr()
            || !capacity.is_multiple_of(2)
            || !length.is_multiple_of(2)
            || length > capacity
        {
            return None;
        }
        // Never follow a returned pointer. Only read our own bounded array.
        let units = self.text.get(..length / 2)?;
        if units.contains(&0) {
            return None;
        }
        let line = String::from_utf16(units).ok()?.trim().to_owned();
        (!line.is_empty()).then_some(line)
    }
}

fn live_identity(handle: &Owned<HANDLE>) -> Option<(FILETIME, Vec<u16>)> {
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let mut status = 0;
    let mut path = vec![0u16; 32768];
    let mut len = path.len() as u32;
    // SAFETY: the handle stays open and each output is writable for its declared size.
    unsafe {
        QueryFullProcessImageNameW(
            **handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(path.as_mut_ptr()),
            &mut len,
        )
        .ok()?;
        GetProcessTimes(**handle, &mut created, &mut exited, &mut kernel, &mut user).ok()?;
        GetExitCodeProcess(**handle, &mut status).ok()?;
    }
    if len == 0
        || len as usize >= path.len()
        || created == FILETIME::default()
        || exited != FILETIME::default()
        || status != STILL_ACTIVE.0 as u32
    {
        return None;
    }
    path.truncate(len as usize);
    Some((created, path))
}

fn query(pid: u32) -> Option<String> {
    // The native API and information class are not a stable Win32 contract.
    // Resolve the export from the already-loaded system module at runtime.
    const PROCESS_COMMAND_LINE_INFORMATION: u32 = 60;
    type Query =
        unsafe extern "system" fn(HANDLE, u32, *mut std::ffi::c_void, u32, *mut u32) -> i32;
    // SAFETY: ntdll remains loaded for the process lifetime. The signature
    // matches NtQueryInformationProcess; OpenProcess gives us one owned handle.
    let (read, handle) = unsafe {
        let module = GetModuleHandleW(w!("ntdll.dll")).ok()?;
        let address = GetProcAddress(module, s!("NtQueryInformationProcess"))?;
        let read = std::mem::transmute::<unsafe extern "system" fn() -> isize, Query>(address);
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        (read, Owned::new(handle))
    };
    let before = live_identity(&handle)?;
    let mut output = CommandLine::new();
    let mut returned = 0;
    // SAFETY: one synchronous query into an aligned, initialized, fixed-size
    // buffer. Keep it in place until the inline buffer address is checked.
    let status = unsafe {
        read(
            *handle,
            PROCESS_COMMAND_LINE_INFORMATION,
            std::ptr::from_mut(&mut output).cast(),
            size_of::<CommandLine>() as u32,
            &mut returned,
        )
    };
    if status != 0 || live_identity(&handle)? != before {
        return None;
    }
    output.decode(returned as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser_platform::BrowserRefusalCode;
    use windows::core::PCWSTR;

    #[tokio::test]
    async fn current_process_matches_full_command_line_without_cim() {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCommandLineW() -> *const u16;
        }
        // SAFETY: the OS owns this process's NUL-terminated command line.
        let expected = unsafe { PCWSTR(GetCommandLineW()).to_string().unwrap() };
        let actual = lookup(std::process::id(), async {
            panic!("unexpected CIM lookup")
        })
        .await;
        // Do not include process arguments in assertion diagnostics.
        assert!(actual.as_deref().ok() == Some(expected.trim()));
    }

    #[tokio::test]
    async fn unavailable_process_preserves_fallback_refusal() {
        let result = lookup(0, async {
            Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserBindingStale,
                "synthetic refusal",
            ))
        })
        .await;
        assert_eq!(
            result.unwrap_err().code,
            BrowserRefusalCode::BrowserBindingStale
        );
    }

    #[test]
    fn exited_process_has_no_native_result() {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        assert!(child.wait().unwrap().success());
        assert!(query(child.id()).is_none());
    }

    #[test]
    fn decodes_only_complete_inline_utf16() {
        let mut data = CommandLine::new();
        let line = r#"app.exe "--user-data-dir=C:\Tést Profile" --type=renderer"#;
        let units: Vec<_> = line.encode_utf16().collect();
        data.text[..units.len()].copy_from_slice(&units);
        let length = (units.len() * 2) as u16;
        let returned = size_of::<UNICODE_STRING>() + usize::from(length) + 2;
        data.header.Length = length;
        data.header.MaximumLength = length + 2;
        data.header.Buffer = PWSTR(data.text.as_mut_ptr());
        assert_eq!(data.decode(returned).as_deref(), Some(line));
        assert!(data.decode(returned - 1).is_none());
        assert!(data.decode(size_of::<CommandLine>() + 1).is_none());
        data.header.Buffer = PWSTR(data.text[1..].as_mut_ptr());
        assert!(data.decode(returned).is_none());
        data.header.Buffer = PWSTR(data.text.as_mut_ptr());
        for (len, cap) in [(0, 0), (3, 4), (2, 3), (6, 4)] {
            data.header.Length = len;
            data.header.MaximumLength = cap;
            assert!(data.decode(returned).is_none());
        }
        data.header.Length = 4;
        for invalid in [[65, 0], [0xd800, 65], [32, 32]] {
            data.text[..2].copy_from_slice(&invalid);
            assert!(data.decode(returned).is_none());
        }
    }
}
