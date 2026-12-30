// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Named-pipe endpoint, private to the daemon's Windows account.

use std::ffi::c_void;
use std::fs::File;
use std::os::windows::io::AsRawHandle as _;
use std::time::Duration;

use cua_driver_core::ipc::lanes;
use tokio::io::ReadHalf;
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

use super::Client;

/// Pause between attempts to replace a named-pipe instance that failed.
const PIPE_INSTANCE_RETRY_DELAY: Duration = Duration::from_millis(500);

/// Consecutive instance failures (about one minute of retries) after which
/// the daemon gives up and exits.
const PIPE_INSTANCE_FAILURE_LIMIT: u32 = 120;

pub type Reader = ReadHalf<NamedPipeServer>;

pub struct Listener {
    socket_path: String,
    endpoint: String,
    /// Reused by every instance. Its descriptor is never freed; the daemon
    /// process exit reclaims it.
    security: SecurityAttributesRaw,
    /// The instance that reserved the name, until a client takes it.
    first: Option<NamedPipeServer>,
    failures: u32,
}

impl Listener {
    /// Reserve the pipe name with its first instance. A standalone launch
    /// checks for a daemon before it builds its runtime, and a lockless
    /// embedded daemon can take the name in between; only the first-instance
    /// flag catches that.
    pub fn bind(socket_path: &str, _socket_lock: Option<&File>) -> anyhow::Result<Self> {
        // Both service and embedded mode fail closed if the ACL cannot be
        // created; an Everyone ACL would expose the desktop-action endpoint to
        // unrelated local principals.
        let security = unsafe { build_pipe_security_attrs() }.ok_or_else(|| {
            anyhow::anyhow!("failed to build current-user security descriptor for named pipe")
        })?;
        let mut listener = Self {
            socket_path: socket_path.to_owned(),
            endpoint: cua_driver_core::paths::normalize_socket_path(socket_path),
            security,
            first: None,
            failures: 0,
        };
        listener.first = Some(listener.create_instance(true).map_err(|error| {
            if error.kind() == std::io::ErrorKind::PermissionDenied {
                anyhow::anyhow!(
                    "named pipe {socket_path} is already held by another process; run `cua-driver stop` first ({error})"
                )
            } else {
                anyhow::anyhow!("create named pipe {socket_path}: {error}")
            }
        })?);
        Ok(listener)
    }

    fn create_instance(&self, first: bool) -> std::io::Result<NamedPipeServer> {
        let security = std::ptr::from_ref(&self.security) as *mut c_void;
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .create_with_security_attributes_raw(&self.endpoint, security)
        }
    }

    /// Pipe names are case-insensitive.
    pub fn is_default_endpoint(&self) -> bool {
        self.socket_path
            .eq_ignore_ascii_case(&crate::serve::default_socket_path())
    }

    /// Wait for the next client this daemon may serve.
    ///
    /// A failure to create or connect a later pipe instance must not end the
    /// daemon: connections already being served keep their instances, and the
    /// next instance usually succeeds. A daemon that cannot recover fails
    /// after [`PIPE_INSTANCE_FAILURE_LIMIT`] consecutive failures so its
    /// supervisor can restart it instead of leaving a live PID behind an
    /// unreachable pipe.
    pub async fn accept(&mut self) -> anyhow::Result<Client> {
        loop {
            let socket_path = &self.socket_path;
            let failures = self.failures;
            if failures >= PIPE_INSTANCE_FAILURE_LIMIT {
                anyhow::bail!(
                    "named pipe {socket_path}: {failures} consecutive pipe instance failures"
                );
            }
            if failures > 0 {
                tokio::time::sleep(PIPE_INSTANCE_RETRY_DELAY).await;
            }
            let failures = failures + 1;
            let instance = match self.first.take() {
                Some(instance) => Ok(instance),
                None => self.create_instance(false),
            };
            let pipe = match instance {
                Ok(pipe) => pipe,
                Err(error) => {
                    eprintln!(
                        "Cua Driver: create named pipe {socket_path} failed ({failures} consecutive): {error}; retrying"
                    );
                    self.failures = failures;
                    continue;
                }
            };
            if let Err(error) = pipe.connect().await {
                eprintln!(
                    "Cua Driver: named pipe connect on {socket_path} failed ({failures} consecutive): {error}; recreating the instance"
                );
                self.failures = failures;
                continue;
            }
            self.failures = 0;

            let client_pid = unsafe { named_pipe_client_process_id(pipe.as_raw_handle().cast()) };
            let expected_sid = lanes::process_user_sid(None).ok();
            let client_sid = client_pid.and_then(|pid| lanes::process_user_sid(Some(pid)).ok());
            if !named_pipe_sid_is_authorized(expected_sid.as_deref(), client_sid.as_deref()) {
                tracing::warn!("service named-pipe connection rejected before request parsing");
                let _ = pipe.disconnect();
                continue;
            }
            let host_pid = std::env::var("CUA_DRIVER_EMBEDDED_HOST_PID")
                .ok()
                .and_then(|value| value.parse().ok());
            let is_embedded_host = cua_driver_core::embedded_mode()
                && named_pipe_host_pid_is_authorized(host_pid, client_pid);
            let (reader, writer) = tokio::io::split(pipe);
            return Ok(Client {
                reader,
                writer,
                is_embedded_host,
            });
        }
    }
}

#[repr(C)]
struct SecurityAttributesRaw {
    n_length: u32,
    lp_security_descriptor: *mut c_void,
    b_inherit_handle: i32,
}

/// Build the named-pipe ACL for one daemon mode.
///
/// Both service and embedded modes are private to the current user while
/// retaining the low mandatory label needed when host and runtime integrity
/// levels differ. Every accepted instance is additionally checked against the
/// connected client's process token before request parsing.
unsafe fn build_pipe_security_attrs() -> Option<SecurityAttributesRaw> {
    let sid = lanes::process_user_sid(None).ok()?;
    security_attrs_from_sddl(&format!("D:P(A;;GA;;;{sid})S:(ML;;NW;;;LW)"))
}

unsafe fn security_attrs_from_sddl(sddl: &str) -> Option<SecurityAttributesRaw> {
    #[link(name = "advapi32")]
    extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            string_security_descriptor: *const u16,
            string_sd_revision: u32,
            security_descriptor: *mut *mut c_void,
            security_descriptor_size: *mut u32,
        ) -> i32;
    }
    let sddl: Vec<u16> = format!("{sddl}\0").encode_utf16().collect();
    let mut sd_ptr: *mut c_void = std::ptr::null_mut();
    let mut sd_size: u32 = 0;
    let ok = ConvertStringSecurityDescriptorToSecurityDescriptorW(
        sddl.as_ptr(),
        1, // SDDL_REVISION_1
        &mut sd_ptr,
        &mut sd_size,
    );
    if ok == 0 || sd_ptr.is_null() {
        return None;
    }
    Some(SecurityAttributesRaw {
        n_length: std::mem::size_of::<SecurityAttributesRaw>() as u32,
        lp_security_descriptor: sd_ptr,
        b_inherit_handle: 0,
    })
}

unsafe fn named_pipe_client_process_id(pipe: *mut c_void) -> Option<u32> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetNamedPipeClientProcessId(pipe: *mut c_void, client_process_id: *mut u32) -> i32;
    }
    let mut client_process_id = 0_u32;
    (GetNamedPipeClientProcessId(pipe, &mut client_process_id) != 0 && client_process_id != 0)
        .then_some(client_process_id)
}

fn named_pipe_sid_is_authorized(expected: Option<&str>, actual: Option<&str>) -> bool {
    matches!((expected, actual), (Some(expected), Some(actual)) if expected.eq_ignore_ascii_case(actual))
}

fn named_pipe_host_pid_is_authorized(expected: Option<u32>, actual: Option<u32>) -> bool {
    matches!((expected, actual), (Some(expected), Some(actual)) if expected == actual)
}

#[cfg(test)]
mod named_pipe_authentication_tests {
    use super::{named_pipe_host_pid_is_authorized, named_pipe_sid_is_authorized};

    #[test]
    fn missing_or_foreign_sid_is_rejected_before_request_parsing() {
        assert!(!named_pipe_sid_is_authorized(None, Some("S-1-5-21-1")));
        assert!(!named_pipe_sid_is_authorized(Some("S-1-5-21-1"), None));
        assert!(!named_pipe_sid_is_authorized(
            Some("S-1-5-21-1"),
            Some("S-1-5-21-2")
        ));
        assert!(named_pipe_sid_is_authorized(
            Some("S-1-5-21-1"),
            Some("s-1-5-21-1")
        ));
    }

    #[test]
    fn missing_or_foreign_host_pid_cannot_bind_trusted_authority() {
        assert!(!named_pipe_host_pid_is_authorized(None, Some(42)));
        assert!(!named_pipe_host_pid_is_authorized(Some(42), None));
        assert!(!named_pipe_host_pid_is_authorized(None, None));
        assert!(!named_pipe_host_pid_is_authorized(Some(42), Some(43)));
        assert!(named_pipe_host_pid_is_authorized(Some(42), Some(42)));
    }
}
