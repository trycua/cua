//! Media WebSockets follow the same `HTTP_PROXY` / `NO_PROXY` routing as RPC
//! (#6035): the daemon's media bridge relay and an embedded media session both
//! reach the spacesd `/media` socket through an HTTP CONNECT proxy, and a
//! proxy that refuses the socket is an error, never a direct connection.
//!
//! Proxy routing reads the process environment, so each case runs in its own
//! child process. Everything is in-process fakes on loopback.

use cua_daemon::{
    Runtime, RuntimeConfig, fixtures,
    server::{self, ServerConfig},
};
use cua_sdk::{
    AudioPacket, AudioSink, Cua, CuaError, FrameSink, MediaEvent, MediaOpenOptions, MediaSession,
    SandboxCreateOptions, VideoFrame,
};
use std::{
    collections::HashMap,
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

const MODE: &str = "CUA_TEST_MEDIA_PROXY_MODE";
const TOKEN: &str = "media-proxy-token";

#[test]
fn media_websockets_use_environment_proxy() {
    let Ok(mode) = std::env::var(MODE) else {
        let mut failures = Vec::new();
        for mode in ["bridge", "embedded", "refused", "stalled", "bypass"] {
            let mut child = Command::new(std::env::current_exe().unwrap());
            child.args([
                "--exact",
                "media_websockets_use_environment_proxy",
                "--nocapture",
            ]);
            for key in [
                "HTTP_PROXY",
                "http_proxy",
                "HTTPS_PROXY",
                "https_proxy",
                "ALL_PROXY",
                "all_proxy",
                "NO_PROXY",
                "no_proxy",
                "REQUEST_METHOD",
            ] {
                child.env_remove(key);
            }
            let output = child.env(MODE, mode).output().unwrap();
            if !output.status.success() {
                failures.push(format!(
                    "{mode}: {}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                ));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
        return;
    };
    // Bind the proxy and publish it before any runtime thread reads the
    // environment.
    let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    proxy.set_nonblocking(true).unwrap();
    let address = proxy.local_addr().unwrap();
    // SAFETY: no other thread of this child process runs yet.
    unsafe {
        std::env::set_var("HTTP_PROXY", format!("http://{address}"));
        if mode == "bypass" {
            std::env::set_var("NO_PROXY", "127.0.0.0/8");
        }
    }
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(60), run_case(&mode, proxy))
                .await
                .expect("case timed out")
        });
}

/// What the proxy carried: the origin's first request line, per tunnel.
#[derive(Default)]
struct Seen {
    requests: Mutex<Vec<String>>,
}

impl Seen {
    fn media_tunnels(&self) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|l| is_media(l))
            .count()
    }
}

fn is_media(line: &str) -> bool {
    line.starts_with("GET ")
        && line
            .split(' ')
            .nth(1)
            .and_then(|p| p.split('?').next())
            .is_some_and(|p| p.ends_with("/media"))
}

async fn read_line(socket: &mut TcpStream, end: &[u8]) -> Vec<u8> {
    let mut head = Vec::new();
    while !head.ends_with(end) {
        assert!(head.len() < 8192, "oversized proxy head");
        head.push(socket.read_u8().await.unwrap());
    }
    head
}

/// What the proxy does with a tunnel whose first request is the media
/// WebSocket upgrade.
#[derive(Clone, Copy, PartialEq)]
enum OnMedia {
    Forward,
    /// Close the tunnel.
    Close,
    /// Keep the tunnel open and never answer.
    Stall,
}

/// An unauthenticated HTTP CONNECT proxy.
fn start_proxy(listener: std::net::TcpListener, on_media: OnMedia) -> Arc<Seen> {
    let seen = Arc::new(Seen::default());
    let listener = TcpListener::from_std(listener).unwrap();
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut client, _)) = listener.accept().await else {
                break;
            };
            let log = log.clone();
            tokio::spawn(async move {
                let connect = String::from_utf8(read_line(&mut client, b"\r\n\r\n").await).unwrap();
                let target = connect
                    .strip_prefix("CONNECT ")
                    .and_then(|r| r.split(' ').next())
                    .expect("CONNECT request")
                    .to_string();
                let Ok(mut origin) = TcpStream::connect(&target).await else {
                    let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                    return;
                };
                client.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
                let first = read_line(&mut client, b"\r\n").await;
                let line = String::from_utf8_lossy(&first).trim_end().to_string();
                let media = is_media(&line);
                log.requests.lock().unwrap().push(line);
                match on_media {
                    OnMedia::Close if media => return,
                    OnMedia::Stall if media => {
                        tokio::time::sleep(Duration::from_secs(120)).await;
                        drop(client);
                        return;
                    }
                    _ => {}
                }
                origin.write_all(&first).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut client, &mut origin).await;
            });
        }
    });
    seen
}

#[derive(Default)]
struct Collect {
    frames: Mutex<Vec<VideoFrame>>,
}

impl FrameSink for Collect {
    fn on_frame(&self, frame: VideoFrame) {
        self.frames.lock().unwrap().push(frame);
    }
    fn on_event(&self, _: MediaEvent) {}
}

impl AudioSink for Collect {
    fn on_audio(&self, _: AudioPacket) {}
}

async fn first_frame(sink: &Collect) -> VideoFrame {
    for _ in 0..250 {
        if let Some(f) = sink.frames.lock().unwrap().first() {
            return f.clone();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("no video frame");
}

fn direct(url: &str) -> SandboxCreateOptions {
    SandboxCreateOptions {
        on: Some(format!("direct:{url}")),
        kind: None,
        runtime: None,
        image: String::new(),
        name: Some("proxied".into()),
        token: Some(TOKEN.into()),
        os: None,
        cpus: None,
        memory_mb: None,
        ports: vec![],
        services: HashMap::new(),
        wait_for: vec![],
        ready_timeout_ms: None,
        env: HashMap::new(),
        pool: None,
        ttl_seconds: None,
        command: None,
        sidecars: vec![],
        registry_secret: None,
        build: None,
        network: None,
        overlays: vec![],
        keep_on_failure: false,
        gpu: None,
        headless: false,
        spacesd: None,
        profile: None,
        forkable: None,
    }
}

async fn run_case(mode: &str, proxy: std::net::TcpListener) {
    let seen = start_proxy(
        proxy,
        match mode {
            "refused" => OnMedia::Close,
            "stalled" => OnMedia::Stall,
            _ => OnMedia::Forward,
        },
    );
    let env = fixtures::start_env(Some(TOKEN), None).await;
    let dirs = tempfile::tempdir().unwrap();
    let runtime = Runtime::new(RuntimeConfig {
        state_dir: Some(dirs.path().join("sandboxes")),
        spaces_home: Some(dirs.path().join("cua")),
        env_probe_timeout: Some(Duration::from_secs(5)),
        ..Default::default()
    })
    .unwrap();
    let sink = Arc::new(Collect::default());

    if mode == "embedded" {
        // The SDK's own media session to the spacesd endpoint.
        runtime.mark_share_host();
        let cua = Cua::from_runtime(runtime);
        let client = cua
            .spacesd(env.url.clone(), Some(TOKEN.into()))
            .await
            .unwrap();
        let session = client
            .open_media_with_audio(
                MediaOpenOptions {
                    display: None,
                    window_handle: None,
                    max_fps: 30,
                    max_dimension: 0,
                    audio: false,
                    disable_video: false,
                    request_json: None,
                },
                sink.clone(),
                sink.clone(),
            )
            .await
            .unwrap();
        assert_eq!(first_frame(&sink).await.sequence, 7);
        session.close().await.unwrap();
        assert_eq!(seen.media_tunnels(), 1);
        return;
    }

    // The daemon's media bridge: the client attaches to the daemon on
    // loopback; the daemon relays to the spacesd `/media` socket.
    let handle = server::start(
        runtime,
        ServerConfig {
            socket_path: None,
            loopback: Some("127.0.0.1:0".parse().unwrap()),
            token: "daemon-token".into(),
            discovery_path: None,
            bridge_ticket_ttl: Duration::from_secs(30),
        },
    )
    .await
    .unwrap();
    let cua = Cua::connect(handle.loopback_url.clone(), Some(handle.token.clone())).unwrap();
    let sb = cua.sandboxes().create(direct(&env.url)).await.unwrap();
    let bridge = sb.open_media_bridge(None).await.unwrap();
    assert!(
        bridge.ws_url.starts_with("ws://127.0.0.1:"),
        "{}",
        bridge.ws_url
    );
    let started = std::time::Instant::now();
    let attached = MediaSession::attach_url(bridge.ws_url, vec![], sink.clone(), None).await;
    match mode {
        "bridge" => {
            let session = attached.unwrap();
            assert_eq!(first_frame(&sink).await.sequence, 7);
            session.close().await.unwrap();
            assert_eq!(seen.media_tunnels(), 1);
        }
        "bypass" => {
            let session = attached.unwrap();
            assert_eq!(first_frame(&sink).await.sequence, 7);
            session.close().await.unwrap();
            assert!(seen.requests.lock().unwrap().is_empty());
        }
        "refused" => {
            // The relay surfaces the failed upstream as a refused upgrade,
            // and never retries directly.
            assert!(
                matches!(&attached, Err(CuaError::Transport(_))),
                "{:?}",
                attached.as_ref().err()
            );
            assert_eq!(seen.media_tunnels(), 1);
            assert_eq!(env.media.lock().unwrap().attaches, 0);
        }
        "stalled" => {
            // A tunnel that accepts CONNECT and then never answers ends at
            // the Space client's connect timeout, not never.
            assert!(
                matches!(&attached, Err(CuaError::Transport(_))),
                "{:?}",
                attached.as_ref().err()
            );
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "{:?}",
                started.elapsed()
            );
            assert_eq!(seen.media_tunnels(), 1);
            assert_eq!(env.media.lock().unwrap().attaches, 0);
        }
        other => panic!("unknown mode {other}"),
    }
}
