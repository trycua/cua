//! `SpacesdProcess` input and `SpacesdDownload` against the in-process mock
//! spacesd (which orders input as the guest does): no byte is lost, reordered
//! or passed off as delivered. No host effects.

use std::sync::Arc;

use cua_sdk::{Cua, CuaConfig, CuaError, ProcessEventKind, SpacesdCommand, SpacesdProcess};
use cua_spacesd_client::testing::MockServer;

fn cua(dir: &tempfile::TempDir) -> Arc<Cua> {
    Cua::embedded(CuaConfig {
        state_dir: Some(dir.path().join("sandboxes").display().to_string()),
        spaces_home: Some(dir.path().join("cua").display().to_string()),
        ..Default::default()
    })
    .unwrap()
}

async fn cat(c: &Cua, server: &MockServer) -> Arc<SpacesdProcess> {
    c.spacesd(server.url(), None)
        .await
        .unwrap()
        .spawn(SpacesdCommand {
            program: "cat".into(),
            args: vec![],
            env: Default::default(),
            cwd: None,
            user: None,
            timeout_ms: None,
            tag: None,
            stdin: true,
            pty: None,
            request_id: None,
            epoch: None,
            scrollback_bytes: None,
            kill_on_disconnect: false,
        })
        .await
        .unwrap()
}

/// What the process printed until it ended.
async fn output(p: &SpacesdProcess) -> String {
    let mut out = Vec::new();
    while let Some(e) = p.next_event().await.unwrap() {
        if e.kind == ProcessEventKind::Stdout {
            out.extend(e.data);
        }
    }
    String::from_utf8(out).unwrap()
}

/// Writes that overlap arrive whole and in the order of the calls.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlapping_writes_arrive_whole_and_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(Default::default()).await;
    let p = cat(&cua(&dir), &server).await;
    let lines: Vec<String> = (0..300).map(|i| format!("line {i}\n")).collect();
    let writes = lines.iter().map(|l| p.write_stdin(l.clone().into_bytes()));
    for r in futures_util::future::join_all(writes).await {
        r.unwrap();
    }
    p.close_stdin().await.unwrap();
    assert_eq!(output(&p).await, lines.concat());
}

/// A write that fails costs that write only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_write_does_not_break_the_next_one() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(Default::default()).await;
    let p = cat(&cua(&dir), &server).await;
    p.write_stdin(b"one ".to_vec()).await.unwrap();
    // Over the largest message there is.
    let huge = vec![b'x'; cua_spacesd_client::MAX_MESSAGE_BYTES + 1];
    p.write_stdin(huge).await.unwrap_err();
    p.write_stdin(b"two ".to_vec()).await.unwrap();
    p.write_stdin(b"three".to_vec()).await.unwrap();
    p.close_stdin().await.unwrap();
    assert_eq!(output(&p).await, "one two three");
}

/// A range is the slice of the whole file, however the guest's file answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_download_range_is_a_slice_of_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(Default::default()).await;
    let file: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
    server.state.put_file("/plain", file.clone());
    server.state.put_file("/empty", Vec::new());
    server.state.put_kernel_file("/sysctl", file.clone(), false);
    server.state.put_kernel_file("/pipe", file.clone(), true);
    let client = cua(&dir).spacesd(server.url(), None).await.unwrap();

    for (path, whole) in [
        ("/plain", &file[..]),
        ("/empty", &[]),
        ("/sysctl", &file),
        ("/pipe", &file),
    ] {
        for offset in [
            0,
            1,
            999,
            1000,
            1001,
            1 << 50,
            i64::MAX as u64 + 1,
            u64::MAX,
        ] {
            for length in [None, Some(0), Some(1), Some(7), Some(1000), Some(u64::MAX)] {
                let start = offset.min(whole.len() as u64);
                let end = start.saturating_add(length.unwrap_or(u64::MAX));
                let want = &whole[start as usize..end.min(whole.len() as u64) as usize];
                let got = client
                    .download_range(path.into(), offset, length, None)
                    .await
                    .unwrap();
                assert_eq!(got, want, "{path} {offset} {length:?}");
            }
        }
    }
    // A file put again is a plain one.
    server.state.put_file("/pipe", vec![7; 3]);
    let got = client.download_range("/pipe".into(), 1, None, None).await;
    assert_eq!(got.unwrap(), [7, 7]);
    for length in [None, Some(0), Some(5)] {
        for offset in [0, 5, u64::MAX] {
            let missing = client
                .download_range("/missing".into(), offset, length, None)
                .await;
            assert!(matches!(missing, Err(CuaError::NotFound(_))), "{missing:?}");
        }
    }
}

/// `None` says the whole file arrived: a cancelled download never says it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_download_does_not_read_as_a_whole_file() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(Default::default()).await;
    let file: Vec<u8> = (0..1_000_000u32).map(|i| i as u8).collect();
    server.state.put_file("/data/big", file.clone());
    let client = cua(&dir).spacesd(server.url(), None).await.unwrap();

    let d = client
        .open_download("/data/big".into(), Some(1024), None)
        .await
        .unwrap();
    assert!(d.next_chunk().await.unwrap().is_some());
    d.cancel();
    let end = loop {
        match d.next_chunk().await {
            Ok(Some(_)) => {}
            end => break end,
        }
    };
    assert!(matches!(end, Err(CuaError::Closed(_))), "{end:?}");

    let d = client
        .open_download("/data/big".into(), Some(1024), None)
        .await
        .unwrap();
    let mut whole = Vec::new();
    while let Some(chunk) = d.next_chunk().await.unwrap() {
        whole.extend(chunk);
    }
    assert_eq!(whole, file);
    assert_eq!(d.next_chunk().await.unwrap(), None);
}
