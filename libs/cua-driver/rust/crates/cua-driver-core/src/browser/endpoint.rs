// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Finds the DevTools endpoint a running process already offers.

use super::platform::BrowserPlatform;
use super::types::{BrowserProcess, BrowserProcessRole};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Chromium writes its port and WebSocket path to this file in its profile.
pub const ACTIVE_PORT: &str = "DevToolsActivePort";
const MAX_DISCOVERY_BYTES: usize = 256 * 1024;
const MAX_ACTIVE_PORT_BYTES: u64 = 4096;

/// Read-only inspection result for a browser profile's `DevToolsActivePort` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivePortStatus {
    /// File exists, is readable, and names a loopback browser endpoint on this
    /// port. The WebSocket path token is omitted so diagnostics never leak it.
    Readable(u16),
    /// File exists and is readable, but does not parse as a browser endpoint.
    Invalid,
    /// The file (or its parent profile directory) does not exist.
    NotFound,
    /// The OS denied read access to the file or its parent profile directory.
    PermissionDenied,
    /// Another I/O error occurred while reading the file.
    Error(String),
}

/// The WebSocket path of a Chromium browser endpoint, never a page's.
fn browser_path(path: &str) -> Option<&str> {
    let id = path.strip_prefix("/devtools/browser/")?;
    let named = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    (!id.is_empty() && id.bytes().all(named)).then_some(path)
}

fn parse_active_port(text: &str) -> Option<(u16, &str)> {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let port = lines.next()?.parse().ok().filter(|port| *port != 0)?;
    let path = browser_path(lines.next()?)?;
    lines.next().is_none().then_some((port, path))
}

/// The port and WebSocket URL Chromium wrote to `profile` when it opened its
/// endpoint. The file outlives a browser that crashed.
pub(super) fn active_port(profile: &Path) -> Option<(u16, String)> {
    let text = std::fs::read_to_string(profile.join(ACTIVE_PORT)).ok()?;
    let (port, path) = parse_active_port(&text)?;
    Some((port, format!("ws://127.0.0.1:{port}{path}")))
}

/// Inspect `profile/DevToolsActivePort` without modifying the filesystem or
/// connecting to the endpoint. Opens directly (never gated on `exists()`) so
/// OS-level `PermissionDenied` on the profile folder is preserved.
pub fn probe_active_port(profile: &Path) -> ActivePortStatus {
    use std::io::Read as _;

    let path = profile.join(ACTIVE_PORT);
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    let file = match options.open(&path) {
        Ok(file) => file,
        Err(error) => {
            return match error.kind() {
                std::io::ErrorKind::NotFound => ActivePortStatus::NotFound,
                std::io::ErrorKind::PermissionDenied => ActivePortStatus::PermissionDenied,
                _ => ActivePortStatus::Error(error.to_string()),
            };
        }
    };
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return ActivePortStatus::Invalid;
    }
    let mut text = String::new();
    match file.take(MAX_ACTIVE_PORT_BYTES).read_to_string(&mut text) {
        Ok(_) => match parse_active_port(&text) {
            Some((port, _)) => ActivePortStatus::Readable(port),
            None => ActivePortStatus::Invalid,
        },
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            ActivePortStatus::PermissionDenied
        }
        Err(error) => ActivePortStatus::Error(error.to_string()),
    }
}

fn profile_argument(args: &[String]) -> Option<PathBuf> {
    let position = args
        .iter()
        .position(|arg| arg == "--user-data-dir" || arg.starts_with("--user-data-dir="))?;
    match args[position].split_once('=') {
        Some((_, path)) => Some(path.into()),
        None => args.get(position + 1).map(PathBuf::from),
    }
}

/// The profile directory `process` uses, from `--user-data-dir` if passed or
/// the platform's default profile directory for a standalone consumer browser.
/// Performs no filesystem I/O.
pub fn profile_directory(
    platform: &dyn BrowserPlatform,
    process: &BrowserProcess,
) -> Option<PathBuf> {
    let class = &process.classification;
    profile_argument(&process.args).or_else(|| {
        (class.process_role == BrowserProcessRole::StandaloneConsumer)
            .then(|| platform.default_profile(class.product_kind))?
    })
}

/// Whether `process` offers a browser endpoint.
pub(super) enum Endpoint {
    Open(String),
    Closed,
    /// The operating system keeps the driver out of the profile that would
    /// name an open endpoint.
    Unreadable,
}

/// The endpoint `pid` listens on. Only ports the process itself listens on
/// are considered.
pub(super) async fn discover(
    platform: &dyn BrowserPlatform,
    pid: i64,
    process: &BrowserProcess,
) -> Endpoint {
    let ports = platform.listening_ports(pid).await;
    let profile = profile_directory(platform, process);
    // A browser whose endpoint a person turned on in its settings answers no
    // HTTP discovery, so its profile is the only place that names the URL.
    if let Some((port, url)) = profile.as_deref().and_then(active_port) {
        if ports.contains(&port) {
            return Endpoint::Open(url);
        }
    }
    for port in ports {
        if let Some(url) = browser_ws_url(port).await {
            return Endpoint::Open(url);
        }
    }
    let denied = profile.is_some_and(|profile| {
        std::fs::File::open(profile.join(ACTIVE_PORT))
            .is_err_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied)
    });
    if denied {
        Endpoint::Unreadable
    } else {
        Endpoint::Closed
    }
}

async fn browser_ws_url(port: u16) -> Option<String> {
    let version = get_json(port, "/json/version").await?;
    let url = url::Url::parse(version["webSocketDebuggerUrl"].as_str()?).ok()?;
    let path = browser_path(url.path())?;
    Some(format!("ws://127.0.0.1:{port}{path}"))
}

/// The inspector of a Node process, such as Electron's main process.
pub async fn node_inspector_ws_url(port: u16) -> Option<String> {
    let targets = get_json(port, "/json").await?;
    let node = targets.as_array()?.iter().find(|t| t["type"] == "node")?;
    let url = url::Url::parse(node["webSocketDebuggerUrl"].as_str()?).ok()?;
    Some(format!("ws://127.0.0.1:{port}{}", url.path()))
}

async fn get_json(port: u16, path: &str) -> Option<Value> {
    let exchange = async {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .ok()?;
        let request = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
        stream.write_all(request.as_bytes()).await.ok()?;
        let mut reply = Vec::new();
        // The server may keep the connection open, so the end of the JSON
        // value ends the reply.
        while reply.len() < MAX_DISCOVERY_BYTES && stream.read_buf(&mut reply).await.ok()? > 0 {
            let body = reply.windows(4).position(|part| part == b"\r\n\r\n");
            if let Some(json) = body.and_then(|at| serde_json::from_slice(&reply[at + 4..]).ok()) {
                return Some(json);
            }
        }
        None
    };
    tokio::time::timeout(Duration::from_secs(2), exchange)
        .await
        .ok()?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_active_port_file_must_name_one_browser_endpoint() {
        assert_eq!(
            parse_active_port("9222\n/devtools/browser/abc-1_2\n"),
            Some((9222, "/devtools/browser/abc-1_2"))
        );
        for refused in [
            "9222\n",
            "0\n/devtools/browser/id\n",
            "port\n/devtools/browser/id\n",
            "9222\n/devtools/browser/\n",
            "9222\n/devtools/page/id\n",
            "9222\n/devtools/browser/../page\n",
            "9222\n/devtools/browser/id\nextra\n",
        ] {
            assert_eq!(parse_active_port(refused), None, "{refused:?}");
        }
    }

    #[test]
    fn a_profile_is_only_named_by_its_own_switch() {
        let profile = |args: &[&str]| {
            profile_argument(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>())
        };
        assert_eq!(
            profile(&["chrome", "--user-data-dir=/p q"]),
            Some("/p q".into())
        );
        assert_eq!(
            profile(&["chrome", "--user-data-dir", "/p"]),
            Some("/p".into())
        );
        assert_eq!(
            profile(&["chrome", "https://example.test/?--user-data-dir=/p"]),
            None
        );
    }

    async fn serve(body: &'static str) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = stream.read(&mut [0; 1024]).await.unwrap();
            let (head, tail) = body.split_at(body.len() / 2);
            stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
            stream.write_all(head.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            stream.write_all(tail.as_bytes()).await.unwrap();
            // Keep the connection open, as an HTTP/1.1 server may.
            std::future::pending::<()>().await;
        });
        port
    }

    #[tokio::test]
    async fn discovery_ends_with_the_json_value_and_keeps_the_probed_port() {
        let port = serve(
            r#"[{"type":"page","webSocketDebuggerUrl":"ws://127.0.0.1:1/devtools/page/p"},
               {"type":"node","webSocketDebuggerUrl":"ws://192.0.2.1:9/abc"}]"#,
        )
        .await;
        assert_eq!(
            node_inspector_ws_url(port).await,
            Some(format!("ws://127.0.0.1:{port}/abc"))
        );
        let port = serve(
            r#"{"Browser":"Chrome/158", "webSocketDebuggerUrl":"ws://localhost:1/devtools/browser/b"}"#,
        )
        .await;
        assert_eq!(
            browser_ws_url(port).await,
            Some(format!("ws://127.0.0.1:{port}/devtools/browser/b"))
        );
    }

    #[test]
    fn probe_active_port_distinguishes_absent_readable_invalid_and_denied() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(probe_active_port(dir.path()), ActivePortStatus::NotFound);

        let file = dir.path().join(ACTIVE_PORT);
        std::fs::write(&file, "9222\n/devtools/browser/secret-token-123\n").unwrap();
        let status = probe_active_port(dir.path());
        assert_eq!(status, ActivePortStatus::Readable(9222));
        assert!(!format!("{status:?}").contains("secret-token-123"));

        std::fs::write(&file, "not-a-port\n/devtools/browser/x\n").unwrap();
        assert_eq!(probe_active_port(dir.path()), ActivePortStatus::Invalid);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
            if std::fs::read(&file).is_err() {
                assert_eq!(
                    probe_active_port(dir.path()),
                    ActivePortStatus::PermissionDenied
                );
            }
            let _ = std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600));
        }
    }
}
