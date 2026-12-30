// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Loopback control server: how `cua daemon mcp` (and any other Spaces host
//! using `cua_spaces::operator::ControlServerDisplay`) asks this app to
//! present a Space on the operator's desktop: pin it as picture-in-picture,
//! open its viewer, or stream one of its windows into a native window.
//!
//! That is UI, so it stays in the app; everything headless (hotspot,
//! streams, files) lives in the SDK. Binds `127.0.0.1:<ephemeral>`, writes
//! `{port, token}` to `<cua home>/spaces-control.json` (mode 0600) and
//! requires `Bearer <token>` on every request.
//!
//! A failure to bind, write that file or accept (out of file descriptors,
//! say) is retried with a growing, bounded wait. [`ControlServer::shutdown`]
//! ends it at any point, with its connections and the file.

use std::convert::Infallible;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use cua_spaces::reattach::{Backoff, Policy};
use tauri::{AppHandle, Manager};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::core::AppCore;

/// The wait after a first failure; it doubles up to [`RETRY_MAX`].
const RETRY_FIRST: Duration = Duration::from_millis(50);
const RETRY_MAX: Duration = Duration::from_secs(5);
/// A client that has not sent its request by then is dropped, so idle
/// connections cannot use up the app's file descriptors.
const REQUEST_BUDGET: Duration = Duration::from_secs(10);
/// How long the app's exit waits for the server to end.
const SHUTDOWN_BUDGET: Duration = Duration::from_millis(500);

fn backoff() -> Backoff {
    Backoff::new(&Policy {
        initial_backoff: RETRY_FIRST,
        max_backoff: RETRY_MAX,
        ..Policy::default()
    })
}

/// The running control server (Tauri-managed). Dropping it ends it too.
pub struct ControlServer {
    stop: watch::Sender<bool>,
    task: Mutex<Option<tauri::async_runtime::JoinHandle<()>>>,
}

impl ControlServer {
    /// Ends the server and waits for it, briefly. Not for async code.
    pub fn shutdown(&self) {
        self.stop.send_replace(true);
        let task = self
            .task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(task) = task {
            let _ = tauri::async_runtime::block_on(async {
                tokio::time::timeout(SHUTDOWN_BUDGET, task).await
            });
        }
    }
}

/// Spawn the control server on Tauri's async runtime (best-effort: while it
/// cannot start, only MCP-driven presentation is missing, never the app).
pub fn spawn(app: AppHandle, core: Arc<AppCore>) -> ControlServer {
    let (stop, stopped) = watch::channel(false);
    let file = control_file(core.home());
    let task = tauri::async_runtime::spawn(async move {
        serve(&file, stopped, move |stream, token| {
            let (app, core) = (app.clone(), core.clone());
            async move {
                let _ = handle(stream, app, core, token).await;
            }
        })
        .await;
    });
    ControlServer {
        stop,
        task: Mutex::new(Some(task)),
    }
}

/// `<cua home>/spaces-control.json`, where `ControlServerDisplay` looks.
pub fn control_file(home: &std::path::Path) -> PathBuf {
    home.join("spaces-control.json")
}

/// Writes `{port, token}` with owner-only permissions.
pub fn write_control_file(path: &std::path::Path, port: u16, token: &str) -> Result<(), String> {
    let json = serde_json::json!({ "port": port, "token": token }).to_string();
    // Owner-only from creation: the token is never readable by others.
    cua_daemon::write_private(path, (json + "\n").as_bytes()).map_err(|e| e.to_string())
}

/// Removes the control file, unless another app instance has replaced it.
fn remove_control_file(path: &Path, token: &str) {
    let ours = std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .is_some_and(|v| v["token"] == token);
    if ours {
        let _ = std::fs::remove_file(path);
    }
}

/// Serves until `stop` turns true or its sender is gone.
async fn serve<H, F>(file: &Path, mut stop: watch::Receiver<bool>, handler: H)
where
    H: Fn(TcpStream, String) -> F,
    F: Future<Output = ()> + Send + 'static,
{
    let token = cua_daemon::random_token();
    let run = async {
        let listener = listen(file, &token).await;
        let connection = |stream| handler(stream, token.clone());
        accept_loop(|| async { Ok(listener.accept().await?.0) }, connection).await
    };
    // Dropping `run` cancels its waits, its listener and its connections.
    tokio::select! {
        biased;
        _ = stop.wait_for(|stop| *stop) => {}
        never = run => match never {},
    }
    remove_control_file(file, &token);
}

/// Binds and writes the control file, retrying until both work.
async fn listen(file: &Path, token: &str) -> TcpListener {
    let mut backoff = backoff();
    let mut failing = false;
    loop {
        let bound = async {
            let listener = TcpListener::bind(("127.0.0.1", 0))
                .await
                .map_err(|e| e.to_string())?;
            let port = listener.local_addr().map_err(|e| e.to_string())?.port();
            write_control_file(file, port, token)?;
            Ok::<_, String>(listener)
        };
        match bound.await {
            Ok(listener) => return listener,
            Err(error) => {
                if !std::mem::replace(&mut failing, true) {
                    eprintln!("[cua-spaces] control server cannot start, retrying: {error}");
                }
                tokio::time::sleep(backoff.fail()).await;
            }
        }
    }
}

/// Hands every accepted connection to `handler`, which runs on its own task
/// for as long as this future lives.
async fn accept_loop<S, A, AF, H, HF>(accept: A, handler: H) -> Infallible
where
    A: Fn() -> AF,
    AF: Future<Output = std::io::Result<S>>,
    H: Fn(S) -> HF,
    HF: Future<Output = ()> + Send + 'static,
{
    let mut connections = JoinSet::new();
    let mut backoff = backoff();
    let mut failing = false;
    loop {
        tokio::select! {
            Some(_) = connections.join_next() => {}
            accepted = accept() => match accepted {
                Ok(stream) => {
                    backoff.reset();
                    failing = false;
                    connections.spawn(handler(stream));
                }
                Err(error) => {
                    if !std::mem::replace(&mut failing, true) {
                        eprintln!("[cua-spaces] control server cannot accept, retrying: {error}");
                    }
                    tokio::time::sleep(backoff.fail()).await;
                }
            },
        }
    }
}

/// Whether an `Authorization` header value carries `token`, compared in
/// constant time.
fn bearer_matches(value: &str, token: &str) -> bool {
    let expected = format!("Bearer {token}");
    let (a, b) = (value.as_bytes(), expected.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Parsed HTTP/1.1 request: method, path, and the (already length-bounded) body.
struct Request {
    method: String,
    path: String,
    authorized: bool,
    body: String,
}

async fn read_request(stream: &mut TcpStream, expected_token: &str) -> Result<Request, String> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    // Read until end-of-headers.
    let header_end = loop {
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            break pos;
        }
        let n = stream.read(&mut chunk).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("connection closed before headers".into());
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > 64 * 1024 {
            return Err("request headers too large".into());
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();

    let mut content_length = 0usize;
    let mut authorized = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim();
            if name == "content-length" {
                content_length = value.parse().unwrap_or(0);
            } else if name == "authorization" {
                authorized = bearer_matches(value, expected_token);
            }
        }
    }

    // Body: whatever's already buffered past the headers, plus the rest.
    let mut body = buf[header_end + 4..].to_vec();
    if content_length > 1024 * 1024 {
        return Err("request body too large".into());
    }
    while body.len() < content_length {
        let n = stream.read(&mut chunk).await.map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);
    Ok(Request {
        method,
        path,
        authorized,
        body: String::from_utf8_lossy(&body).to_string(),
    })
}

async fn respond(stream: &mut TcpStream, status: u16, body: &str) -> Result<(), String> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        _ => "Internal Server Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(response.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    stream.flush().await.map_err(|e| e.to_string())
}

async fn handle(
    mut stream: TcpStream,
    app: AppHandle,
    core: Arc<AppCore>,
    token: String,
) -> Result<(), String> {
    let request = tokio::time::timeout(REQUEST_BUDGET, read_request(&mut stream, &token))
        .await
        .map_err(|_| "no request in time")??;
    if !request.authorized {
        return respond(&mut stream, 401, "{\"error\":\"unauthorized\"}").await;
    }
    let (status, body) = route(&request, &app, &core).await;
    respond(&mut stream, status, &body).await
}

async fn route(request: &Request, app: &AppHandle, core: &Arc<AppCore>) -> (u16, String) {
    match (request.method.as_str(), request.path.as_str()) {
        ("POST", "/pip/pin") => window_action(app, core, &request.body, WindowAction::Pin).await,
        ("POST", "/pip/unpin") => match field(&request.body, "space_id") {
            Some(space_id) => {
                let space_id = canonical(core, &space_id);
                let configs = app.state::<crate::viewer_windows::ViewerConfigs>();
                match crate::viewer_windows::unpin_space_pip_impl(app, &configs, &space_id) {
                    Ok(()) => (200, "{\"ok\":true}".into()),
                    Err(error) => (500, error_json(&error)),
                }
            }
            None => (400, "{\"error\":\"space_id required\"}".into()),
        },
        ("POST", "/viewer/open") => {
            window_action(app, core, &request.body, WindowAction::Viewer).await
        }
        ("POST", "/window/stream") => stream_window_action(app, core, &request.body).await,
        _ => (404, "{\"error\":\"not found\"}".into()),
    }
}

/// The body of `/window/stream` (`cua_spaces::operator::WindowStreamRequest`).
#[derive(Debug, serde::Deserialize, PartialEq)]
pub struct WindowStreamBody {
    pub space_id: String,
    pub window_id: String,
    #[serde(default)]
    pub app_name: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub media_url: String,
    #[serde(default)]
    pub media_session_id: String,
    #[serde(default)]
    pub replica: bool,
}

async fn stream_window_action(app: &AppHandle, core: &Arc<AppCore>, body: &str) -> (u16, String) {
    let body: WindowStreamBody = match serde_json::from_str(body) {
        Ok(b) => b,
        Err(e) => return (400, error_json(&format!("invalid body: {e}"))),
    };
    let space = window_request(core, &body.space_id);
    let media = (!body.media_url.is_empty()).then_some((body.media_url, body.media_session_id));
    let configs = app.state::<crate::viewer_windows::ViewerConfigs>();
    match crate::viewer_windows::open_winone_impl(
        app,
        &configs,
        space,
        &body.window_id,
        &body.app_name,
        &body.title,
        body.replica,
        media,
    )
    .await
    {
        Ok(()) => (200, "{\"ok\":true}".into()),
        Err(error) => (500, error_json(&error)),
    }
}

fn field(body: &str, key: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get(key).and_then(|s| s.as_str()).map(String::from))
}

/// The canonical Space id (`local:<name>`, ...) for any accepted spelling (falls back to
/// the input, so an unknown id still names a window label).
fn canonical(core: &AppCore, space: &str) -> String {
    core.spaces()
        .resolve(space)
        .map(|id| id.to_string())
        .unwrap_or_else(|_| space.to_string())
}

/// A viewer request for a registered Space (name from the registry).
pub fn window_request(core: &AppCore, space: &str) -> crate::viewer_windows::SpaceWindowRequest {
    let id = canonical(core, space);
    let name = core
        .spaces()
        .list()
        .ok()
        .and_then(|l| {
            l.into_iter()
                .find(|i| i.id == id)
                .map(|i| crate::core::display_name(&i.id, &i.name))
        })
        .unwrap_or_else(|| "Space".into());
    crate::viewer_windows::SpaceWindowRequest {
        id,
        name,
        controller: Some("agent".into()),
        os: None,
    }
}

enum WindowAction {
    Pin,
    Viewer,
}

async fn window_action(
    app: &AppHandle,
    core: &Arc<AppCore>,
    body: &str,
    action: WindowAction,
) -> (u16, String) {
    let Some(space_id) = field(body, "space_id") else {
        return (400, "{\"error\":\"space_id required\"}".into());
    };
    let request = window_request(core, &space_id);
    let configs = app.state::<crate::viewer_windows::ViewerConfigs>();
    let result = match action {
        WindowAction::Pin => crate::viewer_windows::pin_space_pip_impl(app, &configs, request),
        WindowAction::Viewer => {
            crate::viewer_windows::open_space_window_impl(app, &configs, request)
        }
    };
    match result {
        Ok(()) => (200, "{\"ok\":true}".into()),
        Err(error) => (500, error_json(&error)),
    }
}

fn error_json(message: &str) -> String {
    serde_json::to_string(&serde_json::json!({ "error": message })).unwrap_or_default()
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mcp_window_stream_request_deserializes() {
        // Exactly what `cua_spaces::operator::ControlServerDisplay` posts.
        let req = cua_spaces::operator::WindowStreamRequest {
            space_id: "space://direct/127.0.0.1:3211".into(),
            window_id: "0x1f".into(),
            app_name: "Firefox".into(),
            title: "Home".into(),
            media_url: "ws://127.0.0.1:3211/media?ticket=t".into(),
            media_session_id: "m1".into(),
        };
        let body: WindowStreamBody =
            serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
        assert_eq!(body.window_id, "0x1f");
        assert_eq!(body.media_url, "ws://127.0.0.1:3211/media?ticket=t");
        assert!(!body.replica);
    }

    #[test]
    fn bearer_matching_is_exact() {
        assert!(bearer_matches("Bearer tok", "tok"));
        assert!(!bearer_matches("Bearer to", "tok"));
        assert!(!bearer_matches("Bearer tokk", "tok"));
        assert!(!bearer_matches("bearer tok", "tok"));
        assert!(!bearer_matches("", "tok"));
    }

    #[test]
    fn the_control_file_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = control_file(dir.path());
        write_control_file(&path, 4242, "tok").unwrap();
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(v["port"], 4242);
        assert_eq!(v["token"], "tok");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    use std::cell::RefCell;
    use tokio::time::Instant;

    #[tokio::test(start_paused = true)]
    async fn failing_accepts_wait_longer_up_to_a_cap_and_start_over() {
        let calls = RefCell::new(vec![]);
        let accept = || async {
            calls.borrow_mut().push(Instant::now());
            let n = calls.borrow().len();
            match n {
                // One connection between two failure streaks.
                11 => Ok(()),
                13.. => std::future::pending().await,
                _ => Err(std::io::Error::other("too many open files")),
            }
        };
        let served = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handler = |()| {
            let served = served.clone();
            async move {
                served.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        };
        let r = tokio::time::timeout(Duration::from_secs(60), accept_loop(accept, handler)).await;
        assert!(r.is_err(), "it never gives up");
        assert_eq!(served.load(std::sync::atomic::Ordering::SeqCst), 1);
        let calls = calls.borrow();
        let waits: Vec<u128> = calls
            .windows(2)
            .map(|w| (w[1] - w[0]).as_millis())
            // A finished connection polls accept again, without a wait.
            .filter(|ms| *ms > 0)
            .collect();
        assert_eq!(
            waits[..11],
            [50, 100, 200, 400, 800, 1600, 3200, 5000, 5000, 5000, 50]
        );
    }

    async fn until(what: &str, ready: impl Fn() -> bool) {
        for _ in 0..500 {
            if ready() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out: {what}");
    }

    fn serve_pending(file: PathBuf) -> (watch::Sender<bool>, tokio::task::JoinHandle<()>) {
        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(async move {
            serve(&file, stopped, |stream, _| async move {
                let _held = stream;
                std::future::pending::<()>().await
            })
            .await
        });
        (stop, task)
    }

    #[tokio::test]
    async fn stopping_ends_open_connections_and_removes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = control_file(dir.path());
        let (stop, task) = serve_pending(file.clone());
        until("control file", || file.exists()).await;
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let port = v["port"].as_u64().unwrap() as u16;
        let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();

        stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("stops promptly")
            .unwrap();
        assert!(!file.exists());
        let read = tokio::time::timeout(Duration::from_secs(5), client.read(&mut [0u8; 1]))
            .await
            .expect("the connection is closed");
        assert!(matches!(read, Ok(0) | Err(_)));
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
    }

    #[tokio::test]
    async fn a_server_that_cannot_start_recovers_or_stops() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        // The home is a file: the control file cannot be written.
        std::fs::write(&home, "").unwrap();
        let file = control_file(&home);

        let (stop, task) = serve_pending(file.clone());
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(!task.is_finished(), "it retries");
        drop(stop);
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("stops while it waits")
            .unwrap();

        let (_stop, _task) = serve_pending(file.clone());
        tokio::time::sleep(Duration::from_millis(120)).await;
        std::fs::remove_file(&home).unwrap();
        std::fs::create_dir(&home).unwrap();
        until("control file", || file.exists()).await;
    }

    #[test]
    fn another_instances_control_file_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = control_file(dir.path());
        write_control_file(&path, 1, "theirs").unwrap();
        remove_control_file(&path, "ours");
        assert!(path.exists());
        remove_control_file(&path, "theirs");
        assert!(!path.exists());
    }
}
