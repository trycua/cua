//! Who may use, and who serves, the built-in Linux runtime's engine pipe on
//! Windows (`\\.\pipe\cua-engine-<tag>`).
//!
//! A pipe name belongs to whoever creates it first, and the engine's is easy to
//! work out: on a PC with several accounts another user's program can hold it
//! before Cua does, read what is sent to it (registry credentials, a Space's
//! environment) and answer as the engine. So neither end trusts the name
//! (the Keyvault's pipe, `cua_keyvault::winpipe`, follows the same rules):
//!
//! * **The server** creates the pipe owned by this account, with an access list
//!   of this account only, refuses remote clients, and takes the first instance
//!   only when nobody holds the name ([`create_server`]). A name that is held is
//!   fine only when this account holds it ([`claim`]).
//! * **The client** checks every connection before it sends a byte
//!   ([`open_verified`]): the pipe object's owner and the account of the
//!   process serving it must both be this account. The owner is the proof that
//!   cannot go stale (a process id can be reused; only an administrator can
//!   give an object to somebody else). It connects at the identification level,
//!   so a server that is not Cua cannot act as the user.
//!
//! The decisions are plain functions, tested on every OS; the calls into Windows
//! are in [`sys`].

use std::io;

/// `ERROR_FILE_NOT_FOUND`: nobody serves the pipe.
const NOT_FOUND: i32 = 2;
/// `ERROR_ACCESS_DENIED`: for the first instance, somebody holds the name.
const ACCESS_DENIED: i32 = 5;
/// `ERROR_PIPE_BUSY`: every instance is serving someone this instant.
const PIPE_BUSY: i32 = 231;

/// How often [`claim`] looks at a name whose holder is busy or just left.
const CLAIM_TRIES: u32 = 30;

/// The Windows name of the engine pipe an endpoint (`npipe:////./pipe/...`)
/// means, when it is one of Cua's. `None` for every other endpoint: Docker
/// Desktop's and Podman's pipes are served by accounts of their own.
#[cfg(any(feature = "container", test))]
pub(crate) fn engine_pipe(uri: &str) -> Option<String> {
    let name = uri
        .strip_prefix("npipe://")
        .unwrap_or(uri)
        .replace('/', "\\");
    // Pipe names have no case.
    (name.starts_with(r"\\") && name.to_ascii_lowercase().contains(r"\pipe\cua-engine-"))
        .then_some(name)
}

/// The pipe's security: owned by `sid`, everything for `sid`, nothing for
/// anyone else, nothing inherited.
fn owner_only_sddl(sid: &str) -> String {
    format!("O:{sid}D:P(A;;GA;;;{sid})")
}

/// What Windows says about the server of a pipe: account identifiers
/// (`S-1-5-21-...`), or why one could not be read.
struct Server {
    /// The owner of the pipe object.
    owner: io::Result<String>,
    /// The account of the process serving it.
    process: io::Result<String>,
}

fn refused(name: &str, why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "security: the pipe {name} {why}, so nothing was sent to it. Another program or \
             user on this PC may be posing as Cua's Linux runtime: close it (or sign that user \
             out) and try again"
        ),
    )
}

/// Refuses the server of the pipe `name` unless it is certainly the account
/// `ours`. Not knowing is a refusal.
fn check_server(name: &str, ours: &str, server: Server) -> io::Result<()> {
    for (what, sid) in [
        ("owner", server.owner),
        ("server process's account", server.process),
    ] {
        match sid {
            Ok(sid) if !sid.is_empty() && sid == ours => {}
            Ok(sid) => {
                return Err(refused(
                    name,
                    &format!("belongs to another account (its {what} is {sid:?}, not {ours})"),
                ));
            }
            Err(e) => return Err(refused(name, &format!("has an unknown {what} ({e})"))),
        }
    }
    Ok(())
}

/// An error from opening the pipe `name`: a pipe this account may not open is
/// not this account's.
fn open_error(name: &str, e: io::Error) -> io::Error {
    if e.raw_os_error() == Some(ACCESS_DENIED) {
        refused(name, "does not let this account in")
    } else {
        e
    }
}

/// Takes the pipe's name with `create` (its first instance). When it is taken,
/// `verify` connects to the holder and checks it: `Ok(None)` when this account
/// already serves it, an error when somebody else does or when it cannot be
/// told. `pause` runs between looks at a holder that is busy or gone.
fn claim<S>(
    name: &str,
    mut create: impl FnMut() -> io::Result<S>,
    mut verify: impl FnMut() -> io::Result<()>,
    mut pause: impl FnMut(),
) -> io::Result<Option<S>> {
    for _ in 0..CLAIM_TRIES {
        match create() {
            Ok(server) => return Ok(Some(server)),
            Err(e) if matches!(e.raw_os_error(), Some(ACCESS_DENIED | PIPE_BUSY)) => {}
            Err(e) => return Err(e),
        }
        match verify() {
            Ok(()) => return Ok(None),
            Err(e) if matches!(e.raw_os_error(), Some(NOT_FOUND | PIPE_BUSY)) => pause(),
            Err(e) => return Err(e),
        }
    }
    Err(refused(
        name,
        "is held by a server that could not be checked",
    ))
}

#[cfg(all(windows, feature = "container"))]
pub(crate) use sys::open_verified;
#[cfg(windows)]
pub(crate) use sys::{claim_server, create_server, exists};

#[cfg(windows)]
mod sys {
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::time::Duration;

    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, PipeMode, ServerOptions,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_SEM_TIMEOUT, ERROR_SUCCESS, HANDLE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        GetSecurityInfo, SDDL_REVISION_1, SE_KERNEL_OBJECT,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
        SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
    use windows_sys::Win32::System::Pipes::{GetNamedPipeServerProcessId, WaitNamedPipeW};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    use super::{Server, check_server, claim, open_error, owner_only_sddl};

    /// A handle that closes itself.
    struct Owned(HANDLE);

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: opened by this module, never null, closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// Memory the system allocated for us with `LocalAlloc`.
    struct Local(*mut c_void);

    impl Drop for Local {
        fn drop(&mut self) {
            // SAFETY: allocated by the call that filled it, freed once (null is fine).
            unsafe { LocalFree(self.0) };
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    /// `sid` as `S-1-5-21-...`.
    ///
    /// # Safety
    /// `sid` must point to a valid security identifier.
    unsafe fn sid_text(sid: PSID) -> io::Result<String> {
        let mut text: *mut u16 = std::ptr::null_mut();
        // SAFETY: `sid` is valid (the caller's promise); `text` receives a string.
        if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let _free = Local(text.cast());
        // SAFETY: `text` is a NUL-terminated UTF-16 string that `_free` keeps.
        unsafe {
            let mut len = 0;
            while *text.add(len) != 0 {
                len += 1;
            }
            Ok(String::from_utf16_lossy(std::slice::from_raw_parts(
                text, len,
            )))
        }
    }

    /// The account `process` (a handle with query rights) runs as.
    fn process_sid(process: HANDLE) -> io::Result<String> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: `process` is a process handle; `token` receives one we own.
        if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = Owned(token);
        let mut len = 0u32;
        // SAFETY: this call only asks how much room the answer needs.
        unsafe { GetTokenInformation(token.0, TokenUser, std::ptr::null_mut(), 0, &mut len) };
        if (len as usize) < std::mem::size_of::<TOKEN_USER>() {
            return Err(io::Error::last_os_error());
        }
        // u64s: aligned for TOKEN_USER.
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        // SAFETY: `buf` holds at least `len` bytes.
        if unsafe {
            GetTokenInformation(token.0, TokenUser, buf.as_mut_ptr().cast(), len, &mut len)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the call filled `buf` with a TOKEN_USER whose SID is in `buf`.
        unsafe { sid_text((*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid) }
    }

    /// This process's account.
    fn current_user_sid() -> io::Result<String> {
        // SAFETY: the pseudo handle of this process needs no closing.
        process_sid(unsafe { GetCurrentProcess() })
    }

    /// The owner of the pipe object `pipe` is connected to.
    fn pipe_owner(pipe: HANDLE) -> io::Result<String> {
        let mut owner: PSID = std::ptr::null_mut();
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `pipe` is a live handle opened for reading (which includes
        // READ_CONTROL); `owner` points into `descriptor`, which we free.
        let code = unsafe {
            GetSecurityInfo(
                pipe,
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut descriptor,
            )
        };
        if code != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(code as i32));
        }
        let _free = Local(descriptor);
        if owner.is_null() {
            return Err(io::Error::other("it has no owner"));
        }
        // SAFETY: a non-null owner of a successful call, alive while `_free` is.
        unsafe { sid_text(owner) }
    }

    /// The account of the process that serves `pipe`.
    fn server_process_sid(pipe: HANDLE) -> io::Result<String> {
        let mut pid = 0u32;
        // SAFETY: `pipe` is a live pipe handle; `pid` receives the id.
        if unsafe { GetNamedPipeServerProcessId(pipe, &mut pid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: plain call; the handle is closed by `Owned`.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        process_sid(Owned(process).0)
    }

    /// Opens the pipe `name` once, and returns the connection only when this
    /// account serves it. Nothing is sent before that.
    fn try_open_verified(name: &str) -> io::Result<NamedPipeClient> {
        let client = ClientOptions::new()
            // The server may ask who this is, never act as them.
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(name)
            .map_err(|e| open_error(name, e))?;
        let pipe = client.as_raw_handle() as HANDLE;
        let server = Server {
            owner: pipe_owner(pipe),
            process: server_process_sid(pipe),
        };
        check_server(name, &current_user_sid()?, server)?;
        Ok(client)
    }

    /// A connection to the pipe `name`, served by this account; every other
    /// server is refused. Waits up to `patience` while every instance is busy.
    #[cfg(any(feature = "container", test))]
    pub(crate) async fn open_verified(
        name: &str,
        patience: Duration,
    ) -> io::Result<NamedPipeClient> {
        let end = tokio::time::Instant::now() + patience;
        loop {
            match try_open_verified(name) {
                Err(e)
                    if e.raw_os_error() == Some(super::PIPE_BUSY)
                        && tokio::time::Instant::now() < end =>
                {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                r => return r,
            }
        }
    }

    /// An instance of the pipe `name` for this account only. The first one is
    /// created only when nobody holds the name.
    pub(crate) fn create_server(name: &str, first: bool) -> io::Result<NamedPipeServer> {
        let sddl = wide(&owner_only_sddl(&current_user_sid()?));
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `sddl` ends with a NUL; `descriptor` receives an allocation we free.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let descriptor = Local(descriptor);
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: 0,
        };
        // SAFETY: `attributes` and its descriptor live through the call, which copies them.
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .pipe_mode(PipeMode::Byte)
                .create_with_security_attributes_raw(
                    name,
                    (&mut attributes as *mut SECURITY_ATTRIBUTES).cast::<c_void>(),
                )
        }
    }

    /// The first instance of the pipe `name`; `None` when another process of
    /// this account serves it already; an error when anyone else holds it.
    pub(crate) fn claim_server(name: &str) -> io::Result<Option<NamedPipeServer>> {
        claim(
            name,
            || create_server(name, true),
            || try_open_verified(name).map(drop),
            // Only when the holder is busy or leaving this very moment.
            || std::thread::sleep(Duration::from_millis(10)),
        )
    }

    /// Whether anyone serves the pipe `name`. It does not connect, so it tells
    /// the server nothing and says nothing about who that is.
    pub(crate) fn exists(name: &str) -> bool {
        let name = wide(name);
        // SAFETY: `name` ends with a NUL. 1 ms: the shortest wait (0 is the default one).
        if unsafe { WaitNamedPipeW(name.as_ptr(), 1) } != 0 {
            return true;
        }
        // It is there and busy.
        io::Error::last_os_error().raw_os_error() == Some(ERROR_SEM_TIMEOUT as i32)
    }

    #[cfg(test)]
    mod tests {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        use super::*;

        fn test_pipe(what: &str) -> String {
            format!(r"\\.\pipe\cua-engine-test-{what}-{}", std::process::id())
        }

        #[tokio::test]
        async fn our_server_is_ours_and_is_verified_before_a_byte_is_sent() {
            let name = test_pipe("ours");
            assert!(!exists(&name));
            let mut server = claim_server(&name).unwrap().expect("nobody holds it");
            assert!(exists(&name));
            let mut client = open_verified(&name, Duration::from_secs(1)).await.unwrap();
            server.connect().await.unwrap();
            let pipe = client.as_raw_handle() as HANDLE;
            assert_eq!(pipe_owner(pipe).unwrap(), current_user_sid().unwrap());
            client.write_all(b"ping").await.unwrap();
            let mut got = [0; 4];
            server.read_exact(&mut got).await.unwrap();
            assert_eq!(&got, b"ping");
        }

        #[tokio::test]
        async fn a_second_server_of_this_account_leaves_the_first_alone() {
            let name = test_pipe("second");
            let _first = claim_server(&name).unwrap().expect("nobody holds it");
            assert!(create_server(&name, true).is_err());
            assert!(claim_server(&name).unwrap().is_none());
            // More instances of the same server are fine.
            let _more = create_server(&name, false).unwrap();
        }

        #[tokio::test]
        async fn a_pipe_nobody_serves_is_not_found() {
            let e = open_verified(&test_pipe("nobody"), Duration::ZERO)
                .await
                .unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PIPE: &str = r"\\.\pipe\cua-engine-00000000";
    const ADA: &str = "S-1-5-21-1-2-3-1001";
    const BOB: &str = "S-1-5-21-1-2-3-1002";
    const ADMINISTRATORS: &str = "S-1-5-32-544";

    fn os(code: i32) -> io::Error {
        io::Error::from_raw_os_error(code)
    }

    fn check(owner: io::Result<&str>, process: io::Result<&str>) -> io::Result<()> {
        let server = Server {
            owner: owner.map(str::to_string),
            process: process.map(str::to_string),
        };
        check_server(PIPE, ADA, server)
    }

    #[test]
    fn only_cua_s_engine_pipes_are_cua_s() {
        for uri in [
            "npipe:////./pipe/cua-engine-00000000",
            "//./pipe/cua-engine-00000000",
            r"npipe://\\.\pipe\cua-engine-00000000",
        ] {
            assert_eq!(engine_pipe(uri).as_deref(), Some(PIPE), "{uri}");
        }
        // Windows ignores case, so the check must not be escaped with it.
        assert!(engine_pipe("npipe:////./PIPE/CUA-Engine-00000000").is_some());
        assert!(engine_pipe(&crate::managed::wsl::endpoint()).is_some());
        for uri in [
            "npipe:////./pipe/docker_engine",
            "npipe:////./pipe/dockerDesktopLinuxEngine",
            "unix:///run/pipe/cua-engine-1/docker.sock",
            "/run/pipe/cua-engine-1/docker.sock",
            "tcp://127.0.0.1:2375",
        ] {
            assert_eq!(engine_pipe(uri), None, "{uri}");
        }
    }

    #[test]
    fn the_pipe_is_owned_by_and_open_to_one_account() {
        let sddl = owner_only_sddl(ADA);
        assert_eq!(sddl, format!("O:{ADA}D:P(A;;GA;;;{ADA})"));
        assert_eq!(sddl.matches("(A;").count(), 1, "one entry");
        for everyone in ["WD", "AU", "BU", "AN", "BA"] {
            assert!(!sddl.contains(&format!(";;;{everyone})")), "{sddl}");
        }
    }

    #[test]
    fn a_server_is_trusted_only_when_owner_and_process_are_this_account() {
        assert!(check(Ok(ADA), Ok(ADA)).is_ok());
        for (owner, process) in [
            (BOB, BOB),
            // A reused process id does not vouch for another account's pipe.
            (BOB, ADA),
            (ADA, BOB),
            (ADMINISTRATORS, ADA),
            ("", ADA),
            (ADA, ""),
        ] {
            let e = check(Ok(owner), Ok(process)).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
            let text = e.to_string();
            assert!(text.contains("security") && text.contains(PIPE), "{text}");
            assert!(text.contains("belongs to another account"), "{text}");
        }
    }

    #[test]
    fn a_server_that_cannot_be_identified_is_refused() {
        for e in [
            check(Err(os(ACCESS_DENIED)), Ok(ADA)),
            check(Ok(ADA), Err(os(ACCESS_DENIED))),
        ] {
            let e = e.unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
            assert!(e.to_string().contains("unknown"), "{e}");
            // Never mistaken for "busy" or "gone", which are tried again.
            assert_eq!(e.raw_os_error(), None);
        }
    }

    #[test]
    fn a_pipe_that_shuts_this_account_out_is_refused_and_others_errors_pass() {
        let e = open_error(PIPE, os(ACCESS_DENIED));
        assert!(e.to_string().contains("security"), "{e}");
        assert_eq!(e.raw_os_error(), None);
        for code in [NOT_FOUND, PIPE_BUSY] {
            assert_eq!(open_error(PIPE, os(code)).raw_os_error(), Some(code));
        }
    }

    #[test]
    fn a_free_name_is_taken_without_a_look_at_anyone() {
        let got = claim(PIPE, || Ok(7), || panic!("no holder"), || {}).unwrap();
        assert_eq!(got, Some(7));
    }

    #[test]
    fn a_name_this_account_holds_is_left_to_it() {
        for code in [ACCESS_DENIED, PIPE_BUSY] {
            let got = claim::<()>(PIPE, || Err(os(code)), || Ok(()), || {}).unwrap();
            assert_eq!(got, None);
        }
    }

    /// The bug: "access denied" was taken for "another Cua serves it".
    #[test]
    fn a_name_somebody_else_holds_is_an_error() {
        let foreign = || check(Ok(BOB), Ok(BOB));
        let e = claim::<()>(PIPE, || Err(os(ACCESS_DENIED)), foreign, || {}).unwrap_err();
        assert!(e.to_string().contains("belongs to another account"), "{e}");
    }

    #[test]
    fn a_holder_that_just_left_is_replaced() {
        let mut tries = 0;
        let got = claim(
            PIPE,
            || {
                tries += 1;
                if tries < 3 {
                    Err(os(ACCESS_DENIED))
                } else {
                    Ok(tries)
                }
            },
            || Err(os(NOT_FOUND)),
            || {},
        );
        assert_eq!(got.unwrap(), Some(3));
    }

    #[test]
    fn a_holder_that_stays_busy_is_not_trusted() {
        let mut pauses = 0;
        let e = claim::<()>(
            PIPE,
            || Err(os(ACCESS_DENIED)),
            || Err(os(PIPE_BUSY)),
            || pauses += 1,
        )
        .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(pauses, CLAIM_TRIES);
    }

    #[test]
    fn any_other_failure_to_create_the_pipe_is_reported_as_it_is() {
        let e = claim::<()>(PIPE, || Err(os(8)), || panic!("no holder"), || {}).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(8));
    }
}
