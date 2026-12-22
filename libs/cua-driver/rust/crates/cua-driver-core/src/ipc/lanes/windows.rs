// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pagefile-backed frame mappings with a random per-connection name conveyed
//! only over the authenticated pipe. The daemon creates each mapping in its
//! own `Local\` namespace with a protected DACL granting only the current
//! user's SID `SECTION_MAP_READ` on subsequent opens. Clients resolve the
//! namespace from the kernel-reported pipe server session ID so Session 0
//! callers (such as Windows OpenSSH) can read an interactive desktop daemon's
//! mapping without changing the wire protocol or trusting peer-supplied paths.

use super::ring::SIZE;
use anyhow::{ensure, Result};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use tokio::net::windows::named_pipe::NamedPipeClient;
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
            GetTokenInformation, TokenSessionId, TokenUser, PSECURITY_DESCRIPTOR,
            SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
        },
        System::{
            Memory::{
                CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP,
                FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
            },
            Pipes::GetNamedPipeServerSessionId,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ReadHandle {
    id: Uuid,
    server_session: Option<u32>,
}

impl ReadHandle {
    pub(super) fn local(id: Uuid) -> Self {
        Self {
            id,
            server_session: None,
        }
    }

    pub(super) fn for_session(id: Uuid, server_session: u32) -> Self {
        Self {
            id,
            server_session: Some(server_session),
        }
    }

    pub(super) fn wire_id(&self) -> Uuid {
        self.id
    }
}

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

/// Session ID of the calling process from its primary token (`TokenSessionId`).
pub(super) fn current_session_id() -> Result<u32> {
    // SAFETY: the token handle is owned for the duration of GetTokenInformation
    // and `session_id` is a valid, aligned `u32` out-parameter.
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        let _token = OwnedHandle::from_raw_handle(token.0);
        let mut session_id = 0_u32;
        let mut len = 0_u32;
        GetTokenInformation(
            token,
            TokenSessionId,
            Some((&mut session_id as *mut u32).cast()),
            size_of::<u32>() as u32,
            &mut len,
        )?;
        ensure!(
            len as usize == size_of::<u32>(),
            "unexpected TokenSessionId buffer size"
        );
        Ok(session_id)
    }
}

/// Kernel-reported Windows session ID of the named pipe server.
///
/// Queries `GetNamedPipeServerSessionId` on the connected pipe handle and
/// returns any Win32 error to the caller so the client never guesses a
/// namespace or trusts a peer-supplied session number.
pub(super) fn pipe_server_session_id(pipe: &NamedPipeClient) -> Result<u32> {
    let mut session_id = 0_u32;
    // SAFETY: `pipe` stays open across the call and `session_id` is valid for writes.
    unsafe {
        GetNamedPipeServerSessionId(HANDLE(pipe.as_raw_handle()), &mut session_id)?;
    }
    Ok(session_id)
}

fn local_name(id: &Uuid) -> String {
    format!("Local\\cua-frames-{id}")
}

/// Resolve the Windows object namespace for a frame mapping.
///
/// Same-session clients keep `Local\`. A client in another session (such as
/// an OpenSSH shell in Session 0 talking to an interactive desktop daemon in
/// Session 1+) resolves the daemon's namespace from the kernel-reported
/// `GetNamedPipeServerSessionId`: `Global\` when the server lives in Session 0
/// (`\BaseNamedObjects`) and `Session\<id>\` for Session 1+
/// (`\Sessions\BNOLINKS\<id>` -> `\Sessions\<id>\BaseNamedObjects`).
///
/// Note: Microsoft documents `Session\` as reserved for system use; we rely on
/// it only when the kernel reports a distinct non-zero local pipe server
/// session, and never accept a namespace or session number from wire JSON.
fn mapping_name_for_sessions(id: &Uuid, client_session: u32, server_session: u32) -> String {
    if server_session == client_session {
        local_name(id)
    } else if server_session == 0 {
        format!("Global\\cua-frames-{id}")
    } else {
        format!("Session\\{server_session}\\cua-frames-{id}")
    }
}

fn wide_nul(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn open_named(name: &str) -> std::result::Result<OwnedHandle, windows::core::Error> {
    let wide = wide_nul(name);
    // SAFETY: `wide` is NUL-terminated for the duration of the call and the
    // returned handle is uniquely owned on success.
    unsafe {
        OpenFileMappingW(FILE_MAP_READ.0, false, PCWSTR(wide.as_ptr()))
            .map(|handle| OwnedHandle::from_raw_handle(handle.0))
    }
}

pub(super) fn create() -> Result<(Mapping, ReadHandle)> {
    let id = Uuid::new_v4();
    let name = wide_nul(&local_name(&id));
    let sid = process_user_sid(None)?;
    let sddl = wide_nul(&format!("D:P(A;;0x0004;;;{sid})"));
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
        Ok((Mapping::map(handle, FILE_MAP_WRITE)?, ReadHandle::local(id)))
    }
}

pub(super) fn open_for_client_session(handle: &ReadHandle, client_session: u32) -> Result<Mapping> {
    let (name, sessions) = match handle.server_session {
        None => (local_name(&handle.id), None),
        Some(server_session) => (
            mapping_name_for_sessions(&handle.id, client_session, server_session),
            Some((client_session, server_session)),
        ),
    };
    let owned = match (open_named(&name), sessions) {
        (Ok(handle), _) => handle,
        (Err(error), Some((client_session, server_session))) => {
            // Include the Win32 error in the outer context so callers that
            // display `{e}` still preserve the HRESULT (e.g. 0x80070002 or
            // 0x80070005), while never including the mapping UUID.
            let message = format!(
                "failed to open frame mapping (client session {client_session}, daemon session {server_session}): {error}"
            );
            return Err(anyhow::Error::new(error).context(message));
        }
        (Err(error), None) => return Err(error.into()),
    };
    Mapping::map(owned, FILE_MAP_READ)
}

pub(super) fn open(handle: &ReadHandle) -> Result<Mapping> {
    match handle.server_session {
        None => open_for_client_session(handle, 0),
        Some(_) => open_for_client_session(handle, current_session_id()?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping_name_selects_local_for_same_session_and_target_namespace_across_sessions() {
        let id = Uuid::nil();
        assert_eq!(
            mapping_name_for_sessions(&id, 1, 1),
            format!("Local\\cua-frames-{id}")
        );
        assert_eq!(
            mapping_name_for_sessions(&id, 0, 0),
            format!("Local\\cua-frames-{id}")
        );
        assert_eq!(
            mapping_name_for_sessions(&id, 0, 1),
            format!("Session\\1\\cua-frames-{id}")
        );
        assert_eq!(
            mapping_name_for_sessions(&id, 0, 13),
            format!("Session\\13\\cua-frames-{id}")
        );
        assert_eq!(
            mapping_name_for_sessions(&id, 2, 5),
            format!("Session\\5\\cua-frames-{id}")
        );
        assert_eq!(
            mapping_name_for_sessions(&id, 1, 0),
            format!("Global\\cua-frames-{id}")
        );

        let wide = wide_nul(&mapping_name_for_sessions(&id, 0, 1));
        assert_eq!(wide.last(), Some(&0));
        assert_eq!(wide.iter().filter(|&&c| c == 0).count(), 1);
    }

    #[test]
    fn reader_can_open_only_read_access_and_last_drop_deletes_the_mapping() {
        let (producer, handle) = create().unwrap();
        let reader = open(&handle).unwrap();
        let name = wide_nul(&local_name(&handle.id));
        // SAFETY: the local name is NUL-terminated for the duration of the call.
        let write = unsafe { OpenFileMappingW(FILE_MAP_WRITE.0, false, PCWSTR(name.as_ptr())) };
        assert!(write.is_err(), "subsequent open requested write access");
        drop(producer);
        assert!(open(&handle).is_ok());
        drop(reader);
        assert!(open(&handle).is_err());
    }

    #[test]
    fn cross_session_namespace_alias_opens_read_only_and_deletes_on_last_drop() {
        let own = current_session_id().unwrap();
        let simulated_other_session = if own == 0 { 1 } else { 0 };
        let (producer, handle) = create().unwrap();
        let cross_name = mapping_name_for_sessions(&handle.id, simulated_other_session, own);
        assert!(
            !cross_name.starts_with("Local\\"),
            "expected cross-session prefix, got {cross_name}"
        );

        let reader = open_for_client_session(
            &ReadHandle::for_session(handle.id, own),
            simulated_other_session,
        )
        .expect("open via cross-session namespace alias");

        let wide = wide_nul(&cross_name);
        // SAFETY: `wide` is NUL-terminated for the duration of the call.
        let write = unsafe { OpenFileMappingW(FILE_MAP_WRITE.0, false, PCWSTR(wide.as_ptr())) };
        assert!(
            write.is_err(),
            "cross-session open must refuse write access"
        );

        drop(producer);
        assert!(open_for_client_session(
            &ReadHandle::for_session(handle.id, own),
            simulated_other_session
        )
        .is_ok());
        drop(reader);
        assert!(open_for_client_session(
            &ReadHandle::for_session(handle.id, own),
            simulated_other_session
        )
        .is_err());
    }

    #[test]
    fn open_reports_session_context_without_leaking_uuid_on_missing_session() {
        // Keep a live mapping in the current session so any accidental Local\
        // fallback would open it and fail this test.
        let (_producer, live) = create().unwrap();
        let own = current_session_id().unwrap();
        let missing_session = own.saturating_add(10_000);
        let error = open(&ReadHandle::for_session(live.id, missing_session))
            .err()
            .expect("missing session must fail instead of falling back to Local");
        // Assert ordinary Display (`{error}`) because CLI and reconnect format
        // errors with `{e}`, not `{e:#}`.
        let text = format!("{error}");
        assert!(
            text.contains(&format!("client session {own}")),
            "missing client session in error: {text}"
        );
        assert!(
            text.contains(&format!("daemon session {missing_session}")),
            "missing daemon session in error: {text}"
        );
        assert!(
            text.contains("0x80070003") || text.contains("0x80070002"),
            "missing Win32 HRESULT in outer Display error: {text}"
        );
        assert!(
            !text.contains(&live.id.to_string()),
            "error leaked frame mapping UUID: {text}"
        );
    }

    #[tokio::test]
    async fn pipe_server_session_id_matches_current_session_for_local_pipe() {
        use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};

        let pipe_name = format!(
            r"\\.\pipe\cua-driver-lanes-session-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        );
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe_name)
            .unwrap();
        let accept = tokio::spawn(async move {
            server.connect().await.unwrap();
            server
        });
        let client = ClientOptions::new().open(&pipe_name).unwrap();
        let _connected_server = accept.await.unwrap();

        assert_eq!(
            pipe_server_session_id(&client).unwrap(),
            current_session_id().unwrap()
        );
    }
}
