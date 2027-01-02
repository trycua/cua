// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use std::{sync::Arc, time::Duration};

#[tokio::test]
async fn cancelled_partial_reads_resume_and_incomplete_commands_never_run() {
    let (mut tx, rx) = tokio::io::duplex(100);
    let mut input = Lines::new(BufReader::new(rx), 8);
    tx.write_all(b"par").await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(10), input.next())
            .await
            .is_err()
    );
    tx.write_all(b"tial\nok\n12345678").await.unwrap();
    assert_eq!(input.next().await.unwrap().unwrap(), b"partial\n");
    assert_eq!(input.next().await.unwrap().unwrap(), b"ok\n");
    assert!(input.next().await.is_err());
    let mut input = Lines::new(&b"{}"[..], 8);
    assert!(input.next().await.is_err());
    assert!(line(&json!("12345"), 7).is_err());
}

#[tokio::test]
async fn a_line_over_the_limit_is_skipped_whole() {
    // The second line fills the buffer several times before it ends.
    let sent = b"first\n12345678901234567890123\n1234567\n12345678\nlast\n";
    let mut input = Lines::new(&sent[..], 8);
    for expected in [
        Input::Line(b"first\n".into()),
        Input::TooLong,
        Input::Line(b"1234567\n".into()),
        Input::TooLong,
        Input::Line(b"last\n".into()),
    ] {
        assert_eq!(input.next_input().await.unwrap(), Some(expected));
    }
    assert_eq!(input.next_input().await.unwrap(), None);

    // It is reported before it ends, and a cancelled read resumes inside it.
    let (mut tx, rx) = tokio::io::duplex(100);
    let mut input = Lines::new(BufReader::new(rx), 8);
    tx.write_all(b"123456789").await.unwrap();
    assert_eq!(input.next_input().await.unwrap(), Some(Input::TooLong));
    let rest = tokio::time::timeout(Duration::from_millis(10), input.next_input());
    assert!(rest.await.is_err());
    tx.write_all(b"0\nok\n").await.unwrap();
    let next = input.next_input().await.unwrap();
    assert_eq!(next, Some(Input::Line(b"ok\n".into())));
}

#[test]
fn malformed_or_duplicate_commands_neither_initialize_nor_interrupt_the_actor() {
    let mut commands = Commands::default();
    let mut dispatch = |req, id| commands.admit(serde_json::from_value(req).unwrap(), id);
    let active = json!(3);
    for id in [
        json!([]),
        json!({}),
        json!(true),
        json!(2.5),
        active.clone(),
    ] {
        for method in ["initialize", "stop"] {
            let req = json!({"id":id,"method":method,"jsonrpc":"2.0"});
            assert!(matches!(
                dispatch(req, Some(&active)),
                Err(Response {
                    id: Value::Null,
                    ..
                })
            ));
        }
    }
    assert!(dispatch(json!({"id":1,"method":"initialize","jsonrpc":"1.0"}), None).is_err());
    assert!(dispatch(json!({"id":2,"method":"ping","jsonrpc":"2.0"}), None).is_err());
    assert!(matches!(
        dispatch(
            json!({"jsonrpc":"1.0","method":"notifications/cancelled",
            "params":{"requestId":3}}),
            Some(&active)
        ),
        Ok(Dispatch::Ignore)
    ));
}

#[test]
fn commands_distinguish_ids_stop_and_cancel_without_a_backlog() {
    let mut commands = Commands::default();
    let mut dispatch = |req, id| commands.admit(serde_json::from_value(req).unwrap(), id);
    let req = |id: u32, method: &str| json!({"id":id, "method":method, "jsonrpc":"2.0"});
    assert!(dispatch(req(1, "ping"), None).is_err());
    assert!(matches!(
        dispatch(req(0, "initialize"), None),
        Ok(Dispatch::Request(_))
    ));
    let first = json!(1);
    assert!(dispatch(req(1, "stop"), Some(&first)).is_err());
    assert!(matches!(
        dispatch(req(2, "ping"), Some(&first)),
        Ok(Dispatch::Request(_))
    ));
    assert!(matches!(
        dispatch(req(3, "stop"), Some(&first)),
        Ok(Dispatch::Stop(_))
    ));
    let cancel =
        |id| json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":id}});
    assert!(matches!(
        dispatch(cancel(2), Some(&first)),
        Ok(Dispatch::Ignore)
    ));
    assert!(matches!(
        dispatch(cancel(1), Some(&first)),
        Ok(Dispatch::Cancel)
    ));
}

#[test]
fn one_sequence_for_replies_and_pushes() {
    let mut encoder = Sequence::default();
    let mut decoder = Sequence::default();
    let a = encoder
        .encode(Message::Focus {
            epoch: TargetEpoch(2),
            window: Some(3),
        })
        .unwrap();
    let b = encoder.encode(Message::Reply(json!({"id":2}))).unwrap();
    assert!(decoder.decode(&b).is_err());
    assert_eq!(decoder.decode(&a).unwrap().seq, 1);
    assert!(decoder.decode(&a).is_err());
    assert_eq!(decoder.decode(&b).unwrap().seq, 2);
}

fn publish(writer: &mut FrameWriter, bytes: &[u8]) -> Frame {
    writer
        .publish(bytes, 1920, 1080, PixelFormat::Jpeg, TargetEpoch(17))
        .unwrap()
}

#[test]
fn reader_checks_all_descriptor_fields_and_generations() {
    let mut writer = FrameWriter::new().unwrap();
    let reader = writer.reader().unwrap();
    let mut dst = vec![];
    let first = publish(&mut writer, b"not eight bytes");
    assert!(reader.copy_into(first, &mut dst).unwrap());
    assert_eq!(dst, b"not eight bytes");
    for bad in [
        Frame {
            slot: u32::MAX,
            ..first
        },
        Frame { offset: 1, ..first },
        Frame {
            frame_seq: 0,
            ..first
        },
        Frame {
            len: u32::MAX,
            ..first
        },
        Frame {
            pixel_format: PixelFormat::Bgra,
            ..first
        },
        Frame {
            width: u32::MAX,
            height: u32::MAX,
            pixel_format: PixelFormat::Bgra,
            ..first
        },
    ] {
        assert!(reader.copy_into(bad, &mut dst).is_err());
        assert!(dst.is_empty());
    }
    for bad in [
        Frame {
            epoch: TargetEpoch(18),
            ..first
        },
        Frame { width: 42, ..first },
        Frame {
            pixel_format: PixelFormat::Png,
            ..first
        },
        Frame { len: 12, ..first },
    ] {
        assert!(!reader.copy_into(bad, &mut dst).unwrap());
        assert!(dst.is_empty());
    }
    let second = publish(&mut writer, b"second");
    for _ in 2..SLOTS {
        publish(&mut writer, b"more");
    }
    assert!(reader.copy_into(first, &mut dst).unwrap());
    let next = publish(&mut writer, b"new");
    assert_eq!(next.slot, first.slot);
    assert!(!reader.copy_into(first, &mut dst).unwrap());
    assert!(dst.is_empty());
    assert!(reader.copy_into(second, &mut dst).unwrap());
    assert_eq!(dst, b"second");
    assert!(reader.copy_into(next, &mut dst).unwrap());
    assert_eq!(dst, b"new");
    assert!(writer
        .publish(&[], 1, 1, PixelFormat::Png, TargetEpoch(2))
        .is_err());
    assert!(writer
        .publish(&[0; 3], 1, 1, PixelFormat::Bgra, TargetEpoch(2))
        .is_err());
}

#[test]
fn full_hd_bgra_fits_and_failed_publications_do_not_advance_the_ring() {
    let mut writer = FrameWriter::new().unwrap();
    let reader = writer.reader().unwrap();
    let pixels = vec![0x7f; 1920 * 1080 * 4];
    let frame = writer
        .publish(&pixels, 1920, 1080, PixelFormat::Bgra, TargetEpoch(2))
        .unwrap();
    assert!(writer
        .publish(
            &vec![0; CAPACITY + 1],
            1920,
            1080,
            PixelFormat::H264,
            TargetEpoch(3)
        )
        .is_err());
    let mut dst = vec![];
    assert!(reader.copy_into(frame, &mut dst).unwrap());
    assert_eq!(dst, pixels);
    assert_eq!(publish(&mut writer, b"next").frame_seq, frame.frame_seq + 1);
}

#[test]
fn slow_readers_never_block_or_observe_a_torn_frame() {
    let mut writer = FrameWriter::new().unwrap();
    let reader = Arc::new(writer.reader().unwrap());
    let (send, recv) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let mut frame = vec![0; 65_531];
        for i in 1..=256 {
            frame.fill(i as u8);
            send.send(publish(&mut writer, &frame)).unwrap();
        }
    });
    let mut dst = Vec::new();
    let mut accepted = 0;
    for frame in recv {
        if reader.copy_into(frame, &mut dst).unwrap() {
            assert_eq!(dst.len(), 65_531);
            assert!(dst.iter().all(|b| *b == frame.frame_seq as u8));
            accepted += 1;
        } else {
            assert!(dst.is_empty());
        }
    }
    worker.join().unwrap();
    assert!(accepted >= SLOTS);
}

#[cfg(unix)]
#[tokio::test]
async fn socket_transfers_only_a_private_read_only_handle_and_keeps_buffered_records() {
    use rustix::{fs, io};
    let (server, client) = tokio::net::UnixStream::pair().unwrap();
    let server = async {
        let (read, mut write) = server.into_split();
        let mut commands = Lines::new(BufReader::new(read), MAX_COMMAND);
        let hello = commands.next().await.unwrap().unwrap();
        let hello: Value = serde_json::from_slice(&hello).unwrap();
        assert_eq!(hello["method"], "session_begin");
        let mut frames = FrameWriter::new().unwrap();
        let stat = fs::fstat(&frames.handle).unwrap();
        assert_eq!(stat.st_mode & 0o777, 0o600);
        #[cfg(target_os = "linux")]
        {
            assert_eq!(stat.st_nlink, 0);
            assert!(fs::ftruncate(&frames.handle, 0).is_err());
            assert!(memmap2::MmapOptions::new()
                .len(4096)
                .map_raw(&frames.handle)
                .is_err());
        }
        acknowledge(&mut write, &WindowSessionId("test".into()), &frames)
            .await
            .unwrap();
        let frame = publish(&mut frames, b"test-frame");
        let msg = Message::Frame {
            frame,
            window: 99,
            sample: 42,
        };
        let line = Sequence::default().encode(msg).unwrap();
        assert!(line.len() < 128);
        write.write_all(&line).await.unwrap();
        assert!(commands.next().await.unwrap().is_none());
    };
    let client = async {
        let mut client = Client::open(LocalIpcStream(client), Surface::Tools { text_only: false })
            .await
            .unwrap();
        let msg = client.reader.receive().await.unwrap().unwrap();
        let Message::Frame { frame, .. } = msg.message else {
            panic!("frame expected")
        };
        let mut dst = Vec::new();
        assert!(client.frames.unwrap().copy_into(frame, &mut dst).unwrap());
        assert_eq!(dst, b"test-frame");
    };
    tokio::join!(server, client);

    let (a, b) = tokio::net::UnixStream::pair().unwrap();
    let frames = FrameWriter::new().unwrap();
    os::send(&a, &frames.handle, b"{}\n").await.unwrap();
    let fd = os::receive(&b).await.unwrap().1.unwrap();
    assert!(io::fcntl_getfd(&fd).unwrap().contains(io::FdFlags::CLOEXEC));
    assert_eq!(
        fs::fcntl_getfl(&fd).unwrap() & fs::OFlags::ACCMODE,
        fs::OFlags::RDONLY
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_byte_relay_can_read_the_ack_without_a_second_wakeup() {
    let (server, client) = tokio::net::UnixStream::pair().unwrap();
    let (_, mut writer) = server.into_split();
    let frames = FrameWriter::new().unwrap();
    acknowledge(&mut writer, &WindowSessionId("relay".into()), &frames)
        .await
        .unwrap();
    // Deliberately start reading only after sendmsg and all writes finish.
    // A plain byte reader discards the rights. Keep the writer open and
    // silent, as a real daemon waiting for the first command would be.
    let mut lines = Lines::new(BufReader::new(client), MAX_COMMAND);
    let line = tokio::time::timeout(Duration::from_secs(1), lines.next())
        .await
        .expect("relay stalled on the ancillary data boundary")
        .unwrap()
        .unwrap();
    let ack: DaemonResponse = serde_json::from_slice(&line).unwrap();
    assert_eq!(ack.result.unwrap()["session"], "relay");
}

#[cfg(unix)]
#[tokio::test]
async fn a_client_refuses_any_other_acknowledgement() {
    for reply in [
        json!({"ok":true,"result":{"session_begin":true}}),
        json!({"ok":false,"error":"permission denied"}),
        json!({"ok":true,"result":{"session_begin":true,"version":2}}),
        json!({"ok":true,"result":{"session_begin":"true"}}),
    ] {
        let (mut server, client) = tokio::net::UnixStream::pair().unwrap();
        send(&mut server, &reply).await.unwrap();
        let result =
            Client::open(LocalIpcStream(client), Surface::Tools { text_only: false }).await;
        assert!(result.is_err(), "{reply}");
    }
}

// Exercise a real process death. The producer can continue publishing
// immediately and the connection sees EOF, with no reader lease to reclaim.
#[cfg(unix)]
#[tokio::test]
async fn killed_consumer_releases_the_mapping() {
    use std::process::{Command, Stdio};
    const CHILD: &str = "CUA_TEST_LANES_READER";
    if let Ok(path) = std::env::var(CHILD) {
        let mut client = Client::connect(&path, Surface::Tools { text_only: false })
            .await
            .unwrap();
        let event = client.reader.receive().await.unwrap().unwrap();
        let Message::Frame { frame, .. } = event.message else {
            panic!("expected frame")
        };
        let mut dst = Vec::new();
        assert!(client
            .frames
            .as_ref()
            .unwrap()
            .copy_into(frame, &mut dst)
            .unwrap());
        assert_eq!(dst, b"published");
        send(&mut client.writer, &json!("ready")).await.unwrap();
        // A failed parent test must not leave a child running forever.
        let _ = tokio::time::timeout(Duration::from_secs(15), client.reader.receive()).await;
        return;
    }
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let path = tmp.path().join("frames.sock");
    let server = tokio::net::UnixListener::bind(&path).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "ipc::lanes::tests::killed_consumer_releases_the_mapping",
        ])
        .env(CHILD, &path)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        let (stream, _) = server.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = Lines::new(BufReader::new(read), MAX_COMMAND);
        assert!(lines.next().await.unwrap().is_some());
        let mut frames = FrameWriter::new().unwrap();
        acknowledge(&mut write, &WindowSessionId("test".into()), &frames)
            .await
            .unwrap();
        let message = Message::Frame {
            frame: publish(&mut frames, b"published"),
            window: 1,
            sample: 1,
        };
        write
            .write_all(&Sequence::default().encode(message).unwrap())
            .await
            .unwrap();
        assert_eq!(lines.next().await.unwrap().unwrap(), b"\"ready\"\n");
        child.kill().unwrap();
        assert!(!child.wait().unwrap().success());
        assert!(lines.next().await.unwrap().is_none());
        for _ in 0..=SLOTS {
            publish(&mut frames, b"next");
        }
        #[cfg(target_os = "linux")]
        {
            let ino = rustix::fs::fstat(&frames.handle)
                .unwrap()
                .st_ino
                .to_string();
            let mapped = || {
                std::fs::read_to_string("/proc/self/maps")
                    .unwrap()
                    .lines()
                    .any(|line| {
                        line.contains("memfd:cua-frames")
                            && line.split_whitespace().nth(4) == Some(ino.as_str())
                    })
            };
            assert!(mapped());
            drop(frames);
            assert!(!mapped());
        }
    })
    .await
    .unwrap();
}

#[cfg(windows)]
#[tokio::test]
async fn windows_pipe_transfers_read_only_mapping_and_keeps_buffered_records() {
    use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};

    let pipe_name = format!(
        r"\\.\pipe\cua-driver-lanes-transfer-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    );
    let server_pipe = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&pipe_name)
        .unwrap();

    let server = async move {
        server_pipe.connect().await.unwrap();
        let (read, mut write) = tokio::io::split(server_pipe);
        let mut commands = Lines::new(BufReader::new(read), MAX_COMMAND);
        let hello = commands.next().await.unwrap().unwrap();
        let hello: Value = serde_json::from_slice(&hello).unwrap();
        assert_eq!(hello["method"], "session_begin");
        let mut frames = FrameWriter::new().unwrap();
        acknowledge(&mut write, &WindowSessionId("win-test".into()), &frames)
            .await
            .unwrap();
        let frame = publish(&mut frames, b"win-frame");
        let msg = Message::Frame {
            frame,
            window: 99,
            sample: 42,
        };
        let line = Sequence::default().encode(msg).unwrap();
        write.write_all(&line).await.unwrap();
        write.flush().await.unwrap();
        assert!(commands.next().await.unwrap().is_none());
    };

    let client = async move {
        let pipe = ClientOptions::new().open(&pipe_name).unwrap();
        let mut client = Client::open(LocalIpcStream(pipe), Surface::Tools { text_only: false })
            .await
            .unwrap();
        let msg = client.reader.receive().await.unwrap().unwrap();
        let Message::Frame { frame, .. } = msg.message else {
            panic!("frame expected")
        };
        let mut dst = Vec::new();
        assert!(client.frames.unwrap().copy_into(frame, &mut dst).unwrap());
        assert_eq!(dst, b"win-frame");
    };

    tokio::join!(server, client);
}

#[cfg(windows)]
#[tokio::test]
async fn windows_a_client_refuses_any_other_acknowledgement() {
    use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};

    let missing_mapping = uuid::Uuid::new_v4().to_string();
    for (reply, check_session_context) in [
        (json!({"ok":true,"result":{"session_begin":true}}), false),
        (json!({"ok":false,"error":"permission denied"}), false),
        (
            json!({"ok":true,"result":{"session_begin":true,"version":2}}),
            false,
        ),
        (json!({"ok":true,"result":{"session_begin":"true"}}), false),
        (
            json!({"ok":true,"result":{"session_begin":true,"version":1,"session":"s","mapping":missing_mapping}}),
            true,
        ),
    ] {
        let pipe_name = format!(
            r"\\.\pipe\cua-driver-lanes-refused-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        );
        let server_pipe = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe_name)
            .unwrap();
        let server_reply = reply.clone();
        let server = tokio::spawn(async move {
            server_pipe.connect().await.unwrap();
            let (read, mut write) = tokio::io::split(server_pipe);
            let mut commands = Lines::new(BufReader::new(read), MAX_COMMAND);
            let _ = commands.next().await.unwrap();
            send(&mut write, &server_reply).await.unwrap();
        });
        let pipe = ClientOptions::new().open(&pipe_name).unwrap();
        let result = Client::open(LocalIpcStream(pipe), Surface::Tools { text_only: false }).await;
        server.await.unwrap();
        let error = result
            .err()
            .unwrap_or_else(|| panic!("expected error for {reply}, got Ok"));
        if check_session_context {
            let text = format!("{error}");
            assert!(
                text.contains("client session ") && text.contains("daemon session "),
                "missing session context in Client::open error: {text}"
            );
            assert!(
                text.contains("0x80070002"),
                "missing Win32 HRESULT in Client::open error: {text}"
            );
            assert!(
                !text.contains(&missing_mapping),
                "Client::open error leaked mapping UUID: {text}"
            );
        }
    }
}

#[cfg(windows)]
#[test]
fn windows_cross_session_alias_round_trips_published_frames() {
    let own = os::current_session_id().unwrap();
    let simulated_other_session = if own == 0 { 1 } else { 0 };
    let mut writer = FrameWriter::new().unwrap();
    let handle = os::ReadHandle::for_session(writer.handle.wire_id(), own);
    let reader = FrameReader::open_from_session(&handle, simulated_other_session).unwrap();
    let payload = b"cross-session-frame-bytes";
    let frame = publish(&mut writer, payload);
    let mut dst = Vec::new();
    assert!(reader.copy_into(frame, &mut dst).unwrap());
    assert_eq!(dst, payload);
}

#[test]
fn an_exclusion_client_requires_every_document_from_the_serving_process() {
    let local = ["first".to_string(), "second".to_string()];
    assert!(require_exclusions(&[], &json!({})).is_ok());
    for response in [
        json!({}),
        json!({"exclusion_documents":"first"}),
        json!({"exclusion_documents":["first"]}),
        json!({"exclusion_documents":["first","old"]}),
    ] {
        assert!(require_exclusions(&local, &response).is_err());
    }
    assert!(require_exclusions(
        &local,
        &json!({"exclusion_documents":["extra","second","first"]})
    )
    .is_ok());
}

#[tokio::test]
async fn rapid_burst_blank_lines_and_content_length_frames_decode_cleanly() {
    let (mut tx, rx) = tokio::io::duplex(32 * 1024);
    let mut input = Lines::new(BufReader::new(rx), MAX_COMMAND);

    let writer = tokio::spawn(async move {
        tx.write_all(b"\n\r\n   \t\r\n").await.unwrap();
        for idx in 1..=64u32 {
            let body = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": idx,
                "method": "tools/call",
                "params": {"name": "press_key", "arguments": {"key": "a"}}
            }))
            .unwrap();
            if idx % 2 == 0 {
                let header = format!(
                    "Content-Length: {}\r\nContent-Type: application/vscode-jsonrpc; charset=utf-8\r\n\r\n",
                    body.len()
                );
                // Stream header and payload in small slices to exercise partial-read state.
                for chunk in header.as_bytes().chunks(7) {
                    tx.write_all(chunk).await.unwrap();
                }
                for chunk in body.chunks(11) {
                    tx.write_all(chunk).await.unwrap();
                }
                tx.write_all(b"\r\n\n").await.unwrap();
            } else {
                tx.write_all(&body).await.unwrap();
                tx.write_all(b"\n\n").await.unwrap();
            }
        }
    });

    for expected_id in 1..=64u32 {
        let raw = input
            .next()
            .await
            .unwrap()
            .expect("expected framed message");
        let parsed: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(parsed["id"], json!(expected_id));
        assert_eq!(parsed["params"]["name"], "press_key");
    }
    writer.await.unwrap();
    assert!(input.next().await.unwrap().is_none());
}

#[test]
fn sync_frame_reader_handles_blank_lines_and_content_length() {
    let body = br#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#;
    let stream = format!(
        "\r\n\nContent-Length: {}\r\n\r\n{}\n{{\"jsonrpc\":\"2.0\",\"id\":8,\"method\":\"ping\"}}\n   \n",
        body.len(),
        std::str::from_utf8(body).unwrap()
    );
    let mut cursor = std::io::Cursor::new(stream.into_bytes());
    let first: Value =
        serde_json::from_slice(&read_sync_frame(&mut cursor, MAX_COMMAND).unwrap().unwrap())
            .unwrap();
    let second: Value =
        serde_json::from_slice(&read_sync_frame(&mut cursor, MAX_COMMAND).unwrap().unwrap())
            .unwrap();
    assert_eq!(first["id"], 7);
    assert_eq!(second["id"], 8);
    assert!(read_sync_frame(&mut cursor, MAX_COMMAND).unwrap().is_none());
}

#[tokio::test]
async fn content_type_before_content_length_decodes_in_sync_and_async() {
    let body = br#"{"jsonrpc":"2.0","id":11,"method":"ping"}"#;
    let stream = format!(
        "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\nX-Custom-Header: ok\r\ncontent-length: {}\r\n\r\n{}",
        body.len(),
        std::str::from_utf8(body).unwrap()
    );

    let mut cursor = std::io::Cursor::new(stream.as_bytes());
    let sync_frame = read_sync_frame(&mut cursor, MAX_COMMAND).unwrap().unwrap();
    let parsed_sync: Value = serde_json::from_slice(&sync_frame).unwrap();
    assert_eq!(parsed_sync["id"], 11);
    assert!(read_sync_frame(&mut cursor, MAX_COMMAND).unwrap().is_none());

    let mut async_input = Lines::new_stdio(stream.as_bytes(), MAX_COMMAND);
    let async_frame = async_input.next().await.unwrap().unwrap();
    let parsed_async: Value = serde_json::from_slice(&async_frame).unwrap();
    assert_eq!(parsed_async["id"], 11);
    assert!(async_input.next().await.unwrap().is_none());
}

#[tokio::test]
async fn multiline_pretty_printed_content_length_json_decodes_in_sync_and_async() {
    let body = "{\n  \"jsonrpc\": \"2.0\",\n  \"id\": 22,\n  \"method\": \"tools/call\",\n  \"params\": {\n    \"name\": \"press_key\"\n  }\n}";
    let stream = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);

    let mut cursor = std::io::Cursor::new(stream.as_bytes());
    let sync_frame = read_sync_frame(&mut cursor, MAX_COMMAND).unwrap().unwrap();
    let parsed_sync: Value = serde_json::from_slice(&sync_frame).unwrap();
    assert_eq!(parsed_sync["id"], 22);
    assert_eq!(parsed_sync["params"]["name"], "press_key");

    let mut async_input = Lines::new_stdio(stream.as_bytes(), MAX_COMMAND);
    let async_frame = async_input.next().await.unwrap().unwrap();
    let parsed_async: Value = serde_json::from_slice(&async_frame).unwrap();
    assert_eq!(parsed_async["id"], 22);
    assert_eq!(parsed_async["params"]["name"], "press_key");
}

#[tokio::test]
async fn oversized_content_length_is_rejected_in_sync_and_async() {
    let stream = b"Content-Length: 129\r\n\r\n{}";
    let mut cursor = std::io::Cursor::new(&stream[..]);
    assert!(read_sync_frame(&mut cursor, 128).is_err());

    let mut async_input = Lines::new_stdio(&stream[..], 128);
    assert!(async_input.next().await.is_err());
}

#[tokio::test]
async fn too_many_headers_is_rejected_in_sync_and_async() {
    let mut stream = String::new();
    for i in 0..MAX_HEADERS {
        stream.push_str(&format!("X-Pad-{i}: value\r\n"));
    }
    stream.push_str("Content-Length: 2\r\n\r\n{}");

    let mut cursor = std::io::Cursor::new(stream.as_bytes());
    assert!(read_sync_frame(&mut cursor, MAX_COMMAND).is_err());

    let mut async_input = Lines::new_stdio(stream.as_bytes(), MAX_COMMAND);
    assert!(async_input.next().await.is_err());
}

#[tokio::test]
async fn invalid_or_truncated_headers_and_body_fail_in_sync_and_async() {
    let cases: &[&[u8]] = &[
        // Missing Content-Length header before blank line.
        b"Content-Type: application/vscode-jsonrpc; charset=utf-8\r\n\r\n{}",
        // Duplicate Content-Length header.
        b"Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}",
        // Truncated header block (no blank separator line).
        b"Content-Length: 2\r\n",
        // Truncated header line at EOF without newline.
        b"Content-Type: application/vscode-jsonrpc; charset=utf-8",
        // Truncated body shorter than Content-Length.
        b"Content-Length: 10\r\n\r\n{\"id\":1}",
    ];

    for case in cases {
        let mut cursor = std::io::Cursor::new(*case);
        assert!(
            read_sync_frame(&mut cursor, MAX_COMMAND).is_err(),
            "sync reader should reject {:?}",
            String::from_utf8_lossy(case)
        );

        let mut async_input = Lines::new_stdio(*case, MAX_COMMAND);
        assert!(
            async_input.next().await.is_err(),
            "async reader should reject {:?}",
            String::from_utf8_lossy(case)
        );
    }
}

#[tokio::test]
async fn jsonl_frame_at_eof_without_trailing_newline_decodes_in_sync_and_async_stdio() {
    let payload = br#"{"jsonrpc":"2.0","id":99,"method":"ping"}"#;

    let mut cursor = std::io::Cursor::new(&payload[..]);
    let sync_frame = read_sync_frame(&mut cursor, MAX_COMMAND).unwrap().unwrap();
    assert_eq!(sync_frame, payload);
    assert!(read_sync_frame(&mut cursor, MAX_COMMAND).unwrap().is_none());

    let mut async_input = Lines::new_stdio(&payload[..], MAX_COMMAND);
    let async_frame = async_input.next().await.unwrap().unwrap();
    assert_eq!(async_frame, payload);
    assert!(async_input.next().await.unwrap().is_none());

    // Trailing whitespace at EOF without newline is ignored cleanly.
    let mut ws_sync = std::io::Cursor::new(&b"   \t"[..]);
    assert!(read_sync_frame(&mut ws_sync, MAX_COMMAND)
        .unwrap()
        .is_none());
    let mut ws_async = Lines::new_stdio(&b"   \t"[..], MAX_COMMAND);
    assert!(ws_async.next().await.unwrap().is_none());

    // Oversized line without trailing newline is still rejected.
    let mut oversized_sync = std::io::Cursor::new(&b"12345678"[..]);
    assert!(read_sync_frame(&mut oversized_sync, 8).is_err());
    let mut oversized_async = Lines::new_stdio(&b"12345678"[..], 8);
    assert!(oversized_async.next().await.is_err());
}

#[tokio::test]
async fn oversized_jsonl_line_recovers_before_subsequent_content_length_frame_in_sync_and_async() {
    let first = br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
    let second = br#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#;
    let limit = 64;

    let mut stream = Vec::new();
    stream.extend_from_slice(format!("Content-Length: {}\r\n\r\n", first.len()).as_bytes());
    stream.extend_from_slice(first);
    stream.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"padding\":\"");
    stream.extend(std::iter::repeat_n(b'x', limit + 25));
    stream.extend_from_slice(b"\"}\n");
    stream.extend_from_slice(
        format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\nContent-Length: {}\r\n\r\n",
            second.len()
        )
        .as_bytes(),
    );
    stream.extend_from_slice(second);
    // Oversized JSONL line terminated at EOF without trailing newline must be skipped cleanly.
    stream.extend(std::iter::repeat_n(b'y', limit + 10));

    let mut sync_reader = std::io::Cursor::new(&stream[..]);
    assert_eq!(
        read_sync_input(&mut sync_reader, limit).unwrap(),
        Some(Input::Line(first.to_vec()))
    );
    assert_eq!(
        read_sync_input(&mut sync_reader, limit).unwrap(),
        Some(Input::TooLong)
    );
    assert_eq!(
        read_sync_input(&mut sync_reader, limit).unwrap(),
        Some(Input::Line(second.to_vec()))
    );
    assert_eq!(
        read_sync_input(&mut sync_reader, limit).unwrap(),
        Some(Input::TooLong)
    );
    assert_eq!(read_sync_input(&mut sync_reader, limit).unwrap(), None);

    let mut async_reader = Lines::new_stdio(&stream[..], limit);
    assert_eq!(
        async_reader.next_input().await.unwrap(),
        Some(Input::Line(first.to_vec()))
    );
    assert_eq!(
        async_reader.next_input().await.unwrap(),
        Some(Input::TooLong)
    );
    assert_eq!(
        async_reader.next_input().await.unwrap(),
        Some(Input::Line(second.to_vec()))
    );
    assert_eq!(
        async_reader.next_input().await.unwrap(),
        Some(Input::TooLong)
    );
    assert_eq!(async_reader.next_input().await.unwrap(), None);
}
