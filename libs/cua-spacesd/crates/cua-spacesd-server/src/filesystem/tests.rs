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

/// Arming a watch walks the tree, which can take long; other requests go on
/// meanwhile, on the only worker there is.
#[tokio::test]
async fn arming_a_watch_holds_up_nobody() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().display().to_string();
    let fs = service(ServerConfig {
        force_poll_watcher: true,
        ..Default::default()
    });
    let limit = Duration::from_secs(30);

    let other = offworker::testing::runs_while_arming(dir.path());
    fs.create_watcher(Request::new(CreateWatcherRequest {
        path: path.clone(),
        recursive: true,
        ..Default::default()
    }))
    .await
    .unwrap();
    tokio::time::timeout(limit, other).await.unwrap().unwrap();

    let other = offworker::testing::runs_while_arming(dir.path());
    let watched = fs.watch_dir(Request::new(WatchDirRequest {
        path,
        recursive: true,
        ..Default::default()
    }));
    watched.await.unwrap();
    tokio::time::timeout(limit, other).await.unwrap().unwrap();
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

/// Every entry of a listing fetched `take` at a time, each page from the
/// token of the one before, with the number of entries on each page.
#[cfg(unix)]
fn pages(root: &Path, depth: u32, hidden: bool, take: usize) -> (Vec<EntryInfo>, Vec<usize>) {
    let (mut all, mut sizes) = (Vec::new(), Vec::new());
    let mut after = ListPosition::default();
    loop {
        let (entries, end) =
            list_dir_blocking(root, depth, hidden, &after, take, xattr::DEFAULT_NAMESPACE).unwrap();
        sizes.push(entries.len());
        all.extend(entries);
        match end {
            Some(end) => after = ListPosition::parse(&end.token()).unwrap(),
            None => return (all, sizes),
        }
    }
}

/// The listing as it is documented, built without pages: depth first, a
/// directory before what it holds, each level in byte order.
#[cfg(unix)]
fn whole_listing(dir: &Path, depth: u32, hidden: bool, out: &mut Vec<EntryInfo>) {
    let Ok(children) = std::fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<_> = children.map(|c| c.unwrap().path()).collect();
    children.sort();
    for path in children {
        let dot = path.file_name().unwrap().to_string_lossy().starts_with('.');
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if dot && !hidden {
            continue;
        }
        out.push(entry_info_with_metadata(
            &path,
            &meta,
            xattr::DEFAULT_NAMESPACE,
            false,
        ));
        if meta.is_dir() && depth > 1 {
            whole_listing(&path, depth - 1, hidden, out);
        }
    }
}

#[cfg(unix)]
#[test]
fn pages_of_any_size_add_up_to_the_whole_listing() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // As text, `a-` and `a.x` sort before `a/b`; as names, after `a`.
    for made in [
        "a/b/c/d",
        "a/empty",
        "a-",
        ".git/refs",
        "closed",
        "names",
        "z/.h",
    ] {
        std::fs::create_dir_all(root.join(made)).unwrap();
    }
    for file in [
        "a.x",
        "a/b.txt",
        "a/b/c/d/deep",
        "a/b/z",
        "a-/1",
        ".git/HEAD",
        ".env",
        "closed/in",
        "names/in",
        "z/.h/x",
        "Upper",
        "caf\u{e9}",
        "with space",
        "zz",
    ] {
        std::fs::write(root.join(file), file).unwrap();
    }
    // Linux only: APFS takes no name that is not UTF-8.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let raw = root.join(std::ffi::OsStr::from_bytes(b"raw\xff\xfe"));
        std::fs::create_dir(&raw).unwrap();
        std::fs::write(raw.join("inside"), "x").unwrap();
    }
    std::os::unix::fs::symlink("a", root.join("link")).unwrap();
    std::os::unix::fs::symlink("nowhere", root.join("z/broken")).unwrap();
    // One cannot be read; the other names its files but not what they are.
    for (name, mode) in [("closed", 0o000), ("names", 0o400)] {
        std::fs::set_permissions(root.join(name), PermissionsExt::from_mode(mode)).unwrap();
    }
    for depth in [1, 2, 3, 64] {
        for hidden in [false, true] {
            let mut expected = Vec::new();
            whole_listing(root, depth, hidden, &mut expected);
            for take in 1..=expected.len() + 1 {
                let (entries, sizes) = pages(root, depth, hidden, take);
                assert_eq!(entries, expected, "depth {depth}, {take} at a time");
                let full: Vec<_> = expected.chunks(take).map(<[_]>::len).collect();
                assert_eq!(sizes, full, "depth {depth}, {take} at a time");
            }
        }
    }
    for name in ["closed", "names"] {
        std::fs::set_permissions(root.join(name), PermissionsExt::from_mode(0o700)).unwrap();
    }
}

/// What is added or removed before the place a page ended neither repeats
/// nor hides the entries after it.
#[cfg(unix)]
#[test]
fn a_page_goes_on_where_the_last_one_ended_in_a_changed_tree() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for name in ["b/1", "b/2", "b/3", "c/1", "d"] {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, name).unwrap();
    }
    let list = |after: &ListPosition, take| {
        let (entries, end) =
            list_dir_blocking(root, 9, true, after, take, xattr::DEFAULT_NAMESPACE).unwrap();
        let names = entries.iter().map(|entry| {
            let path = Path::new(&entry.path).strip_prefix(root).unwrap();
            path.display().to_string()
        });
        (names.collect::<Vec<_>>(), end)
    };
    let (first, end) = list(&ListPosition::default(), 3);
    assert_eq!(first, ["b", "b/1", "b/2"]);
    let end = end.unwrap();
    std::fs::write(root.join("a"), "new").unwrap();
    std::fs::remove_file(root.join("b/2")).unwrap();
    assert_eq!(list(&end, 9).0, ["b/3", "c", "c/1", "d"]);
    std::fs::remove_dir_all(root.join("b")).unwrap();
    assert_eq!(list(&end, 9).0, ["c", "c/1", "d"]);
}

#[test]
fn a_list_position_survives_its_token_and_nothing_else_is_one() {
    for names in [&[&b"a"[..]][..], &[b"a", b"b c", b"\xff\n"]] {
        let position = ListPosition(names.iter().map(|name| name.to_vec()).collect());
        assert_eq!(ListPosition::parse(&position.token()), Some(position));
    }
    for token in ["1000", "0", "a", "L2E=", "../..", "YQ"] {
        assert_eq!(ListPosition::parse(token), None, "{token}");
    }
}

#[cfg(unix)]
async fn make_dir_with_parents(path: &Path, mode: u32) -> Result<MakeDirResponse, Status> {
    service(ServerConfig::default())
        .make_dir(Request::new(MakeDirRequest {
            path: path.display().to_string(),
            parents: true,
            mode,
            ..Default::default()
        }))
        .await
        .map(Response::into_inner)
}

#[cfg(unix)]
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

/// A private directory does not lock others out of the parents made for it.
#[cfg(unix)]
#[tokio::test]
async fn the_mode_of_a_new_directory_is_not_given_to_its_new_parents() {
    let dir = tempfile::tempdir().unwrap();
    // What a directory made with the default mode gets under this umask.
    let usual = dir.path().join("usual");
    make_dir_with_parents(&usual, 0).await.unwrap();

    let secrets = dir.path().join("srv/app/secrets");
    let made = make_dir_with_parents(&secrets, 0o700).await.unwrap();
    assert!(made.created);
    assert_eq!(made.entry.unwrap().mode, 0o700);
    assert_eq!(mode_of(&secrets), 0o700);
    for parent in ["srv", "srv/app"] {
        let parent = dir.path().join(parent);
        assert_eq!(mode_of(&parent), mode_of(&usual), "{}", parent.display());
    }
}

/// A mode without write permission is for the directory itself: its parents
/// must still take the next level.
#[cfg(unix)]
#[tokio::test]
async fn a_read_only_directory_can_be_made_with_its_parents() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data/v1/frozen");
    let made = make_dir_with_parents(&path, 0o500).await.unwrap();
    assert!(made.created);
    assert_eq!(mode_of(&path), 0o500);
    assert!(!make_dir_with_parents(&path, 0o500).await.unwrap().created);
}
