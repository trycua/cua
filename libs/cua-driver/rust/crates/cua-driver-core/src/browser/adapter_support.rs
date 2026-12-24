// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Endpoint discovery and process classification shared by the browser adapters.

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{BrowserRefusal, BrowserRefusalCode};
use std::path::PathBuf;

pub fn has_process_type<T: AsRef<[u8]>>(args: &[T]) -> bool {
    args.iter().any(|arg| {
        arg.as_ref()
            .strip_prefix(b"--type=")
            .is_some_and(|kind| !kind.is_empty())
    })
}

/// Keep argument boundaries. An embedded switch in a URL or file name
/// cannot nominate a profile. Unix paths need not be valid UTF-8.
pub fn user_data_dir_arguments<T: AsRef<[u8]>>(args: &[T]) -> Vec<PathBuf> {
    args.iter()
        .enumerate()
        .filter_map(|(i, arg)| {
            let arg = arg.as_ref();
            let bytes = if arg == b"--user-data-dir" {
                args.get(i + 1)?.as_ref()
            } else {
                arg.strip_prefix(b"--user-data-dir=")?
            };
            if bytes.is_empty() {
                return None;
            }
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStrExt;
                Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
            }
            #[cfg(not(unix))]
            {
                Some(PathBuf::from(std::str::from_utf8(bytes).ok()?))
            }
        })
        .collect()
}

pub fn unique_profile(mut candidates: Vec<PathBuf>) -> Result<Option<PathBuf>, BrowserRefusal> {
    candidates.dedup();
    if candidates.len() > 1 {
        return Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserBindingAmbiguous,
            "browser process has multiple distinct --user-data-dir arguments",
        ));
    }
    Ok(candidates.pop())
}

pub fn absolute_profile<T: AsRef<[u8]>>(
    args: &[T],
    default: Option<PathBuf>,
    allow_relative_fallback: bool,
) -> Result<Option<PathBuf>, BrowserRefusal> {
    match unique_profile(user_data_dir_arguments(args))? {
        None => Ok(default),
        Some(path) if path.is_absolute() => Ok(Some(path)),
        Some(_) if allow_relative_fallback => Ok(None),
        Some(_) => Err(BrowserRefusal::new(
            BrowserRefusalCode::BrowserRouteUnavailable,
            "the browser uses a relative --user-data-dir that cannot be attested without its launch working directory",
        ))
    }
}

/// Parse Chromium's `DevToolsActivePort` file.
///
/// The file must hold exactly two non-empty lines: the listener port and one
/// `/devtools/browser/<id>` path whose id is ASCII alphanumeric, `-`, or `_`.
/// Anything else, including page paths and trailing lines, is refused so the
/// caller never attaches to an endpoint the file does not name exactly.
pub fn parse_devtools_active_port(text: &str) -> Option<(u16, &str)> {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let port = lines
        .next()?
        .parse::<u16>()
        .ok()
        .filter(|&port| port != 0)?;
    let path = lines.next()?;
    if lines.next().is_some() {
        return None;
    }
    let instance = path.strip_prefix("/devtools/browser/")?;
    (!instance.is_empty()
        && instance
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'))
    .then_some((port, path))
}

/// Return the port of a loopback DevTools websocket URL.
///
/// Accepts `127.0.0.1`, `localhost`, and `[::1]` hosts only, so a
/// discovered URL that points anywhere else can never match the attested
/// listener port.
pub fn loopback_websocket_port(url: &str) -> Option<u16> {
    ["ws://127.0.0.1:", "ws://localhost:", "ws://[::1]:"]
        .iter()
        .find_map(|prefix| {
            url.strip_prefix(prefix)?
                .split('/')
                .next()?
                .parse::<u16>()
                .ok()
        })
}

/// Read `webSocketDebuggerUrl` from `GET /json/version` on `127.0.0.1:<port>`.
///
/// Uses a raw HTTP/1.1 request under a 2 second timeout and refuses responses
/// over 256 KiB. Returns `None` on any failure. The URL is returned exactly as
/// the browser reported it: callers must re-prove it against the attested
/// listener port (and canonicalize it if they need to) before trusting it.
pub async fn fetch_json_version_ws_url(port: u16) -> Option<String> {
    let value = fetch_discovery_json(port, "/json/version").await?;
    Some(value.get("webSocketDebuggerUrl")?.as_str()?.to_owned())
}

/// Electron's native drag and hover use its main process, never a page target.
pub async fn node_inspector_ws_url(port: u16) -> Option<String> {
    let targets = fetch_discovery_json(port, "/json").await?;
    let target = targets.as_array()?.iter().find(|t| t["type"] == "node")?;
    let url = target["webSocketDebuggerUrl"].as_str()?;
    (loopback_websocket_port(url) == Some(port)
        && !super::cdp_ws::endpoint_port_is_grant_owned(url))
    .then(|| url.to_owned())
}

async fn fetch_discovery_json(port: u16, path: &str) -> Option<serde_json::Value> {
    tokio::time::timeout(Duration::from_secs(2), async move {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .ok()?;
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.ok()?;
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let read = stream.read(&mut chunk).await.ok()?;
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..read]);
            if bytes.len() > 256 * 1024 {
                return None;
            }
            if let Some(header_end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&bytes[..header_end]);
                if let Some(length) = headers.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                }) {
                    if bytes.len() >= header_end + 4 + length {
                        break;
                    }
                }
            }
        }
        let body_start = bytes.windows(4).position(|part| part == b"\r\n\r\n")? + 4;
        serde_json::from_slice(&bytes[body_start..]).ok()
    })
    .await
    .ok()
    .flatten()
}

/// Whether a process identity names Firefox.
///
/// `identity` is whatever the adapter has for the process: an executable
/// name, an executable path, or an app name joined with its bundle id. The
/// identity is split on every non-alphanumeric character and matches when one
/// token is exactly `firefox`, so `firefox.exe`, `/usr/lib/firefox-esr/firefox-esr`
/// and `org.mozilla.firefox` match while `FirefoxHelper` and `waterfox` do
/// not.
pub fn is_firefox(identity: &str) -> bool {
    identity
        .to_ascii_lowercase()
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|token| token == "firefox")
}

/// Whether `executable` sits in an Electron app's install layout.
///
/// Electron apps carry their own product name (`Obsidian`, `slack.exe`), so a
/// name never identifies them. On Linux and Windows every packaged Electron
/// app keeps its JavaScript bundle in `resources/app.asar` or `resources/app/`
/// next to the executable, and a bare Electron runtime ships
/// `resources/default_app.asar`; Chromium browsers have neither. (macOS
/// bundles are recognized by their `Electron Framework.framework` instead.)
pub fn is_electron_app_layout(executable: &std::path::Path) -> bool {
    let Some(resources) = executable.parent().map(|dir| dir.join("resources")) else {
        return false;
    };
    resources.join("app.asar").is_file()
        || resources.join("app").join("package.json").is_file()
        || resources.join("default_app.asar").is_file()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn active_port_parser_requires_one_exact_browser_path() {
        assert_eq!(
            parse_devtools_active_port(
                "9222\n/devtools/browser/f1d991b4-2694-4b28-b63a-1f2a8da3a435\n"
            ),
            Some((
                9222,
                "/devtools/browser/f1d991b4-2694-4b28-b63a-1f2a8da3a435"
            ))
        );
        assert_eq!(
            parse_devtools_active_port("9222\n/devtools/browser/abc_123\n"),
            Some((9222, "/devtools/browser/abc_123"))
        );
        for refused in [
            "9222\n/devtools/browser\n",
            "9222\n/devtools/browser/\n",
            "9222\n/devtools/page/id\n",
            "9222\n/devtools/browser/id\nextra\n",
            "9222\n/devtools/browser/../page\n",
            "not-a-port\n/devtools/browser/id\n",
            "0\n/devtools/browser/id\n",
            "9222\n",
        ] {
            assert_eq!(parse_devtools_active_port(refused), None, "{refused:?}");
        }
    }

    #[test]
    fn websocket_url_must_keep_the_attested_listener_port() {
        for (url, port) in [
            ("ws://127.0.0.1:9222/devtools/browser/id", Some(9222)),
            ("ws://localhost:9333/devtools/browser/id", Some(9333)),
            ("ws://[::1]:9444/devtools/browser/id", Some(9444)),
            ("ws://0.0.0.0:9222/devtools", None),
            ("ws://192.0.2.1:9222/devtools", None),
            ("wss://127.0.0.1:9222/devtools", None),
        ] {
            assert_eq!(loopback_websocket_port(url), port, "{url}");
        }
    }

    #[test]
    fn firefox_classifier_uses_product_tokens() {
        for identity in [
            "firefox.exe",
            "Mozilla Firefox.exe",
            "Firefox org.mozilla.firefox",
            "/usr/lib/firefox/firefox",
            "/usr/lib/firefox-esr/firefox-esr",
        ] {
            assert!(is_firefox(identity), "{identity}");
        }
        for identity in [
            "FirefoxHelper.exe",
            "FirefoxHelper com.example.FirefoxHelper",
            "waterfox",
            "Waterfox net.waterfox.current",
        ] {
            assert!(!is_firefox(identity), "{identity}");
        }
    }

    #[test]
    fn electron_layout_is_the_app_bundle_next_to_the_executable() {
        let root = tempfile::tempdir().unwrap();
        let install = |name: &str, bundle: &str| {
            let dir = root.path().join(name);
            let file = dir.join("resources").join(bundle);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, b"{}").unwrap();
            dir.join(name)
        };
        assert!(is_electron_app_layout(&install("obsidian", "app.asar")));
        assert!(is_electron_app_layout(&install(
            "unpacked",
            "app/package.json"
        )));
        assert!(is_electron_app_layout(&install(
            "electron",
            "default_app.asar"
        )));
        // Chrome's resources hold paks and locales, never an app bundle.
        assert!(!is_electron_app_layout(&install("chrome", "resources.pak")));
        assert!(!is_electron_app_layout(&install("empty-app", "app/README")));
        assert!(!is_electron_app_layout(&root.path().join("missing/app")));
        assert!(!is_electron_app_layout(std::path::Path::new("/")));
    }

    /// Serve one canned response per accepted connection and report each
    /// request. `hold_open` keeps the socket open after the response.
    async fn serve_once(
        response: Vec<u8>,
        hold_open: bool,
    ) -> (u16, tokio::sync::oneshot::Receiver<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0u8; 4096];
            let read = stream.read(&mut request).await.unwrap();
            let _ = tx.send(String::from_utf8_lossy(&request[..read]).into_owned());
            let _ = stream.write_all(&response).await;
            if hold_open {
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        });
        (port, rx)
    }

    fn http_ok(body: &str, with_length: bool) -> Vec<u8> {
        let length = if with_length {
            format!("Content-Length: {}\r\n", body.len())
        } else {
            String::new()
        };
        format!("HTTP/1.1 200 OK\r\n{length}Connection: close\r\n\r\n{body}").into_bytes()
    }

    const CAP: usize = 256 * 1024;

    /// A valid response of exactly `total` bytes, headers included.
    fn response_of_total_size(total: usize) -> Vec<u8> {
        let build = |pad: usize| {
            let body = format!(
                "{{\"webSocketDebuggerUrl\":\"ws://127.0.0.1:1/devtools/browser/id\",\"pad\":\"{}\"}}",
                "a".repeat(pad)
            );
            http_ok(&body, true)
        };
        let base = build(0).len();
        // The Content-Length digit count can change with the pad; solve by retry.
        for pad in total.saturating_sub(base + 8)..=total {
            let bytes = build(pad);
            if bytes.len() == total {
                return bytes;
            }
        }
        panic!("no response of {total} bytes");
    }

    #[tokio::test]
    async fn inspector_discovery_only_returns_a_node_target_on_the_probed_port() {
        for (kind, host, same_port) in [
            ("node", "127.0.0.1", true),
            ("page", "127.0.0.1", true),
            ("node", "127.0.0.1", false),
            ("node", "example.test", true),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let url = format!("ws://{host}:{}/id", if same_port { port } else { 1 });
            let body = serde_json::json!([{"type": kind, "webSocketDebuggerUrl": url}]);
            let probe = async {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 256];
                let read = stream.read(&mut request).await.unwrap();
                assert!(request[..read].starts_with(b"GET /json HTTP"));
                stream
                    .write_all(&http_ok(&body.to_string(), true))
                    .await
                    .unwrap();
            };
            let (found, ()) = tokio::join!(node_inspector_ws_url(port), probe);
            assert_eq!(
                found,
                (kind == "node" && same_port && host == "127.0.0.1").then_some(url)
            );
        }
    }

    #[tokio::test]
    async fn json_version_probe_sends_the_exact_request_and_returns_the_raw_url() {
        let body = r#"{"webSocketDebuggerUrl":"ws://localhost:1/devtools/browser/id"}"#;
        let (port, request) = serve_once(http_ok(body, true), true).await;
        let url = fetch_json_version_ws_url(port).await;
        assert_eq!(
            request.await.unwrap(),
            format!(
                "GET /json/version HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            )
        );
        // Raw URL: neither host nor port is canonicalised or checked here, and
        // the open socket proves the read stopped at Content-Length.
        assert_eq!(url.as_deref(), Some("ws://localhost:1/devtools/browser/id"));
    }

    #[tokio::test]
    async fn json_version_probe_reads_to_eof_without_content_length() {
        let body = r#"{"webSocketDebuggerUrl":"ws://127.0.0.1:1/devtools/browser/id"}"#;
        let (port, _) = serve_once(http_ok(body, false), false).await;
        assert_eq!(
            fetch_json_version_ws_url(port).await.as_deref(),
            Some("ws://127.0.0.1:1/devtools/browser/id")
        );
    }

    #[tokio::test]
    async fn json_version_probe_refuses_oversized_missing_or_malformed_bodies() {
        let oversized = format!("{{\"pad\":\"{}\"}}", "a".repeat(CAP));
        for body in [
            oversized.as_str(),
            "{}",
            r#"{"webSocketDebuggerUrl":7}"#,
            "not json",
        ] {
            let (port, _) = serve_once(http_ok(body, true), false).await;
            assert_eq!(fetch_json_version_ws_url(port).await, None, "{body:.40}");
        }
        let closed = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().port()
        };
        assert_eq!(fetch_json_version_ws_url(closed).await, None);
    }

    #[tokio::test]
    async fn json_version_probe_cap_boundary_is_exactly_256_kib() {
        let at_cap = response_of_total_size(CAP);
        assert_eq!(at_cap.len(), CAP);
        let (port, _) = serve_once(at_cap, false).await;
        assert_eq!(
            fetch_json_version_ws_url(port).await.as_deref(),
            Some("ws://127.0.0.1:1/devtools/browser/id")
        );

        let over_cap = response_of_total_size(CAP + 1);
        assert_eq!(over_cap.len(), CAP + 1);
        let (port, _) = serve_once(over_cap, false).await;
        assert_eq!(fetch_json_version_ws_url(port).await, None);
    }

    #[tokio::test]
    async fn json_version_probe_times_out_after_two_seconds() {
        let (port, _) = serve_once(Vec::new(), true).await;
        let started = std::time::Instant::now();
        let url = tokio::time::timeout(Duration::from_secs(5), fetch_json_version_ws_url(port))
            .await
            .expect("probe must give up on its own timeout");
        assert_eq!(url, None);
        assert!(started.elapsed() >= Duration::from_secs(2));
    }
}
