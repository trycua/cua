//! `cua skills record` and `cua cloud --token-stdin` when the recording, the
//! answers or the token they need do not arrive as they should.
#![cfg(unix)]

mod common;
use common::Home;
use futures_util::SinkExt;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

type Viewer =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A home where `ffmpeg` exists and extracts nothing.
fn home() -> Home {
    let mut h = Home::new();
    let bin = h.dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let noop = ["/usr/bin/true", "/bin/true"]
        .into_iter()
        .find(|p| std::path::Path::new(p).exists())
        .unwrap();
    std::os::unix::fs::symlink(noop, bin.join("ffmpeg")).unwrap();
    h.set("PATH", bin.display().to_string())
        .set("ANTHROPIC_API_KEY", "test-key");
    h
}

/// Starts `cua skills record <flags>` with nothing on stdin and connects to it
/// as the viewer.
async fn record(h: &Home, flags: &[&str]) -> (tokio::process::Child, Viewer) {
    let record = ["skills", "record", "--viewer-url", "https://viewer.test/"];
    let mut child = h.spawn(&[&record[..], flags].concat());
    drop(child.stdin.take());
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let viewer = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let line = lines.next_line().await.unwrap().expect("a viewer line");
            if let Some(u) = line.strip_prefix("Viewer: ") {
                return url::Url::parse(u).unwrap();
            }
        }
    })
    .await
    .unwrap();
    // Keep reading, so the command never writes into a closed pipe.
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    let url = url::form_urlencoded::parse(viewer.fragment().unwrap().as_bytes())
        .find(|(k, _)| k == "record_url")
        .unwrap()
        .1
        .into_owned();
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("origin", "https://viewer.test".parse().unwrap());
    let (ws, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    (child, ws)
}

/// A recording of one click.
fn recording() -> Vec<u8> {
    let json = br#"{"events": [{"type": "click", "timestamp": 300}], "metadata": {}}"#;
    let mut data = (json.len() as u32).to_be_bytes().to_vec();
    data.extend(json);
    data.extend(b"not really a video");
    data
}

/// Whether the command succeeded, and the start of its stderr. It must end on
/// its own.
async fn finish(mut child: tokio::process::Child) -> (bool, String) {
    tokio::time::timeout(Duration::from_secs(20), async {
        let mut text = Vec::new();
        let mut stderr = child.stderr.take().unwrap().take(1 << 20);
        stderr.read_to_end(&mut text).await.unwrap();
        drop(stderr);
        let ok = child.wait().await.unwrap().success();
        (ok, String::from_utf8_lossy(&text).into())
    })
    .await
    .expect("the command ends")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recording_cut_off_midway_is_not_saved_as_a_skill() {
    let h = home();
    let (child, mut ws) = record(&h, &["--name", "demo", "--description", "Click"]).await;
    ws.send(Message::Binary(recording().into())).await.unwrap();
    // The connection is lost: no WebSocket close.
    drop(ws);
    let (ok, stderr) = finish(child).await;
    assert!(!ok && stderr.contains("disconnected"), "{stderr}");
    assert!(!h.cua_home().join("skills/demo").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn record_does_not_ask_forever_when_stdin_has_ended() {
    let h = home();
    for (given, missing) in [
        (["--description", "Click"], "--name"),
        (["--name", "demo"], "--description"),
    ] {
        let (child, mut ws) = record(&h, &given).await;
        ws.send(Message::Binary(recording().into())).await.unwrap();
        ws.close(None).await.unwrap();
        let (ok, stderr) = finish(child).await;
        let start: String = stderr.chars().take(500).collect();
        assert!(!ok && start.contains(missing), "{start}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_description_of_several_lines_stays_one_front_matter_value() {
    let h = home();
    let description = "\nClick OK\n---\nin the dialog";
    let (child, mut ws) = record(&h, &["--name", "demo", "--description", description]).await;
    ws.send(Message::Binary(recording().into())).await.unwrap();
    ws.close(None).await.unwrap();
    let (ok, stderr) = finish(child).await;
    assert!(ok, "{stderr}");
    let listed = h.run(&["--json", "skills", "ls"]).await.ok().json();
    assert_eq!(
        listed[0]["description"], "Click OK --- in the dialog",
        "{listed}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stdin_token_that_cannot_be_read_ends_the_command() {
    let h = Home::new();
    for (stdin, error) in [
        (&b"\n"[..], "no API token on stdin"),
        (&b"\xff\n"[..], "valid UTF-8"),
    ] {
        let mut child = h.spawn(&["cloud", "test", "hetzner", "--token-stdin"]);
        let mut pipe = child.stdin.take().unwrap();
        pipe.write_all(stdin).await.unwrap();
        drop(pipe);
        let (ok, stderr) = finish(child).await;
        assert!(!ok && stderr.contains(error), "{stderr}");
    }
}
