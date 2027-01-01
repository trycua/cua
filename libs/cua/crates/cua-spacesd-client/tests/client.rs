//! Every cua-spacesd-client helper against the in-process mock spacesd, over native
//! gRPC (HTTP/2) and gRPC-Web (HTTP/1.1).

use bytes::Bytes;
use cua_spacesd_client::{
    Command, ConnectOptions, Error, FileAccess, Keepalive, ProcessEvent, ProcessRef, Replay,
    RetryPolicy, RunAsMode, SpacesdClient, StaticBearer, Transport, TransportPreference,
    UploadOptions, pb,
    testing::{AgentRunsPage, CutProxy, MockAuth, MockGateway, MockServer},
};
use sha2::{Digest, Sha256};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

const TOKEN: &str = "secret-token";

fn pref(t: Transport) -> TransportPreference {
    match t {
        Transport::Native => TransportPreference::Native,
        Transport::GrpcWeb => TransportPreference::GrpcWeb,
    }
}

async fn server() -> MockServer {
    MockServer::start(MockAuth {
        token: Some(TOKEN.into()),
        ..Default::default()
    })
    .await
}

async fn connect_to(url: &str, t: Transport) -> SpacesdClient {
    let opts = ConnectOptions::parse(url)
        .unwrap()
        .token(TOKEN)
        .transport(pref(t))
        .retry(RetryPolicy {
            max_attempts: 20,
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(500),
        });
    let env = SpacesdClient::connect(opts).await.expect("connect");
    assert_eq!(env.transport(), t);
    env
}

fn sha(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// Pseudo-random, incompressible test data.
fn data(len: usize, seed: u64) -> Bytes {
    let mut out = vec![0u8; len];
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    for chunk in out.chunks_mut(8) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let b = x.to_le_bytes();
        chunk.copy_from_slice(&b[..chunk.len()]);
    }
    out.into()
}

/// Per-test watchdog. A hung test (`grpc_web::stdin_roundtrip` once sat until
/// the CI job's 60 minute timeout) fails here with its name and transport
/// instead. The budget is generous for a loopback test; the large transfers
/// and the keepalive test get more.
async fn watchdog<F: std::future::Future<Output = ()>>(name: &str, transport: &str, fut: F) {
    let budget = if name.contains("256_mib") || name.contains("keepalive") {
        Duration::from_secs(300)
    } else {
        Duration::from_secs(90)
    };
    if tokio::time::timeout(budget, fut).await.is_err() {
        panic!("{transport}::{name} hung: no result within {budget:?}");
    }
}

macro_rules! both_transports {
    ($($name:ident),* $(,)?) => {
        mod native {
            $(
                #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
                async fn $name() { super::watchdog(stringify!($name), "native", super::$name(cua_spacesd_client::Transport::Native)).await }
            )*
        }
        mod grpc_web {
            $(
                #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
                async fn $name() { super::watchdog(stringify!($name), "grpc_web", super::$name(cua_spacesd_client::Transport::GrpcWeb)).await }
            )*
        }
    };
}

both_transports!(
    capabilities_and_transport,
    run_collects_output_and_exit_codes,
    run_timeout,
    a_silent_start_times_out,
    spawn_reattach_by_tag_with_scrollback,
    stdin_roundtrip,
    concurrent_writes_survive_a_retry_in_order,
    a_failed_write_does_not_block_later_ones,
    an_abandoned_write_does_not_block_later_ones,
    small_upload_download_and_typed_errors,
    computer_wrappers,
    open_media_returns_ws_url,
    principal_header_is_sent,
    bad_token_is_unauthenticated,
    upload_download_256_mib_sha,
    upload_resumes_after_disconnect,
    download_resumes_after_disconnect,
    long_running_stream_with_keepalive,
    process_stream_resumes_after_disconnect,
    relay_url_prefix,
    run_as_and_metadata_on_file_calls,
);

async fn capabilities_and_transport(t: Transport) {
    let srv = server().await;
    let env = connect_to(&srv.url(), t).await;
    let caps = env.capabilities().await.unwrap();
    assert_eq!(caps.protocol_version, 1);
    assert!(env.has_feature("pty").await.unwrap());
    assert!(!env.has_feature("a11y").await.unwrap());
    let health = env.health().await.unwrap();
    assert_eq!(health.status, pb::HealthStatus::Serving as i32);
    let web = srv.state.observed.grpc_web_requests.load(Ordering::Relaxed);
    let native = srv.state.observed.grpc_requests.load(Ordering::Relaxed);
    match t {
        Transport::Native => assert!(native > 0 && web == 0, "native={native} web={web}"),
        Transport::GrpcWeb => assert!(web > 0 && native == 0, "native={native} web={web}"),
    }
}

async fn run_collects_output_and_exit_codes(t: Transport) {
    let srv = server().await;
    let env = connect_to(&srv.url(), t).await;
    let out = env.run("echo hello world").await.unwrap();
    assert!(out.success());
    assert_eq!(out.stdout_str(), "hello world\n");
    let out = env.run(Command::new("fail").arg("3")).await.unwrap();
    assert_eq!(out.status.code, Some(3));
    assert_eq!(out.stderr_str(), "failed\n");
    let out = env.run("no-such-binary").await.unwrap();
    assert!(!out.success());
    assert!(out.status.error.unwrap().contains("not found"));
}

async fn run_timeout(t: Transport) {
    let srv = server().await;
    let env = connect_to(&srv.url(), t).await;
    let out = env
        .run(
            Command::new("sleep")
                .arg("5000")
                .timeout(Duration::from_millis(200)),
        )
        .await
        .unwrap();
    assert!(out.status.timed_out);
}

/// A start whose stream never answers (a relay that went quiet) fails with
/// a timeout instead of hanging, with or without a command timeout.
async fn a_silent_start_times_out(t: Transport) {
    let srv = server().await;
    let opts = ConnectOptions::parse(&srv.url())
        .unwrap()
        .token(TOKEN)
        .transport(pref(t))
        .start_timeout(Duration::from_millis(300));
    let env = SpacesdClient::connect(opts).await.expect("connect");
    srv.state.silent_start.store(true, Ordering::Relaxed);
    let started = Instant::now();
    let err = env.run(Command::shell("echo hi")).await.unwrap_err();
    assert!(
        matches!(err, Error::Timeout(d) if d == Duration::from_millis(300)),
        "{err:?}"
    );
    let err = env.spawn(Command::shell("echo hi")).await.unwrap_err();
    assert!(matches!(err, Error::Timeout(_)), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(10));
    // The deadline covers the start only: a reply that comes ends normally.
    srv.state.silent_start.store(false, Ordering::Relaxed);
    let out = env.run(Command::shell("echo hi")).await.unwrap();
    assert_eq!(out.stdout_str(), "hi\n");
}

async fn spawn_reattach_by_tag_with_scrollback(t: Transport) {
    let srv = server().await;
    let env = connect_to(&srv.url(), t).await;
    let mut h = env
        .spawn(Command::new("ticker").args(["20", "10"]).tag("job-1"))
        .await
        .unwrap();
    assert_eq!(h.tag(), Some("job-1"));
    // Read two chunks, then detach (the process keeps running).
    for _ in 0..2 {
        assert!(matches!(
            h.next_event().await.unwrap(),
            Some(ProcessEvent::Stdout { .. })
        ));
    }
    h.detach();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let procs = env.list_processes(true).await.unwrap();
    assert!(procs.iter().any(|p| p.tag == "job-1"));

    // Full scrollback replay.
    let out = env
        .attach(ProcessRef::Tag("job-1".into()), Replay::All)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    let expected: String = (0..20).map(|i| format!("tick {i}\n")).collect();
    assert_eq!(out.stdout_str(), expected);
    assert!(out.success());

    // Tail replay: only the last line.
    let out = env
        .attach("job-1".into(), Replay::LastBytes("tick 19\n".len() as u64))
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert_eq!(out.stdout_str(), "tick 19\n");
    assert!(matches!(
        env.attach("missing".into(), Replay::All).await.unwrap_err(),
        Error::ProcessNotFound(_)
    ));
}

async fn stdin_roundtrip(t: Transport) {
    let srv = server().await;
    let env = connect_to(&srv.url(), t).await;
    let h = env.spawn(Command::new("cat").stdin(true)).await.unwrap();
    h.write_stdin(Bytes::from_static(b"hello ")).await.unwrap();
    h.write_stdin(Bytes::from_static(b"stdin")).await.unwrap();
    h.close_stdin().await.unwrap();
    let out = h.wait().await.unwrap();
    assert_eq!(out.stdout_str(), "hello stdin");
}

/// The first of two concurrent writes is retried: the second must wait for
/// it, or the Space takes the retried chunk for a duplicate and drops it.
async fn concurrent_writes_survive_a_retry_in_order(t: Transport) {
    let srv = server().await;
    // The second write starts well inside the first one's backoff.
    let opts = ConnectOptions::parse(&srv.url())
        .unwrap()
        .token(TOKEN)
        .transport(pref(t))
        .retry(RetryPolicy {
            max_attempts: 3,
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(1),
        });
    let env = SpacesdClient::connect(opts).await.unwrap();
    let h = env.spawn(Command::new("cat").stdin(true)).await.unwrap();
    srv.state.fail_next_inputs([tonic::Code::Unavailable]);
    let (first, second) = tokio::join!(h.write_stdin(Bytes::from_static(b"first ")), async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        h.write_stdin(Bytes::from_static(b"second")).await
    },);
    first.unwrap();
    second.unwrap();
    h.close_stdin().await.unwrap();
    let out = h.wait().await.unwrap();
    assert_eq!(out.stdout_str(), "first second");
}

/// A write that failed must not leave a gap in the numbering, which would
/// fail every later write to the process.
async fn a_failed_write_does_not_block_later_ones(t: Transport) {
    let srv = server().await;
    let env = connect_to(&srv.url(), t).await;
    let h = env.spawn(Command::new("cat").stdin(true)).await.unwrap();
    h.write_stdin(Bytes::from_static(b"one ")).await.unwrap();
    srv.state.fail_next_inputs([tonic::Code::InvalidArgument]);
    h.write_stdin(Bytes::from_static(b"refused "))
        .await
        .unwrap_err();
    h.write_stdin(Bytes::from_static(b"two ")).await.unwrap();
    h.write_stdin(Bytes::from_static(b"three")).await.unwrap();
    h.close_stdin().await.unwrap();
    let out = h.wait().await.unwrap();
    assert_eq!(out.stdout_str(), "one two three");
}

/// The same for a write whose caller stopped waiting while it was retried.
async fn an_abandoned_write_does_not_block_later_ones(t: Transport) {
    let srv = server().await;
    let env = connect_to(&srv.url(), t).await;
    let h = env.spawn(Command::new("cat").stdin(true)).await.unwrap();
    h.write_stdin(Bytes::from_static(b"one ")).await.unwrap();
    // More failures than fit in the wait, given the backoff.
    srv.state.fail_next_inputs([tonic::Code::Unavailable; 8]);
    tokio::time::timeout(
        Duration::from_millis(300),
        h.write_stdin(Bytes::from_static(b"abandoned ")),
    )
    .await
    .unwrap_err();
    // Uses up the remaining failures.
    h.write_stdin(Bytes::from_static(b"two")).await.unwrap();
    h.close_stdin().await.unwrap();
    let out = h.wait().await.unwrap();
    assert_eq!(out.stdout_str(), "one two");
}

/// `run_as` and extended-attribute metadata through every typed file call
/// (the mock guest knows alice and bob and refuses `locked`).
async fn run_as_and_metadata_on_file_calls(t: Transport) {
    let srv = server().await;
    let env = connect_to(&srv.url(), t).await;
    assert!(
        env.has_feature(cua_spacesd_client::RUN_AS_FEATURE)
            .await
            .unwrap()
    );
    assert!(
        env.has_feature(cua_spacesd_client::XATTR_FEATURE)
            .await
            .unwrap()
    );

    let options = UploadOptions {
        run_as: Some("alice".into()),
        metadata: [("origin".to_owned(), "test".to_owned())].into(),
        xattr_namespace: Some("user.e2b.".into()),
        ..Default::default()
    };
    let res = env
        .upload("/tmp/m.bin", Bytes::from_static(b"hello"), options.clone())
        .await
        .unwrap();
    let written = res.entry.unwrap();
    assert_eq!(written.owner, "alice");
    assert_eq!(
        written.metadata.get("origin").map(String::as_str),
        Some("test")
    );
    assert_eq!(srv.state.file_owner("/tmp/m.bin").as_deref(), Some("alice"));

    // Read back under the same namespace, and under none.
    let access = FileAccess {
        run_as: Some("alice".into()),
        xattr_namespace: Some("user.e2b.".into()),
    };
    let stat = env.stat_with("/tmp/m.bin", false, &access).await.unwrap();
    assert_eq!(
        stat.metadata.get("origin").map(String::as_str),
        Some("test")
    );
    assert!(env.stat("/tmp/m.bin").await.unwrap().metadata.is_empty());
    let listed = env.list_dir_with("/tmp", 1, &access).await.unwrap();
    assert_eq!(
        listed[0].metadata.get("origin").map(String::as_str),
        Some("test")
    );
    assert_eq!(
        env.make_dir_with("/tmp/d", &FileAccess::user("bob"))
            .await
            .unwrap()
            .owner,
        "bob"
    );
    let moved = env
        .move_path("/tmp/m.bin", "/tmp/n.bin", false, true, &access)
        .await
        .unwrap();
    assert_eq!(moved.path, "/tmp/n.bin");
    env.remove_with("/tmp/n.bin", false, &access).await.unwrap();

    // Downloads as a user.
    env.upload(
        "/tmp/r.bin",
        Bytes::from_static(b"r"),
        UploadOptions::default(),
    )
    .await
    .unwrap();
    let mut out = Vec::new();
    env.download_with(
        "/tmp/r.bin",
        cua_spacesd_client::DownloadOptions {
            run_as: Some("bob".into()),
            ..Default::default()
        },
        &mut out,
    )
    .await
    .unwrap();
    assert_eq!(out, b"r");

    // Refusals keep their kind and name the user.
    assert!(matches!(
        env.stat_with("/tmp/r.bin", false, &FileAccess::user("locked"))
            .await
            .unwrap_err(),
        Error::PermissionDenied(_)
    ));
    let unknown = env
        .stat_with("/tmp/r.bin", false, &FileAccess::user("nobody-here"))
        .await
        .unwrap_err();
    assert!(unknown.to_string().contains("nobody-here"), "{unknown}");
    // A namespace outside `user.` is refused, writes are not half done.
    let bad = env
        .upload(
            "/tmp/bad.bin",
            Bytes::from_static(b"x"),
            UploadOptions {
                metadata: [("k".to_owned(), "v".to_owned())].into(),
                xattr_namespace: Some("trusted.x.".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(bad.to_string().contains("xattr_namespace"), "{bad}");
    assert!(srv.state.file("/tmp/bad.bin").is_none());
}

async fn small_upload_download_and_typed_errors(t: Transport) {
    let srv = server().await;
    let env = connect_to(&srv.url(), t).await;
    let body = data(3 * 1024 * 1024 + 17, 1);
    let res = env
        .upload("/tmp/a.bin", body.clone(), UploadOptions::default())
        .await
        .unwrap();
    assert_eq!(res.sha256, sha(&body));
    assert_eq!(res.resumable, t == Transport::GrpcWeb);
    assert_eq!(srv.state.file("/tmp/a.bin").unwrap(), body.to_vec());
    let back = env.download("/tmp/a.bin").await.unwrap();
    assert_eq!(back, body);
    assert_eq!(
        env.stat("/tmp/a.bin").await.unwrap().size,
        body.len() as u64
    );
    assert_eq!(env.list_dir("/tmp", 1).await.unwrap().len(), 1);

    // Upload from a local file.
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("src.bin");
    std::fs::write(&local, &body[..1000]).unwrap();
    env.upload("/tmp/b.bin", local.as_path(), UploadOptions::default())
        .await
        .unwrap();
    let out = dir.path().join("out.bin");
    let r = env
        .download_to_file("/tmp/b.bin", &out, Default::default())
        .await
        .unwrap();
    assert_eq!(r.sha256, sha(&body[..1000]));
    assert_eq!(std::fs::read(&out).unwrap(), body[..1000].to_vec());

    // A name as long as the filesystem allows still downloads.
    let long = dir.path().join("n".repeat(255));
    env.download_to_file("/tmp/b.bin", &long, Default::default())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&long).unwrap(), body[..1000].to_vec());

    // A new file is private, a replaced one keeps its mode, and a replaced
    // link does not pass on its target's.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |p: &std::path::Path| {
            let meta = std::fs::symlink_metadata(p).unwrap();
            assert!(meta.is_file());
            meta.permissions().mode() & 0o7777
        };
        assert_eq!(mode(&out), 0o600);
        for old in [0o600, 0o640, 0o755] {
            std::fs::set_permissions(&out, std::fs::Permissions::from_mode(old)).unwrap();
            env.download_to_file("/tmp/b.bin", &out, Default::default())
                .await
                .unwrap();
            assert_eq!(mode(&out), old);
        }
        let link = dir.path().join("link.bin");
        std::os::unix::fs::symlink(&out, &link).unwrap();
        env.download_to_file("/tmp/b.bin", &link, Default::default())
            .await
            .unwrap();
        assert_eq!(mode(&link), 0o600);
    }

    // A failed download leaves an existing local file intact and no temp
    // file behind.
    let kept = dir.path().join("kept.bin");
    std::fs::write(&kept, b"precious").unwrap();
    env.download_to_file("/nope", &kept, Default::default())
        .await
        .unwrap_err();
    assert_eq!(std::fs::read(&kept).unwrap(), b"precious");
    let parts: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
        .collect();
    assert!(parts.is_empty(), "leftover temp files: {parts:?}");

    match env.download("/nope").await.unwrap_err() {
        Error::PathNotFound(d) => assert_eq!(d.metadata.get("path").unwrap(), "/nope"),
        other => panic!("unexpected {other:?}"),
    }
    env.remove("/tmp/b.bin", false).await.unwrap();
    assert!(matches!(
        env.remove("/tmp/b.bin", false).await.unwrap_err(),
        Error::PathNotFound(_)
    ));
}

async fn computer_wrappers(t: Transport) {
    let srv = server().await;
    let env = connect_to(&srv.url(), t).await;
    let shot = env.screenshot(Default::default()).await.unwrap();
    assert_eq!(&shot.image[..4], b"\x89PNG");
    assert_eq!((shot.width, shot.height), (1280, 800));
    env.click(10.0, 20.0).await.unwrap();
    assert_eq!(env.cursor_position().await.unwrap(), (10.0, 20.0));
    env.move_to(5.0, 6.0).await.unwrap();
    env.scroll(0.0, 3.0).await.unwrap();
    env.drag((1.0, 1.0), (50.0, 60.0)).await.unwrap();
    assert_eq!(env.cursor_position().await.unwrap(), (50.0, 60.0));
    env.type_text("hi").await.unwrap();
    env.press("enter").await.unwrap();
    env.hotkey(&["ctrl", "shift", "t"]).await.unwrap();
    let kb = srv.state.observed.keyboard.lock().unwrap().clone();
    assert_eq!(kb.len(), 3);
    assert!(
        kb[1].contains("Named(") && kb[2].matches("Named(").count() == 3,
        "{kb:?}"
    );
    let ptr = srv.state.observed.pointer.lock().unwrap().clone();
    assert!(ptr[2].contains("delta_y: 3.0"), "{}", ptr[2]);
    assert_eq!(env.get_clipboard().await.unwrap(), None);
    env.set_clipboard("copied").await.unwrap();
    assert_eq!(
        env.get_clipboard().await.unwrap().as_deref(),
        Some("copied")
    );
    assert_eq!(env.displays().await.unwrap()[0].id, "primary");
}

async fn open_media_returns_ws_url(t: Transport) {
    let srv = server().await;
    let env = connect_to(&srv.url(), t).await;
    let m = env.open_media(Default::default()).await.unwrap();
    assert_eq!(m.ticket, "ticket-abc");
    assert_eq!(
        m.ws_url,
        format!("ws://{}/media?ticket=ticket-abc", srv.addr)
    );
}

async fn principal_header_is_sent(t: Transport) {
    let srv = server().await;
    let principal = pb::Principal {
        id: "u1".into(),
        display_name: "Ada".into(),
        color: "#ff0000".into(),
        kind: pb::PrincipalKind::Agent as i32,
    };
    let env = SpacesdClient::connect(
        ConnectOptions::parse(&srv.url())
            .unwrap()
            .token(TOKEN)
            .transport(pref(t))
            .principal(principal.clone()),
    )
    .await
    .unwrap();
    env.run("echo x").await.unwrap();
    assert_eq!(
        *srv.state.observed.principal.lock().unwrap(),
        Some(principal)
    );
}

async fn bad_token_is_unauthenticated(t: Transport) {
    let srv = server().await;
    let err = SpacesdClient::connect(
        ConnectOptions::parse(&srv.url())
            .unwrap()
            .token("wrong")
            .transport(pref(t)),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, Error::Unauthenticated(_)), "{err:?}");
}

async fn upload_download_256_mib_sha(t: Transport) {
    let srv = server().await;
    let env = connect_to(&srv.url(), t).await;
    let body = data(256 * 1024 * 1024, 7);
    let expected = sha(&body);
    let started = Instant::now();
    let res = env
        .upload("/big.bin", body.clone(), UploadOptions::default())
        .await
        .unwrap();
    let up = started.elapsed();
    assert_eq!(res.sha256, expected);
    assert_eq!(res.size, body.len() as u64);
    drop(body);
    let started = Instant::now();
    let mut sink = Vec::with_capacity(256 << 20);
    let r = env
        .download_with("/big.bin", Default::default(), &mut sink)
        .await
        .unwrap();
    let down = started.elapsed();
    assert_eq!(r.size, 256 << 20);
    assert_eq!(r.sha256, expected);
    assert_eq!(sha(&sink), expected);
    eprintln!("{t:?}: 256 MiB upload {up:?}, download {down:?}");
}

async fn upload_resumes_after_disconnect(t: Transport) {
    let srv = server().await;
    let proxy = CutProxy::start(srv.addr).await;
    let env = connect_to(&proxy.url(), t).await;
    let body = data(24 * 1024 * 1024, 3);
    proxy.cut_after(9 * 1024 * 1024);
    let res = env
        .upload("/resume.bin", body.clone(), UploadOptions::default())
        .await
        .unwrap();
    assert_eq!(proxy.cuts.load(Ordering::SeqCst), 1);
    assert!(res.resumable, "a broken transfer must continue resumably");
    assert!(res.resumes >= 1);
    assert_eq!(res.sha256, sha(&body));
    assert_eq!(srv.state.file("/resume.bin").unwrap(), body.to_vec());

    // Forced resumable protocol, interrupted twice.
    proxy.cut_after(5 * 1024 * 1024);
    let body2 = data(12 * 1024 * 1024, 4);
    let progress = Arc::new(AtomicU64::new(0));
    let res = env
        .upload(
            "/resume2.bin",
            body2.clone(),
            UploadOptions {
                resumable: Some(true),
                progress: Some(progress.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(res.resumes >= 1);
    assert_eq!(progress.load(Ordering::Relaxed), body2.len() as u64);
    assert_eq!(srv.state.file("/resume2.bin").unwrap(), body2.to_vec());
    // Chunks were not all resent: the server received about one copy.
    let chunks = srv.state.observed.upload_chunks.load(Ordering::Relaxed);
    assert!(chunks < 60, "too many chunks resent: {chunks}");
}

async fn download_resumes_after_disconnect(t: Transport) {
    let srv = server().await;
    let proxy = Arc::new(CutProxy::start(srv.addr).await);
    let env = connect_to(&proxy.url(), t).await;
    let body = data(32 * 1024 * 1024, 5);
    srv.state.put_file("/dl.bin", body.to_vec());
    let progress = Arc::new(AtomicU64::new(0));
    let watcher = {
        let (p, proxy) = (progress.clone(), proxy.clone());
        tokio::spawn(async move {
            while p.load(Ordering::Relaxed) < 12 * 1024 * 1024 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            proxy.cut_now();
        })
    };
    let mut sink = Vec::new();
    let r = env
        .download_with(
            "/dl.bin",
            cua_spacesd_client::DownloadOptions {
                progress: Some(progress),
                chunk_size: 256 * 1024,
                ..Default::default()
            },
            &mut sink,
        )
        .await
        .unwrap();
    watcher.await.unwrap();
    assert_eq!(proxy.cuts.load(Ordering::SeqCst), 1);
    assert!(r.resumes >= 1, "expected a resume");
    assert_eq!(r.sha256, sha(&body));
    assert_eq!(sink, body.to_vec());
}

async fn long_running_stream_with_keepalive(t: Transport) {
    let srv = server().await;
    let env = connect_to(&srv.url(), t).await;
    let mut h = env
        .spawn(
            Command::new("ticker")
                .args(["6", "500"])
                .keepalive(Duration::from_millis(100)),
        )
        .await
        .unwrap();
    let mut ticks = 0;
    while let Some(ev) = h.next_event().await.unwrap() {
        match ev {
            ProcessEvent::Stdout { .. } => ticks += 1,
            ProcessEvent::Exit(s) => assert!(s.success()),
            _ => {}
        }
    }
    assert_eq!(ticks, 6);
    assert!(
        h.keepalives_seen() >= 10,
        "keepalives: {}",
        h.keepalives_seen()
    );
    assert_eq!(h.reconnects(), 0);
}

async fn process_stream_resumes_after_disconnect(t: Transport) {
    let srv = server().await;
    let proxy = CutProxy::start(srv.addr).await;
    let env = connect_to(&proxy.url(), t).await;
    let mut h = env
        .spawn(
            Command::new("ticker")
                .args(["30", "20"])
                .tag("resume-job")
                .keepalive(Duration::from_millis(200)),
        )
        .await
        .unwrap();
    let mut out = String::new();
    let mut n = 0;
    while let Some(ev) = h.next_event().await.unwrap() {
        if let ProcessEvent::Stdout { data, .. } = ev {
            out.push_str(std::str::from_utf8(&data).unwrap());
            n += 1;
            if n == 5 {
                proxy.cut_now();
            }
        }
    }
    let expected: String = (0..30).map(|i| format!("tick {i}\n")).collect();
    assert_eq!(out, expected, "output must be complete and not duplicated");
    assert!(h.reconnects() >= 1);
}

async fn relay_url_prefix(t: Transport) {
    let srv = MockServer::start(MockAuth {
        token: Some(TOKEN.into()),
        prefix: Some("/m/machine-1".into()),
        ..Default::default()
    })
    .await;
    let url = format!("{}/m/machine-1", srv.url());
    let env = connect_to(&url, t).await;
    assert!(matches!(
        env.endpoint().kind(),
        cua_spacesd_client::EndpointKind::Relay { .. }
    ));
    assert_eq!(env.run("echo relay").await.unwrap().stdout_str(), "relay\n");
    let m = env.open_media(Default::default()).await.unwrap();
    assert!(m.ws_url.contains("/m/machine-1/media?ticket="));
}

// ---------------------------------------------------------------- one-offs

#[tokio::test]
async fn auto_prefers_native_for_direct() {
    let srv = server().await;
    let env = SpacesdClient::connect(ConnectOptions::parse(&srv.url()).unwrap().token(TOKEN))
        .await
        .unwrap();
    assert_eq!(env.transport(), Transport::Native);
}

#[tokio::test]
async fn gateway_uses_grpc_web_and_the_bearer() {
    let prefix = "/m/abcd1234";
    let srv = MockServer::start(MockAuth {
        token: Some(TOKEN.into()),
        gateway: Some(MockGateway {
            prefix: prefix.into(),
            bearer: "gateway-bearer".into(),
        }),
        prefix: None,
    })
    .await;
    let endpoint = cua_spacesd_client::Endpoint::parse(&format!("{}{prefix}", srv.url())).unwrap();
    let opts = ConnectOptions::new(endpoint.clone())
        .token(TOKEN)
        .transport(TransportPreference::GrpcWeb)
        .gateway(Arc::new(StaticBearer("gateway-bearer".into())));
    let env = SpacesdClient::connect(opts).await.unwrap();
    assert_eq!(env.transport(), Transport::GrpcWeb);
    assert_eq!(
        env.run("echo via gateway").await.unwrap().stdout_str(),
        "via gateway\n"
    );
    env.upload("/gw.bin", data(2_500_000, 9), UploadOptions::default())
        .await
        .unwrap();
    assert!(srv.state.observed.upload_chunks.load(Ordering::Relaxed) >= 3);
    assert_eq!(
        srv.state
            .observed
            .write_file_streams
            .load(Ordering::Relaxed),
        0
    );

    // A token-provider closure also works, and a wrong bearer is refused.
    let refreshes = Arc::new(AtomicU64::new(0));
    let counter = refreshes.clone();
    let provider = move |_force: bool| {
        counter.fetch_add(1, Ordering::Relaxed);
        async { Ok::<_, cua_spacesd_client::error::BoxError>("other-bearer".to_string()) }
    };
    let err = SpacesdClient::connect(
        ConnectOptions::new(endpoint)
            .token(TOKEN)
            .transport(TransportPreference::GrpcWeb)
            .gateway(Arc::new(provider)),
    )
    .await
    .unwrap_err();
    assert!(refreshes.load(Ordering::Relaxed) >= 1);
    assert!(
        matches!(
            err,
            Error::SpacesdNotAvailable { .. } | Error::Unauthenticated(_)
        ),
        "{err:?}"
    );
}

#[tokio::test]
async fn not_an_spacesd() {
    let srv = server().await;
    srv.state.refuse_capabilities.store(true, Ordering::Relaxed);
    let err = SpacesdClient::connect(ConnectOptions::parse(&srv.url()).unwrap().token(TOKEN))
        .await
        .unwrap_err();
    match err {
        Error::SpacesdNotAvailable { reason, .. } => {
            assert!(
                reason.contains("gRPC: ") && reason.contains("gRPC-Web: "),
                "{reason}"
            );
            // The server answered: not reported as "still starting".
            assert!(!reason.contains("may still be starting"), "{reason}");
        }
        other => panic!("unexpected {other:?}"),
    }
    // Nothing listening at all.
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let err = SpacesdClient::connect(
        ConnectOptions::parse(&format!("127.0.0.1:{port}"))
            .unwrap()
            .probe_timeout(Duration::from_secs(3)),
    )
    .await
    .unwrap_err();
    match err {
        // One readable line: what happened and what to do, never the
        // Debug dump of the transport error chain.
        Error::SpacesdNotAvailable { reason, .. } => {
            assert!(reason.contains("may still be starting"), "{reason}");
            assert!(!reason.contains("ChannelError"), "{reason}");
            assert!(!reason.contains("source:"), "{reason}");
            assert!(!reason.contains('\n'), "{reason}");
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn keepalive_config_is_accepted() {
    let srv = server().await;
    let env = SpacesdClient::connect(
        ConnectOptions::parse(&srv.url())
            .unwrap()
            .token(TOKEN)
            .keepalive(Keepalive {
                interval: Duration::from_millis(200),
                timeout: Duration::from_millis(500),
            }),
    )
    .await
    .unwrap();
    // Idle across several PING intervals; the connection must stay usable.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(env.run("echo alive").await.unwrap().success());
}

#[tokio::test]
async fn pointer_input_that_reaches_nothing_fails_loudly() {
    let srv = server().await;
    let env = connect_to(&srv.url(), Transport::Native).await;
    env.click(10.0, 10.0).await.unwrap();
    srv.state.pointer_not_moved.store(true, Ordering::Relaxed);
    let err = env.click(10.0, 10.0).await.unwrap_err();
    assert!(
        matches!(&err, Error::DeliveryFailed(d) if d.message.contains("not delivered")),
        "{err:?}"
    );
    // A move to no point (the current position) is not judged.
    env.scroll(0.0, 1.0).await.unwrap();
}

#[tokio::test]
async fn desktop_readiness_follows_the_health_component() {
    let srv = server().await;
    let env = connect_to(&srv.url(), Transport::Native).await;
    // An older spacesd without the component: judged by its displays.
    let r = env.desktop_readiness().await.unwrap();
    assert!(r.ready && !r.reported, "{r:?}");
    *srv.state.desktop_health.lock().unwrap() = Some(pb::ComponentHealth {
        name: cua_spacesd_client::DESKTOP_COMPONENT.into(),
        status: pb::HealthStatus::NotServing as i32,
        detail: "no window manager is running yet".into(),
    });
    let err = env
        .wait_desktop_ready(Duration::from_millis(600))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, Error::DesktopNotReady(m) if m.contains("no window manager")),
        "{err:?}"
    );
    // Becomes ready while waiting.
    let state = srv.state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        if let Some(c) = state.desktop_health.lock().unwrap().as_mut() {
            c.status = pb::HealthStatus::Serving as i32;
            c.detail.clear();
        }
    });
    let r = env
        .wait_desktop_ready(Duration::from_secs(10))
        .await
        .unwrap();
    assert!(r.ready && r.reported, "{r:?}");
    // "No limit" is no overflow.
    let r = env.wait_desktop_ready(Duration::MAX).await.unwrap();
    assert!(r.ready, "{r:?}");
}

/// An agent that predates `run_as` and file metadata would ignore both
/// fields and act as its own user. The client says so instead.
#[tokio::test]
async fn an_older_agent_is_refused_instead_of_ignoring_run_as() {
    let srv = server().await;
    srv.state
        .older_files
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let env = connect_to(&srv.url(), Transport::Native).await;
    let as_alice = FileAccess::user("alice");
    for result in [
        env.stat_with("/tmp/x", false, &as_alice).await.map(|_| ()),
        env.list_dir_with("/tmp", 1, &as_alice).await.map(|_| ()),
        env.make_dir_with("/tmp/d", &as_alice).await.map(|_| ()),
        env.remove_with("/tmp/x", false, &as_alice).await,
        env.move_path("/tmp/x", "/tmp/y", false, false, &as_alice)
            .await
            .map(|_| ()),
        env.upload(
            "/tmp/x",
            Bytes::from_static(b"x"),
            UploadOptions {
                run_as: Some("alice".into()),
                ..Default::default()
            },
        )
        .await
        .map(|_| ()),
        env.upload(
            "/tmp/x",
            Bytes::from_static(b"x"),
            UploadOptions {
                metadata: [("k".to_owned(), "v".to_owned())].into(),
                ..Default::default()
            },
        )
        .await
        .map(|_| ()),
    ] {
        match result.unwrap_err() {
            Error::FeatureUnsupported { feature, details } => {
                assert!(feature.starts_with("fs."), "{feature}");
                assert!(details.message.contains("older spacesd"), "{details}");
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    // Nothing reached the guest.
    assert!(srv.state.file("/tmp/x").is_none());
    // Plain calls are unaffected.
    env.upload(
        "/tmp/ok",
        Bytes::from_static(b"x"),
        UploadOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(env.stat("/tmp/ok").await.unwrap().size, 1);
}

fn set_run_as(srv: &MockServer, mode: Option<&str>, refuse: bool) {
    *srv.state.run_as_mode.lock().unwrap() = mode.map(str::to_owned);
    srv.state
        .switch_refused
        .store(refuse, std::sync::atomic::Ordering::Relaxed);
}

/// An agent that switches users itself (root, or holding CAP_SETUID and
/// CAP_SETGID) is asked once and never wrapped in `sudo`, whatever it
/// answers: its refusal is a real one.
#[tokio::test]
async fn a_native_run_as_agent_is_never_wrapped_in_sudo() {
    for mode in ["root", "capabilities"] {
        let srv = server().await;
        let env = connect_to(&srv.url(), Transport::Native).await;
        set_run_as(&srv, Some(mode), false);
        env.refresh_capabilities().await.unwrap();
        assert!(env.run_as_mode().await.is_native(), "{mode}");
        let h = env
            .spawn(Command::shell("echo hi").user("alice"))
            .await
            .unwrap();
        assert!(!h.via_sudo(), "{mode}");
        assert_eq!(
            srv.state
                .sudo_runs
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );

        // Refused (for example an unknown account the agent cannot map):
        // the refusal comes back, `sudo` is not tried.
        let srv = server().await;
        let env = connect_to(&srv.url(), Transport::Native).await;
        set_run_as(&srv, Some(mode), true);
        env.refresh_capabilities().await.unwrap();
        let err = env
            .spawn(Command::shell("echo hi").user("alice"))
            .await
            .expect_err("refused");
        assert!(matches!(err, Error::PermissionDenied(_)), "{err:?}");
        assert_eq!(
            srv.state
                .sudo_runs
                .load(std::sync::atomic::Ordering::Relaxed),
            0,
            "{mode}"
        );
    }
}

/// An agent that reports no way to switch users is not sent through `sudo`
/// either: the client returns the agent's own explanation.
#[tokio::test]
async fn an_agent_without_run_as_is_refused_without_sudo() {
    let srv = server().await;
    let env = connect_to(&srv.url(), Transport::Native).await;
    set_run_as(&srv, Some("none"), true);
    env.refresh_capabilities().await.unwrap();
    assert_eq!(env.run_as_mode().await, RunAsMode::None);
    let err = env
        .spawn(Command::shell("echo hi").user("alice"))
        .await
        .expect_err("refused");
    assert!(
        matches!(&err, Error::PermissionDenied(d) if d.message.contains("cannot switch")),
        "{err:?}"
    );
    assert_eq!(
        srv.state
            .sudo_runs
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
}

/// Only an agent that says `sudo`, or predates the feature, gets the
/// command wrapped in `sudo -n`.
#[tokio::test]
async fn sudo_is_the_fallback_for_older_and_sudo_agents_only() {
    for mode in [Some("sudo"), None] {
        let srv = server().await;
        let env = connect_to(&srv.url(), Transport::Native).await;
        set_run_as(&srv, mode, true);
        env.refresh_capabilities().await.unwrap();
        let want = if mode.is_some() {
            RunAsMode::Sudo
        } else {
            RunAsMode::Unknown
        };
        assert_eq!(env.run_as_mode().await, want);
        let h = env
            .spawn(Command::shell("echo hi").user("alice"))
            .await
            .unwrap();
        assert!(h.via_sudo(), "{mode:?}");
        assert_eq!(
            srv.state.process_user(h.pid()).as_deref(),
            Some("alice"),
            "{mode:?}"
        );
        assert_eq!(
            srv.state
                .sudo_runs
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }
}

/// A page of `count` runs after `after`, always with another to follow.
fn endless_page(after: &str, count: u64) -> pb::ListAgentRunsResponse {
    let first = after
        .strip_prefix("run-")
        .map_or(0, |n| n.parse::<u64>().unwrap() + 1);
    let runs: Vec<_> = (first..first + count)
        .map(|n| pb::AgentRunRecord {
            run_id: format!("run-{n:08}"),
            ..Default::default()
        })
        .collect();
    let next_run_id = runs.last().unwrap().run_id.clone();
    pb::ListAgentRunsResponse { runs, next_run_id }
}

#[tokio::test]
async fn a_list_of_runs_that_never_ends_is_an_error() {
    let cases: [(AgentRunsPage, u64, &str); 2] = [
        // The cursor always goes up.
        (|after| endless_page(after, 1), 100, "100 pages"),
        // Full pages reach the limit of runs before that of pages.
        (|after| endless_page(after, 1000), 51, "50000 agent runs"),
    ];
    for (page, calls, why) in cases {
        let srv = server().await;
        *srv.state.agent_runs_page.lock().unwrap() = Some(page);
        let env = connect_to(&srv.url(), Transport::Native).await;
        let requests = || srv.state.observed.grpc_requests.load(Ordering::Relaxed);
        let before = requests();
        let error = env.agent_run_records().await.unwrap_err();
        assert!(
            matches!(&error, Error::Protocol(m) if m.contains(why)),
            "{error:?}"
        );
        assert_eq!(requests() - before, calls);
    }
}

#[tokio::test]
async fn a_list_of_runs_may_take_every_page_allowed() {
    let srv = server().await;
    // The mock serves one run a page.
    let runs = endless_page("", 100).runs;
    *srv.state.agent_runs.lock().unwrap() = Some(runs.clone());
    let env = connect_to(&srv.url(), Transport::Native).await;
    assert_eq!(env.agent_run_records().await.unwrap(), Some(runs));
}

#[tokio::test]
async fn download_under_never_leaves_the_folder_or_replaces_a_file() {
    let srv = MockServer::start(MockAuth::default()).await;
    srv.state.put_file("/f", b"guest".to_vec());
    let env = connect_to(&srv.url(), Transport::Native).await;
    let host = tempfile::tempdir().unwrap();
    let root = host.path().join("root");
    let outside = host.path().join("outside");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&outside).unwrap();
    let kind = |e: Error| match e {
        Error::Io(e) => e.kind(),
        other => panic!("unexpected {other:?}"),
    };

    let r = env
        .download_under("/f", &root, "a/b.txt", Default::default())
        .await
        .unwrap();
    assert_eq!(r.sha256, sha(b"guest"));
    let landed = root.join("a").join("b.txt");
    assert_eq!(std::fs::read(&landed).unwrap(), b"guest");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&landed).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // A file already there stays as it is.
    std::fs::write(&landed, b"mine").unwrap();
    let e = env
        .download_under("/f", &root, "a/b.txt", Default::default())
        .await
        .unwrap_err();
    assert_eq!(kind(e), std::io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(&landed).unwrap(), b"mine");

    for bad in [
        r"..\..\Startup\x.bat",
        "../outside/x",
        "/outside/x",
        r"C:\evil.txt",
        "C:evil.txt",
        r"\\server\share\x",
        "CON",
        "a/NUL.txt",
        "COM1",
        "nul\0byte",
        "",
    ] {
        let e = env
            .download_under("/f", &root, bad, Default::default())
            .await
            .unwrap_err();
        assert_eq!(kind(e), std::io::ErrorKind::InvalidInput, "{bad:?}");
    }

    // Neither a linked folder nor a linked file (dangling or not) is
    // written through.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        std::fs::write(outside.join("kept"), b"mine").unwrap();
        symlink(&outside, root.join("dir")).unwrap();
        symlink(outside.join("kept"), root.join("file")).unwrap();
        symlink(outside.join("new"), root.join("dangling")).unwrap();
        for rel in ["dir/x", "file", "dangling"] {
            let e = env
                .download_under("/f", &root, rel, Default::default())
                .await
                .unwrap_err();
            assert_eq!(kind(e), std::io::ErrorKind::AlreadyExists, "{rel}");
        }
        assert_eq!(std::fs::read(outside.join("kept")).unwrap(), b"mine");
    }
    let left = std::fs::read_dir(&outside).unwrap().count();
    assert_eq!(left, usize::from(cfg!(unix)));

    // A failed download leaves nothing behind.
    env.download_under("/nope", &root, "a/c.txt", Default::default())
        .await
        .unwrap_err();
    assert_eq!(std::fs::read_dir(root.join("a")).unwrap().count(), 1);
}

/// A mock's script handler that blocks holds up its own call only, even when
/// the runtime has a single worker.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_blocked_script_handler_leaves_the_mock_serving() {
    let srv = server().await;
    let env = connect_to(&srv.url(), Transport::Native).await;
    let (entered, mut blocked) = tokio::sync::mpsc::unbounded_channel();
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let wait = std::sync::Mutex::new(wait);
    *srv.state.script_handler.lock().unwrap() = Some(Arc::new(move |_, line| {
        if line != "hold" {
            return None;
        }
        let _ = entered.send(());
        // Bounded, so that a mock that is held up fails the test.
        let released = wait.lock().unwrap().recv_timeout(Duration::from_secs(20));
        Some((i32::from(released.is_err()), vec![], vec![]))
    }));
    let held = tokio::spawn({
        let env = env.clone();
        async move { env.run(Command::new("sh").args(["-c", "hold"])).await }
    });
    blocked.recv().await.unwrap();
    assert_eq!(env.run("echo on").await.unwrap().stdout_str(), "on\n");
    let _ = go.send(());
    assert!(held.await.unwrap().unwrap().success());
}
