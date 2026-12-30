// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `FilesystemService` driven in process, with a second one standing in for
//! another user's file helper.

use cua_proto::env::v1::filesystem_service_client::FilesystemServiceClient;
use tokio_stream::StreamExt as _;
use tonic::transport::Channel;

use super::*;
use crate::config::ServerConfig;

fn service(config: ServerConfig) -> FilesystemServiceImpl {
    let ctx = ServerContext::new(config, None);
    FilesystemServiceImpl::new(FsState::new(ctx))
}

/// A client of a `FilesystemService` on a real connection.
pub(crate) async fn served(config: ServerConfig) -> FilesystemServiceClient<Channel> {
    serve(service(config)).await
}

async fn serve(service: FilesystemServiceImpl) -> FilesystemServiceClient<Channel> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(service.into_server())
            .serve_with_incoming(incoming),
    );
    let channel = Channel::from_shared(url).unwrap().connect().await;
    FilesystemServiceClient::new(channel.unwrap())
}

fn parts(dir: &Path) -> usize {
    let entries = std::fs::read_dir(dir).unwrap().flatten();
    entries
        .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
        .count()
}

/// Waits until the writer of `dir` has (or no longer has) a temporary file.
pub(crate) async fn partial_files(dir: &Path, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while parts(dir) != count {
        assert!(Instant::now() < deadline, "never {count} partial files");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(unix)]
fn chunk(data: &[u8]) -> WriteFileRequest {
    WriteFileRequest {
        message: Some(WriteMessage::Data(data.to_vec())),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_write_as_another_user_that_is_cut_off_changes_nothing() {
    let helper = served(ServerConfig::default()).await;
    let agent = service(ServerConfig {
        fs_helper_for_self: true,
        ..Default::default()
    });
    let user = crate::process::spawn::lookup_user(&crate::process::spawn::current_user_name());
    let user = user.unwrap();
    agent.state.runas.install_for_test(&user, helper).await;
    let mut client = serve(agent).await;
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("config.json");
    std::fs::write(&dest, "old").unwrap();
    let header = WriteFileRequest {
        message: Some(WriteMessage::Header(WriteFileHeader {
            path: dest.display().to_string(),
            run_as: user.name.clone(),
            ..Default::default()
        })),
    };

    // Whole, it is published.
    let whole = tokio_stream::iter([header.clone(), chunk(b"new "), chunk(b"content")]);
    let written = client.write_file(whole).await.unwrap().into_inner();
    assert_eq!(written.entry.unwrap().size, 11);
    assert_eq!(std::fs::read(&dest).unwrap(), b"new content");

    // The uploader goes away in the middle.
    let half = tokio_stream::iter([header, chunk(b"half")]).chain(tokio_stream::pending());
    let mut going = client.clone();
    let upload = tokio::spawn(async move { going.write_file(half).await });
    partial_files(dir.path(), 1).await;
    upload.abort();
    partial_files(dir.path(), 0).await;
    assert_eq!(std::fs::read(&dest).unwrap(), b"new content");
}

/// One user's helper that takes long to start (its user database is slow, its
/// `sudo` waits) must not hold up requests for everybody else.
#[cfg(unix)]
#[tokio::test]
async fn a_slow_helper_delays_its_own_user_only() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("helper");
    std::fs::write(&exe, "#!/bin/sh\nexec sleep 30\n").unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let agent = service(ServerConfig {
        fs_helper_for_self: true,
        fs_helper_exe: Some(exe),
        ..Default::default()
    });
    let me = crate::process::spawn::lookup_user(&crate::process::spawn::current_user_name());
    let me = me.unwrap();
    let helper = served(ServerConfig::default()).await;
    agent.state.runas.install_for_test(&me, helper).await;
    let slow = crate::process::spawn::UserInfo {
        name: "slow".into(),
        ..me.clone()
    };
    let state = agent.state.clone();
    let starting = tokio::spawn(async move { state.runas.client_for(&slow).await.map(drop) });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let other = tokio::time::timeout(Duration::from_secs(5), agent.state.runas.client_for(&me));
    assert!(other.await.expect("waited for another user").is_ok());
    assert!(!starting.is_finished());
    starting.abort();
}

#[cfg(unix)]
#[test]
fn a_viewer_is_kept_out_of_a_symlink_to_nothing() {
    let outside = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let grant = crate::auth::ViewerGrant {
        files_root: Some(root.display().to_string()),
        ..Default::default()
    };
    assert!(confine(&grant, root.join("new/file")).is_ok());
    // Opening the link for writing would create the file it names.
    let link = root.join("link");
    std::os::unix::fs::symlink(outside.path().join("created"), &link).unwrap();
    for path in [link.clone(), link.join("below")] {
        let refused = confine(&grant, path).unwrap_err();
        assert_eq!(refused.code(), Code::PermissionDenied);
    }
}

#[tokio::test]
async fn a_chunk_past_every_offset_is_refused() {
    let fs = service(ServerConfig::default());
    let dir = tempfile::tempdir().unwrap();
    let begin = BeginUploadRequest {
        header: Some(WriteFileHeader {
            path: dir.path().join("f").display().to_string(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let upload = fs.begin_upload(Request::new(begin)).await.unwrap();
    let request = UploadChunkRequest {
        upload_id: upload.into_inner().upload_id,
        offset: u64::MAX,
        data: b"lost".to_vec(),
        ..Default::default()
    };
    let refused = fs.upload_chunk(Request::new(request)).await.unwrap_err();
    assert_eq!(refused.code(), Code::FailedPrecondition);
}

#[tokio::test]
async fn a_watch_with_an_endless_keepalive_still_reports() {
    let fs = service(ServerConfig::default());
    let dir = tempfile::tempdir().unwrap();
    let request = WatchDirRequest {
        path: dir.path().display().to_string(),
        keepalive_interval: Some(cua_proto::wkt::Duration {
            seconds: i64::MAX,
            nanos: 0,
        }),
        ..Default::default()
    };
    let mut events = fs.watch_dir(Request::new(request)).await.unwrap();
    let events = events.get_mut();
    let started = events.next().await.unwrap().unwrap().message;
    assert!(matches!(started, Some(WatchMessageProto::Started(_))));
    std::fs::write(dir.path().join("f"), "x").unwrap();
    let event = tokio::time::timeout(Duration::from_secs(20), events.next());
    let event = event.await.unwrap().expect("the watch ended").unwrap();
    assert!(matches!(event.message, Some(WatchMessageProto::Event(_))));
}

/// Opening a named pipe waits for its other end, for ever, on a thread of a
/// pool that every file request shares.
#[cfg(unix)]
#[tokio::test]
async fn a_named_pipe_is_refused_and_not_waited_for() {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let fs = service(ServerConfig::default());
    let dir = tempfile::tempdir().unwrap();
    let pipe = dir.path().join("pipe");
    let name = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
    // SAFETY: a valid C string.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let read = ReadFileRequest {
        path: pipe.display().to_string(),
        ..Default::default()
    };
    let wait = Duration::from_secs(5);
    let read = tokio::time::timeout(wait, fs.read_file(Request::new(read))).await;
    let append = WriteTarget::new(pipe.clone(), WriteMode::Append, 0, false);
    let append = tokio::time::timeout(wait, AtomicWriter::create(append)).await;
    // Lets go of whatever does wait, so that the test ends either way.
    let _both_ends = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&pipe);
    assert!(read.expect("reading waited").is_err());
    assert!(append.expect("appending waited").is_err());
}

/// A watch or a long transfer as another user is a call to that user's helper:
/// stopping the helper would cut it off.
#[cfg(unix)]
#[tokio::test]
async fn a_helper_with_a_stream_open_is_not_idle() {
    let agent = service(ServerConfig {
        fs_helper_for_self: true,
        ..Default::default()
    });
    let user = crate::process::spawn::lookup_user(&crate::process::spawn::current_user_name());
    let user = user.unwrap();
    let helper = served(ServerConfig::default()).await;
    let runas = &agent.state.runas;
    runas.install_for_test(&user, helper).await;
    let dir = tempfile::tempdir().unwrap();
    let request = WatchDirRequest {
        path: dir.path().display().to_string(),
        run_as: user.name.clone(),
        ..Default::default()
    };
    let events = agent.watch_dir(Request::new(request)).await.unwrap();
    assert!(
        runas.survives_sweep_for_test(&user).await,
        "the helper was stopped under a watch"
    );
    drop(events);
    assert!(!runas.survives_sweep_for_test(&user).await);
}

fn upload_to(path: &Path) -> Request<BeginUploadRequest> {
    Request::new(BeginUploadRequest {
        upload_id: "same".into(),
        header: Some(WriteFileHeader {
            path: path.display().to_string(),
            ..Default::default()
        }),
        ..Default::default()
    })
}

/// A client that gave up on its first `BeginUpload` and repeated it.
#[tokio::test]
async fn an_upload_begun_twice_at_once_keeps_its_bytes() {
    let fs = service(ServerConfig::default());
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("f");
    let mut slow = fs.begin_upload(upload_to(&dest));
    // Past the lookup, creating its file.
    assert!(futures_util::poll!(&mut slow).is_pending());
    fs.begin_upload(upload_to(&dest)).await.unwrap();
    let chunk = |offset, data: &[u8]| {
        Request::new(UploadChunkRequest {
            upload_id: "same".into(),
            offset,
            data: data.to_vec(),
            ..Default::default()
        })
    };
    fs.upload_chunk(chunk(0, b"first ")).await.unwrap();
    let begun = slow.await.unwrap().into_inner();
    assert_eq!(begun.received_bytes, 6);
    fs.upload_chunk(chunk(6, b"second")).await.unwrap();
    let commit = CommitUploadRequest {
        upload_id: "same".into(),
        ..Default::default()
    };
    fs.commit_upload(Request::new(commit)).await.unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), b"first second");
    assert_eq!(parts(dir.path()), 0);
}

/// A write to a file system that hangs holds its upload for as long.
#[tokio::test]
async fn an_upload_that_is_stuck_does_not_stop_the_sweep() {
    let fs = service(ServerConfig::default());
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("f");
    fs.begin_upload(upload_to(&dest)).await.unwrap();
    let upload = fs.state.upload("same").unwrap();
    let _writing = upload.lock().await;
    tokio::time::timeout(Duration::from_secs(5), fs.state.sweep())
        .await
        .expect("the sweep waits for the upload");
}

/// With one worker, filesystem work on it would stop the whole server: the
/// path can be on the Cua Volume, which this runtime serves.
#[tokio::test]
async fn directories_and_watches_leave_the_worker_free() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let path = root.display().to_string();
    let fs = service(ServerConfig {
        force_poll_watcher: true,
        ..Default::default()
    });
    offworker::testing::this_is_a_worker();
    let made = fs.make_dir(Request::new(MakeDirRequest {
        path: path.clone(),
        ..Default::default()
    }));
    assert!(!made.await.unwrap().into_inner().created);
    let created = fs.create_watcher(Request::new(CreateWatcherRequest {
        path: path.clone(),
        recursive: true,
        ..Default::default()
    }));
    created.await.unwrap();
    let watched = fs.watch_dir(Request::new(WatchDirRequest {
        path: path.clone(),
        recursive: true,
        ..Default::default()
    }));
    watched.await.unwrap();
    // A viewer's path is resolved on the filesystem.
    let mut request = Request::new(StatRequest {
        path,
        ..Default::default()
    });
    let grant = crate::auth::ViewerGrant {
        files_root: Some(root.display().to_string()),
        ..Default::default()
    };
    request
        .extensions_mut()
        .insert(crate::auth::CallerIdentity {
            viewer: Some(Arc::new(grant)),
            ..Default::default()
        });
    fs.stat(request).await.unwrap();
}

/// Arming a watch walks the tree; other requests go on meanwhile.
#[tokio::test]
async fn arming_a_watch_on_a_large_tree_holds_up_nobody() {
    let dir = tempfile::tempdir().unwrap();
    for d in 0..100 {
        let sub = dir.path().join(d.to_string());
        std::fs::create_dir(&sub).unwrap();
        for f in 0..200 {
            std::fs::write(sub.join(f.to_string()), b"").unwrap();
        }
    }
    let fs = service(ServerConfig {
        force_poll_watcher: true,
        ..Default::default()
    });
    let others = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ran = others.clone();
    let other = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(1)).await;
            ran.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });
    tokio::task::yield_now().await;
    let before = others.load(std::sync::atomic::Ordering::SeqCst);
    let started = Instant::now();
    fs.create_watcher(Request::new(CreateWatcherRequest {
        path: dir.path().display().to_string(),
        recursive: true,
        ..Default::default()
    }))
    .await
    .unwrap();
    let ran = others.load(std::sync::atomic::Ordering::SeqCst) - before;
    other.abort();
    assert!(ran >= 5, "{ran} turns in {:?}", started.elapsed());
}

#[tokio::test]
async fn a_file_with_the_longest_name_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("n".repeat(255));
    let target = write::WriteTarget::new(dest.clone(), WriteMode::Overwrite, 0, false);
    let mut writer = write::AtomicWriter::create(target).await.unwrap();
    writer.write(b"content").await.unwrap();
    writer.finish(0, "").await.unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), b"content");
    assert_eq!(parts(dir.path()), 0);
}
