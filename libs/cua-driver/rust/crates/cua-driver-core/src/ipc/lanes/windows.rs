// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pagefile-backed Local\ mappings, with a random per-connection name
//! conveyed only over the authenticated pipe. The protected DACL grants
//! only the current user's SID, and only SECTION_MAP_READ on subsequent opens.

use super::ring::SIZE;
use anyhow::{ensure, Result};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use uuid::Uuid;
use windows::{
    core::{PCWSTR, PWSTR},
    Win32::{
        Foundation::{
            GetLastError, LocalFree, ERROR_ALREADY_EXISTS, HANDLE, HLOCAL, INVALID_HANDLE_VALUE,
        },
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                SDDL_REVISION_1,
            },
            GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
            TOKEN_USER,
        },
        System::{
            Memory::{
                CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP,
                FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
            },
            Threading::{
                GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
    },
};

/// The same token lookup for the named pipe, its peer and its frame mapping.
pub fn process_user_sid(pid: Option<u32>) -> Result<String> {
    // SAFETY: owned handles live through the token query. The variable-sized
    // TOKEN_USER data (including its SID) lives through conversion to UTF-16.
    unsafe {
        let process = pid
            .map(|id| {
                OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id)
                    .map(|p| OwnedHandle::from_raw_handle(p.0))
            })
            .transpose()?;
        let raw = process
            .as_ref()
            .map_or_else(|| GetCurrentProcess(), |p| HANDLE(p.as_raw_handle()));
        let mut token = HANDLE::default();
        OpenProcessToken(raw, TOKEN_QUERY, &mut token)?;
        let _token = OwnedHandle::from_raw_handle(token.0);
        let mut len = 0;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut len);
        ensure!(
            len as usize >= size_of::<TOKEN_USER>(),
            "missing token user"
        );
        let mut data = vec![0usize; (len as usize).div_ceil(size_of::<usize>())];
        GetTokenInformation(
            token,
            TokenUser,
            Some(data.as_mut_ptr().cast()),
            len,
            &mut len,
        )?;
        let user = &*data.as_ptr().cast::<TOKEN_USER>();
        let mut sid = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut sid)?;
        let text = sid.to_string();
        LocalFree(Some(HLOCAL(sid.0.cast())));
        Ok(text?)
    }
}

pub(super) type ReadHandle = Uuid;
pub(super) struct Mapping {
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    _handle: OwnedHandle,
}

// SAFETY: a view is process-wide. Only the ring module accesses its words,
// with aligned atomics. The final owner unmaps after the last borrow ends.
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}

impl Mapping {
    fn map(handle: OwnedHandle, access: FILE_MAP) -> Result<Self> {
        // SAFETY: Windows checks access and mapping length for the live handle.
        let view = unsafe { MapViewOfFile(HANDLE(handle.as_raw_handle()), access, 0, 0, SIZE) };
        if view.Value.is_null() {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Self {
            view,
            _handle: handle,
        })
    }

    pub(super) fn as_ptr(&self) -> *const u8 {
        self.view.Value.cast()
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: exactly this view was returned by MapViewOfFile.
        unsafe {
            let _ = UnmapViewOfFile(self.view);
        }
    }
}

fn name(id: &Uuid) -> Vec<u16> {
    format!("Local\\cua-frames-{id}\0").encode_utf16().collect()
}

pub(super) fn create() -> Result<(Mapping, ReadHandle)> {
    let id = Uuid::new_v4();
    let name = name(&id);
    let sid = process_user_sid(None)?;
    let sddl: Vec<u16> = format!("D:P(A;;0x0004;;;{sid})\0").encode_utf16().collect();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: strings are terminated. The descriptor is live until creation
    // returns and freed on both paths. Never map a pre-existing object.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )?;
        let attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        let handle = CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            Some(&attrs),
            PAGE_READWRITE,
            0,
            SIZE as u32,
            PCWSTR(name.as_ptr()),
        );
        let last = GetLastError();
        LocalFree(Some(HLOCAL(sd.0)));
        let handle = OwnedHandle::from_raw_handle(handle?.0);
        ensure!(last != ERROR_ALREADY_EXISTS, "frame mapping already exists");
        Ok((Mapping::map(handle, FILE_MAP_WRITE)?, id))
    }
}

pub(super) fn open(id: &ReadHandle) -> Result<Mapping> {
    let name = name(id);
    // SAFETY: name is terminated and the returned handle is owned once.
    let handle = unsafe {
        OwnedHandle::from_raw_handle(
            OpenFileMappingW(FILE_MAP_READ.0, false, PCWSTR(name.as_ptr()))?.0,
        )
    };
    Mapping::map(handle, FILE_MAP_READ)
}

#[cfg(test)]
#[test]
fn reader_can_open_only_read_access_and_last_drop_deletes_the_mapping() {
    let (producer, id) = create().unwrap();
    let reader = open(&id).unwrap();
    let name = name(&id);
    // SAFETY: the local name is NUL-terminated for the duration of the call.
    let write = unsafe { OpenFileMappingW(FILE_MAP_WRITE.0, false, PCWSTR(name.as_ptr())) };
    assert!(write.is_err(), "subsequent open requested write access");
    drop(producer);
    assert!(open(&id).is_ok());
    drop(reader);
    assert!(open(&id).is_err());
}
