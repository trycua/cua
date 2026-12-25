// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Chromium profile discovery. A port file names one route, never authority
//! to connect. Every result also needs the native listener proof for the PID.

use super::setup::PendingSetup;
use super::{
    fetch_json_version_ws_url, loopback_websocket_port, parse_devtools_active_port,
    types::EndpointTransport, BrowserProduct, BrowserRefusal, BrowserRefusalCode::*,
    BrowserSetupDescriptor, EndpointOwnershipMethod, EndpointOwnershipProof,
    ExistingProfileSetupRequest, OwnedEndpoint,
};
use async_trait::async_trait;
use std::{
    io::{self, Read},
    path::Path,
    time::Duration,
};

pub type Discovery = Result<Option<OwnedEndpoint>, BrowserRefusal>;

/// Native listener evidence and the timing of an explicitly approved
/// settings change. Ordinary reads never wait for a setup transition.
#[derive(Clone, Copy)]
pub struct ProfilePolicy {
    pub file_proof: &'static str,
    pub listener_proof: &'static str,
    /// An exact owner snapshot includes the listener PID in the proof and
    /// pins the approved route to the listener's numeric loopback address.
    pub exact_listener_pid: bool,
    pub setup_timeout: Duration,
    pub pre_enabled_listener: bool,
    pub prefer_port_file_for: Duration,
    pub restart_to_apply: bool,
}

#[async_trait]
pub trait NativeProfile: Send + Sync {
    fn policy(&self) -> ProfilePolicy;

    /// Read only an attested directory. A relative launch path may be
    /// ignored only during ordinary, unapproved listener discovery.
    async fn port_file(
        &self,
        pid: i64,
        product: BrowserProduct,
        allow_relative: bool,
    ) -> Result<Option<String>, BrowserRefusal>;
    async fn ports(&self, pid: i64) -> Result<Vec<u16>, BrowserRefusal>;

    async fn owns(
        &self,
        pid: i64,
        port: u16,
        _approved: Option<&str>,
    ) -> Result<bool, BrowserRefusal> {
        Ok(self.ports(pid).await?.contains(&port))
    }

    async fn ports_before_setup(&self, pid: i64) -> Result<Vec<u16>, BrowserRefusal> {
        self.ports(pid).await
    }

    /// A platform with launcher handoffs can require additional identity
    /// checks after each probe.
    async fn profile_listener(&self, pid: i64) -> Discovery {
        probe_listeners(pid, &self.ports(pid).await?, self.policy(), true).await
    }

    async fn open_setup(
        &self,
        request: ExistingProfileSetupRequest,
        descriptor: &'static BrowserSetupDescriptor,
    ) -> Result<PendingSetup, BrowserRefusal>;
}

/// Run on a blocking worker while the native profile directory is still
/// pinned. A corrupt file must never trigger an unbounded read.
pub fn read_port_file(
    path: &Path,
    report: fn(&io::Error) -> BrowserRefusal,
) -> Result<Option<String>, BrowserRefusal> {
    let mut text = String::new();
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(report(&error)),
    };
    const LIMIT: u64 = 4096;
    file.take(LIMIT + 1)
        .read_to_string(&mut text)
        .map_err(|error| report(&error))?;
    if text.len() > LIMIT as usize {
        return Err(invalid_port_file());
    }
    Ok(Some(text))
}

pub fn port_read_error(error: &io::Error) -> BrowserRefusal {
    BrowserRefusal::new(
        BrowserRouteUnavailable,
        format!("could not read the browser's DevToolsActivePort file: {error}"),
    )
}

fn invalid_port_file() -> BrowserRefusal {
    BrowserRefusal::new(
        BrowserEndpointOwnerMismatch,
        "the browser's DevToolsActivePort file did not contain one exact browser endpoint",
    )
}

pub async fn inspect<T: Send + 'static>(
    inspect: impl FnOnce() -> Result<T, BrowserRefusal> + Send + 'static,
) -> Result<T, BrowserRefusal> {
    tokio::task::spawn_blocking(inspect)
        .await
        .map_err(|error| {
            BrowserRefusal::new(
                BrowserRouteUnavailable,
                format!("browser inspection task failed: {error}"),
            )
        })?
}

pub async fn fingerprint(
    pid: i64,
    identity: impl FnOnce() -> Result<(u64, Option<String>), BrowserRefusal> + Send + 'static,
) -> Result<super::ProcessFingerprint, BrowserRefusal> {
    let (started, executable) = inspect(identity).await?;
    Ok(super::ProcessFingerprint {
        pid,
        start_time: Some(started),
        executable,
    })
}

pub fn native_pid(pid: i64) -> Result<u32, BrowserRefusal> {
    u32::try_from(pid).map_err(|_| {
        BrowserRefusal::new(
            BrowserWrongTargetRefused,
            format!("pid {pid} is outside the native process-id range"),
        )
    })
}

impl OwnedEndpoint {
    pub(super) fn listener(pid: i64, port: u16, ws_url: String, detail: impl Into<String>) -> Self {
        Self {
            ws_url,
            http_port: Some(port),
            transport: EndpointTransport::LegacyJsonVersion,
            ownership: EndpointOwnershipProof {
                method: EndpointOwnershipMethod::ListeningSocketPid,
                owner_pid: pid,
                listener_pid: None,
                detail: Some(detail.into()),
            },
        }
    }
}

pub(super) async fn active_port(
    native: &dyn NativeProfile,
    pid: i64,
    product: BrowserProduct,
    allow_relative: bool,
) -> Discovery {
    let Some(text) = native.port_file(pid, product, allow_relative).await? else {
        return Ok(None);
    };
    let (port, path) = parse_devtools_active_port(&text).ok_or_else(invalid_port_file)?;
    if !native.owns(pid, port, None).await? {
        return Ok(None);
    }
    let policy = native.policy();
    Ok(Some(OwnedEndpoint {
        ws_url: format!("ws://127.0.0.1:{port}{path}"),
        http_port: Some(port),
        transport: EndpointTransport::DevToolsActivePort,
        ownership: EndpointOwnershipProof {
            method: EndpointOwnershipMethod::DevtoolsActivePortsFile,
            owner_pid: pid,
            listener_pid: policy.exact_listener_pid.then_some(pid),
            detail: Some(policy.file_proof.to_owned()),
        },
    }))
}

pub async fn first_listener(native: &dyn NativeProfile, pid: i64) -> Discovery {
    probe_listeners(pid, &native.ports(pid).await?, native.policy(), false).await
}

pub async fn discover(
    native: &dyn NativeProfile,
    pid: i64,
    product: BrowserProduct,
    existing_profile: bool,
) -> Discovery {
    if let Some(endpoint) = active_port(native, pid, product, !existing_profile).await? {
        return Ok(Some(endpoint));
    }
    if !existing_profile {
        return first_listener(native, pid).await;
    }
    if product == BrowserProduct::Helium {
        return Ok(None);
    }
    native.profile_listener(pid).await
}

pub(super) async fn reprove(
    native: &dyn NativeProfile,
    pid: i64,
    product: BrowserProduct,
    expected: &str,
) -> Discovery {
    let port = if native.policy().exact_listener_pid {
        literal_loopback_websocket_port(expected)
    } else {
        loopback_websocket_port(expected)
    }
    .ok_or_else(|| {
        BrowserRefusal::new(
            BrowserEndpointOwnerMismatch,
            "the approved existing-profile endpoint is not loopback-only",
        )
    })?;
    if let Some(endpoint) = active_port(native, pid, product, false).await? {
        if endpoint.ws_url != expected {
            return Err(BrowserRefusal::new(
                BrowserEndpointOwnerMismatch,
                "the browser's exact DevTools endpoint changed after approval",
            ));
        }
        return Ok(Some(endpoint));
    }
    if product == BrowserProduct::Helium || !native.owns(pid, port, Some(expected)).await? {
        return Ok(None);
    }
    Ok(Some(OwnedEndpoint::listener(
        pid,
        port,
        expected.to_owned(),
        "PID-owned listener of the exact approved endpoint",
    )))
}

pub(super) async fn browser_websocket_url(port: u16, literal: bool) -> Option<String> {
    let url = fetch_json_version_ws_url(port).await?;
    if literal {
        canonical_discovered_websocket_url(&url, port)
    } else {
        (loopback_websocket_port(&url) == Some(port)).then_some(url)
    }
}

pub(super) async fn probe_listeners(
    pid: i64,
    ports: &[u16],
    policy: ProfilePolicy,
    unique: bool,
) -> Discovery {
    let mut found = None;
    for &port in ports {
        let Some(url) = browser_websocket_url(port, policy.exact_listener_pid).await else {
            continue;
        };
        if found.is_some() {
            return Err(BrowserRefusal::new(
                BrowserBindingAmbiguous,
                "multiple browser-level DevTools endpoints are owned by the approved process",
            ));
        }
        found = Some(OwnedEndpoint::listener(
            pid,
            port,
            url,
            policy.listener_proof,
        ));
        if !unique {
            break;
        }
    }
    Ok(found)
}

fn websocket_port_and_suffix<'a>(url: &'a str, prefix: &str) -> Option<(u16, &'a str)> {
    let remainder = url.strip_prefix(prefix)?;
    let path_start = remainder.find('/')?;
    let port = remainder[..path_start].parse::<u16>().ok()?;
    Some((port, &remainder[path_start..]))
}

pub fn literal_loopback_websocket_port(url: &str) -> Option<u16> {
    ["ws://127.0.0.1:", "ws://[::1]:"]
        .iter()
        .find_map(|prefix| websocket_port_and_suffix(url, prefix).map(|(port, _)| port))
}

fn canonical_discovered_websocket_url(url: &str, expected_port: u16) -> Option<String> {
    ["ws://127.0.0.1:", "ws://[::1]:", "ws://localhost:"]
        .iter()
        .find_map(|prefix| websocket_port_and_suffix(url, prefix))
        .and_then(|(port, suffix)| {
            (port == expected_port).then(|| format!("ws://127.0.0.1:{expected_port}{suffix}"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn discovered_websocket_url_is_canonical_and_keeps_the_attested_port() {
        assert_eq!(
            canonical_discovered_websocket_url("ws://localhost:9222/devtools/browser/id", 9222),
            Some("ws://127.0.0.1:9222/devtools/browser/id".to_owned())
        );
        assert_eq!(
            canonical_discovered_websocket_url("ws://[::1]:9222/devtools/browser/id", 9222),
            Some("ws://127.0.0.1:9222/devtools/browser/id".to_owned())
        );
        assert_eq!(
            canonical_discovered_websocket_url(
                "ws://127.0.0.1:9333/devtools/browser/foreign",
                9222
            ),
            None
        );
        assert_eq!(
            canonical_discovered_websocket_url("wss://127.0.0.1:9222/devtools/browser/id", 9222),
            None
        );
        assert_eq!(
            canonical_discovered_websocket_url(
                "ws://127.0.0.1.evil.test:9222/devtools/browser/id",
                9222
            ),
            None
        );
        assert_eq!(
            canonical_discovered_websocket_url(
                "ws://user@127.0.0.1:9222/devtools/browser/id",
                9222
            ),
            None
        );
    }

    #[test]
    fn endpoint_reproof_requires_a_literal_loopback_url() {
        assert_eq!(
            literal_loopback_websocket_port("ws://127.0.0.1:9222/devtools/browser/id"),
            Some(9222)
        );
        assert_eq!(
            literal_loopback_websocket_port("ws://[::1]:9222/devtools/browser/id"),
            Some(9222)
        );
        assert_eq!(
            literal_loopback_websocket_port("ws://localhost:9222/devtools/browser/id"),
            None
        );
        assert_eq!(literal_loopback_websocket_port("ws://127.0.0.1:9222"), None);
    }

    #[test]
    fn absent_and_oversized_port_files_cannot_name_a_route() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("DevToolsActivePort");
        assert_eq!(read_port_file(&path, port_read_error).unwrap(), None);
        let text = "9222\n/devtools/browser/a\n";
        std::fs::write(&path, text).unwrap();
        assert_eq!(
            read_port_file(&path, port_read_error).unwrap().as_deref(),
            Some(text)
        );
        std::fs::write(&path, format!("{text}{}", " ".repeat(4096))).unwrap();
        assert_eq!(
            read_port_file(&path, port_read_error).unwrap_err().code,
            BrowserEndpointOwnerMismatch
        );
    }

    #[tokio::test]
    async fn a_profile_file_requires_ownership_and_the_same_route_after_approval() {
        struct Profile(Option<u16>);
        #[async_trait]
        impl NativeProfile for Profile {
            fn policy(&self) -> ProfilePolicy {
                ProfilePolicy {
                    file_proof: "fixture",
                    listener_proof: "fixture",
                    exact_listener_pid: true,
                    setup_timeout: Duration::ZERO,
                    pre_enabled_listener: false,
                    prefer_port_file_for: Duration::ZERO,
                    restart_to_apply: false,
                }
            }
            async fn port_file(
                &self,
                _: i64,
                _: BrowserProduct,
                allow_relative: bool,
            ) -> Result<Option<String>, BrowserRefusal> {
                assert!(!allow_relative);
                Ok(Some("9222\n/devtools/browser/a\n".into()))
            }
            async fn ports(&self, _: i64) -> Result<Vec<u16>, BrowserRefusal> {
                Ok(self.0.into_iter().collect())
            }
            async fn profile_listener(&self, _: i64) -> Discovery {
                panic!("Helium requires its port file")
            }
            async fn open_setup(
                &self,
                _: ExistingProfileSetupRequest,
                _: &'static BrowserSetupDescriptor,
            ) -> Result<PendingSetup, BrowserRefusal> {
                unreachable!()
            }
        }
        let product = BrowserProduct::Helium;
        assert!(discover(&Profile(None), 42, product, true)
            .await
            .unwrap()
            .is_none());
        let native = Profile(Some(9222));
        let found = discover(&native, 42, product, true).await.unwrap().unwrap();
        assert_eq!(found.ownership.listener_pid, Some(42));
        assert_eq!(found.ws_url, "ws://127.0.0.1:9222/devtools/browser/a");
        assert!(reprove(&native, 42, product, &found.ws_url)
            .await
            .unwrap()
            .is_some());
        assert!(reprove(&Profile(Some(9223)), 42, product, &found.ws_url)
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            reprove(
                &native,
                42,
                product,
                "ws://127.0.0.1:9222/devtools/browser/b"
            )
            .await
            .unwrap_err()
            .code,
            BrowserEndpointOwnerMismatch
        );
    }
}
