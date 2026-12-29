//! Screen recording against an `ffmpeg` that misbehaves. Unix only: the
//! `ffmpeg` is a shell script.
#![cfg(unix)]

use cua_spacesd_client::{
    ConnectOptions, RecordOptions, SpacesdClient,
    testing::{MockAuth, MockServer},
};
use std::{os::unix::fs::PermissionsExt as _, path::Path, time::Duration};

/// Runs the ignored test `name` of this file with `script` as `ffmpeg`.
async fn with_ffmpeg(name: &str, dir: &Path, script: &str) {
    let ffmpeg = dir.join("ffmpeg");
    std::fs::write(&ffmpeg, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();
    let status = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--ignored"])
        .env("CUA_FFMPEG", &ffmpeg)
        .env("RECORD_TEST_DIR", dir)
        .kill_on_drop(true)
        .status();
    let status = tokio::time::timeout(Duration::from_secs(40), status).await;
    assert!(status.expect("it never ended").unwrap().success());
}

async fn record() -> (MockServer, cua_spacesd_client::ScreenRecording) {
    let srv = MockServer::start(MockAuth::default()).await;
    let opts = ConnectOptions::parse(&srv.url()).unwrap();
    let env = SpacesdClient::connect(opts).await.unwrap();
    let dir = std::env::var_os("RECORD_TEST_DIR").unwrap();
    let out = Path::new(&dir).join("out.mp4");
    let recording = env.record_screen(RecordOptions::new(out)).await.unwrap();
    (srv, recording)
}

#[tokio::test]
async fn an_ffmpeg_with_much_to_say_does_not_block_the_recording() {
    let dir = tempfile::tempdir().unwrap();
    // More than a pipe holds, before it reads a frame.
    let script =
        "head -c 1000000 /dev/zero | tr '\\0' 'x' >&2; echo the end >&2; cat >/dev/null; exit 1";
    with_ffmpeg("stops_with_ffmpegs_last_words", dir.path(), script).await;
}

#[tokio::test]
#[ignore = "run by an_ffmpeg_with_much_to_say_does_not_block_the_recording"]
async fn stops_with_ffmpegs_last_words() {
    let (_srv, recording) = record().await;
    let stopped = tokio::time::timeout(Duration::from_secs(15), recording.stop()).await;
    let error = stopped.expect("stop never ended").unwrap_err().to_string();
    assert!(error.contains("the end"), "{error}");
    assert!(error.len() < 20_000, "{} bytes", error.len());
}

#[tokio::test]
async fn a_dropped_recording_ends() {
    let dir = tempfile::tempdir().unwrap();
    let script = "cat >/dev/null; : >\"$RECORD_TEST_DIR/ended\"";
    with_ffmpeg("ends_when_dropped", dir.path(), script).await;
}

#[tokio::test]
#[ignore = "run by a_dropped_recording_ends"]
async fn ends_when_dropped() {
    let (_srv, recording) = record().await;
    drop(recording);
    let ended = Path::new(&std::env::var_os("RECORD_TEST_DIR").unwrap()).join("ended");
    for _ in 0..100 {
        if ended.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the dropped recording goes on");
}
