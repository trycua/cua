// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use cua_driver_core::image_utils::{PixelFormat, RgbaFrame, ScreenshotEncoding};
use cua_driver_core::ipc::lanes::{Receiver, SLOTS};
use cua_driver_core::protocol::ResponseBody;
use image::{codecs::png::PngEncoder, ExtendedColorType, ImageEncoder};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

fn png() -> String {
    let mut bytes = Vec::new();
    PngEncoder::new(&mut bytes)
        .write_image(&[127; 16 * 16 * 3], 16, 16, ExtendedColorType::Rgb8)
        .unwrap();
    STANDARD.encode(bytes)
}

fn native(width: u32, height: u32) -> Arc<RgbaFrame> {
    Arc::new(RgbaFrame {
        width,
        height,
        format: PixelFormat::Bgrx8,
        pixels: [3, 2, 1, 27].repeat((width * height) as usize),
    })
}

fn preview_frame(payload: Arc<RgbaFrame>) -> preview::Frame {
    preview::Frame {
        window: 7,
        sequence: 8,
        at: tokio::time::Instant::now().into_std(),
        repaints: 2,
        check: Default::default(),
        payload,
    }
}

#[tokio::test]
async fn encoded_frames_keep_their_dimensions_and_exact_bytes_across_sizes() {
    let ring = FrameWriter::new().unwrap();
    let frames = ring.reader().unwrap();
    let (reader, writer) = tokio::io::duplex(1024);
    let out = Output::open_async(writer, Some(ring));
    let mut input = Receiver::new(BufReader::new(reader));
    let mut copy = Vec::new();
    for (width, height) in [(128, 128), (5, 9), (321, 100)] {
        let mut jpeg = vec![];
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
            .encode(
                &vec![173; (width * height * 3) as usize],
                width,
                height,
                ExtendedColorType::Rgb8,
            )
            .unwrap();
        out.send(Response::ok(
            json!(width),
            json!({"content":[{
                "type":"image","mimeType":"image/jpeg","data":STANDARD.encode(&jpeg)
            }]}),
        ))
        .unwrap();
        let record = tokio::time::timeout(Duration::from_secs(2), input.receive())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let Event::Reply(reply) = record.message else {
            panic!("expected JPEG")
        };
        let frame: cua_driver_core::ipc::lanes::Frame =
            serde_json::from_value(reply["result"]["content"][0]["data"].clone()).unwrap();
        assert_eq!((frame.width, frame.height), (width, height));
        assert!(frames.copy_into(frame, &mut copy).unwrap());
        assert_eq!(copy, jpeg);
    }
    out.finish().await.unwrap();
}

#[tokio::test]
async fn only_descriptors_cross_the_socket_and_mcp_round_trips_exactly() {
    let data = png();
    let image = json!({"type":"image","mimeType":"image/png","data":data});
    let resource = json!({"uri":"cua://test","mimeType":"image/png","blob":data});
    let ring = FrameWriter::new().unwrap();
    let frames = ring.reader().unwrap();
    let (reader, writer) = tokio::io::duplex(2048);
    let out = Output::open_async(writer, Some(ring));
    let mut input = Receiver::new(BufReader::new(reader));
    out.epoch(72);
    let mut bytes = Vec::new();
    for (index, result) in [
        json!({"content":[image,{"type":"resource","resource":resource}],"structuredContent":{"data":"text"}}),
        json!({"contents":[resource]}),
    ].into_iter().enumerate() {
        let response = Response::ok(json!(index), result);
        let expected = serde_json::to_value(&response).unwrap();
        out.send(response).unwrap();
        let record = input.receive().await.unwrap().unwrap();
        let wire = serde_json::to_string(&record).unwrap();
        assert!(!wire.contains(&data));
        assert!(wire.contains("\"e\":72"));
        assert_eq!(to_stdio(record.message, Some(&frames), &mut bytes).unwrap(), Some(expected));
    }
    let pixels = native(16, 16);
    let image = json!({"type":"image","mimeType":"image/png",
        "data":STANDARD.encode(pixels.encode_pixels(ScreenshotEncoding::Png).unwrap().bytes)});
    out.update(preview::Update::Preview(Some(preview_frame(pixels))))
        .unwrap();
    let record = input.receive().await.unwrap().unwrap();
    assert_eq!(record.seq, 3);
    assert!(serde_json::to_vec(&record).unwrap().len() < 150);
    assert_eq!(
        to_stdio(record.message, Some(&frames), &mut bytes)
            .unwrap()
            .unwrap(),
        json!({"jsonrpc":"2.0","method":"notifications/cua/frame",
            "params":{"window":7,"sequence":8,"display_only":true,"image":image}})
    );
    out.finish().await.unwrap();
}

#[tokio::test]
async fn live_attachments_use_native_dimensions_and_inline_only_at_stdio() {
    let ring = FrameWriter::new().unwrap();
    let frames = ring.reader().unwrap();
    let (reader, writer) = tokio::io::duplex(4096);
    let out = Output::open_async(writer, Some(ring));
    let mut input = Receiver::new(BufReader::new(reader));
    let mut log = Journal::new(0);
    let mut expected = Vec::new();
    for (width, height, encoding) in [
        (101, 33, ScreenshotEncoding::Jpeg { quality: 85 }),
        (11, 9, ScreenshotEncoding::Png),
    ] {
        log.push("view");
        let frame = native(width, height);
        let encoded = crate::camera::Capture {
            max_dim: width,
            encoding,
        }
        .encode(frame)
        .await
        .unwrap();
        expected.push((width, height, encoding, encoded.bytes.clone()));
        log.image(encoded);
    }
    let attachments = media::Attachments::Images(std::mem::take(&mut log.images));
    let result = log.finish(None);
    assert!(result["content"][1].get("data").is_none());
    out.send_with(Response::ok(json!(9), result), attachments)
        .unwrap();
    let record = input.receive().await.unwrap().unwrap();
    let Event::Reply(reply) = &record.message else {
        panic!("missing receipt")
    };
    for (n, (w, h, encoding, bytes)) in expected.iter().enumerate() {
        let item = &reply["result"]["content"][n * 2 + 1];
        assert_eq!(item["mimeType"], encoding.mime_type());
        let frame: cua_driver_core::ipc::lanes::Frame =
            serde_json::from_value(item["data"].clone()).unwrap();
        assert_eq!((frame.width, frame.height), (*w, *h));
        let mut copy = Vec::new();
        assert!(frames.copy_into(frame, &mut copy).unwrap());
        assert_eq!(&copy, bytes);
    }
    let inline = to_stdio(record.message, Some(&frames), &mut Vec::new())
        .unwrap()
        .unwrap();
    for (n, (_, _, _, bytes)) in expected.iter().enumerate() {
        assert_eq!(
            inline["result"]["content"][n * 2 + 1]["data"],
            STANDARD.encode(bytes)
        );
    }
    out.finish().await.unwrap();
}

#[tokio::test]
async fn resource_reads_use_the_same_lossless_pixels_on_stdio_and_the_ring() {
    let (publisher, mut viewer) = preview::channel();
    let pixels = native(7, 6);
    publisher
        .latest
        .send_replace(Some(preview_frame(pixels.clone())));
    let req: Request = serde_json::from_value(json!({
        "jsonrpc":"2.0","method":"resources/read","id":1,"params":{"uri":preview::URI}
    }))
    .unwrap();
    for lanes in [true, false] {
        let ring = lanes.then(|| FrameWriter::new().unwrap());
        let frames = ring.as_ref().map(|ring| ring.reader().unwrap());
        let (reader, writer) = tokio::io::duplex(4096);
        let out = Output::open_async(writer, ring);
        send_metadata(
            &out,
            &req,
            json!(1),
            &mut viewer,
            &Value::Null,
            None,
            true,
            mcp_wire::ProtocolEra::Modern,
        )
        .await
        .unwrap();
        let mut reader = BufReader::new(reader);
        let value = if let Some(frames) = frames {
            let record = Receiver::new(reader).receive().await.unwrap().unwrap();
            to_stdio(record.message, Some(&frames), &mut Vec::new())
                .unwrap()
                .unwrap()
        } else {
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            serde_json::from_str(&line).unwrap()
        };
        assert_eq!(value["result"]["resultType"], "complete");
        let image = &value["result"]["contents"][0];
        assert_eq!(image["mimeType"], "image/png");
        assert_eq!(image["_meta"]["display_only"], true);
        assert_eq!(image["_meta"]["sequence"], 8);
        let png = STANDARD.decode(image["blob"].as_str().unwrap()).unwrap();
        let decoded = RgbaFrame::from_png(&png).unwrap();
        assert_eq!(decoded.dimensions().unwrap(), (7, 6));
        assert_eq!(decoded.rgba_at(0, 0), [1, 2, 3, 255]);
        out.finish().await.unwrap();
    }
    assert_eq!(publisher.demand.borrow().polls, 2);
}

#[tokio::test]
async fn stdio_push_and_tool_images_stay_in_order_without_sharing_a_frame_id() {
    let (reader, writer) = tokio::io::duplex(4096);
    let out = Output::open_async(writer, None);
    let pixels = native(15, 7);
    let png = pixels.encode_pixels(ScreenshotEncoding::Png).unwrap();
    let jpeg = pixels
        .encode_pixels(ScreenshotEncoding::Jpeg { quality: 85 })
        .unwrap();
    let expected = STANDARD.encode(&jpeg.bytes);
    out.update(preview::Update::Preview(Some(preview_frame(pixels))))
        .unwrap();
    let reply = Response::ok(
        json!(1),
        json!({"content":[{"type":"image","mimeType":"image/jpeg"}]}),
    );
    out.send_with(reply, media::Attachments::Images(vec![jpeg]))
        .unwrap();
    let mut lines = BufReader::new(reader).lines();
    let notice: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(notice["method"], "notifications/cua/frame");
    assert_eq!(
        notice["params"]["image"]["data"],
        STANDARD.encode(png.bytes)
    );
    assert_eq!(notice["params"]["display_only"], true);
    let reply: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(reply["result"]["content"][0]["data"], expected);
    out.finish().await.unwrap();
}

#[test]
fn mismatched_attachments_never_replace_another_image_or_tool_data() {
    for content in [
        json!([]),
        json!([{"type":"image","mimeType":"image/jpeg"}]),
        json!([{"type":"image","mimeType":"image/png","data":"external"}]),
        json!([{"type":"image","mimeType":"image/png"},{"type":"image","mimeType":"image/png"}]),
    ] {
        let image = native(4, 3).encode_pixels(ScreenshotEncoding::Png).unwrap();
        let receipt = media::Receipt {
            value: json!({"id":1, "result":{"content":content, "structuredContent":{"type":"image","mimeType":"image/png"}}}),
            attachments: media::Attachments::Images(vec![image]),
        };
        let reply = receipt.inline().unwrap();
        assert_eq!(reply["error"]["code"], -32603);
        assert!(reply.get("result").is_none());
    }
}

#[tokio::test]
async fn stale_or_missing_pixels_never_become_a_different_receipt() {
    let ring = FrameWriter::new().unwrap();
    let frames = ring.reader().unwrap();
    let (reader, writer) = tokio::io::duplex(4096);
    let out = Output::open_async(writer, Some(ring));
    let mut input = Receiver::new(BufReader::new(reader));
    let data = png();
    let mut first = None;
    for i in 0..=SLOTS {
        out.send(Response::ok(
            json!(i),
            json!({"content":[{"type":"image","mimeType":"image/png","data":data}]}),
        ))
        .unwrap();
        let record = input.receive().await.unwrap().unwrap();
        if i == 0 {
            first = Some(record.message);
        } else if i == 1 {
            let reply = to_stdio(record.message, None, &mut vec![])
                .unwrap()
                .unwrap();
            assert_eq!(reply["error"]["code"], -32603);
        }
    }
    let reply = to_stdio(first.unwrap(), Some(&frames), &mut vec![])
        .unwrap()
        .unwrap();
    assert_eq!(reply["id"], 0);
    assert_eq!(reply["error"]["code"], -32603);
    assert!(reply.get("result").is_none());
    for malformed in [
        json!({"type":"image","data":data}),
        json!({"type":"image","mimeType":"image/png","data":"invalid"}),
    ] {
        out.send(Response::ok(json!(21), json!({"content":[malformed]})))
            .unwrap();
        let record = input.receive().await.unwrap().unwrap();
        let Event::Reply(reply) = record.message else {
            panic!("missing failure receipt")
        };
        assert_eq!(reply["error"]["code"], -32603);
        assert!(reply.get("result").is_none());
    }
    out.finish().await.unwrap();
}

#[tokio::test]
async fn a_blocked_writer_cannot_delay_actor_revocation() {
    let sdk = crate::sdk_adapter::host_driver();
    for stop in [true, false] {
        let driver = super::super::Driver {
            sdk: sdk.clone(),
            target: Arc::new(super::super::target::Target::unbound()),
            foreground: false,
            allow_focus: false,
            image: Default::default(),
            transport: None,
            scope: super::super::new_scope(),
        };
        let (mut live, viewer) = super::super::new_session(driver, true);
        let (tx, rx) = mpsc::channel(8);
        let (read, writer) = tokio::io::duplex(1);
        let out = Output::open_async(writer, Some(FrameWriter::new().unwrap()));
        let interrupt = if stop {
            json!({"jsonrpc":"2.0","method":"stop","id":4})
        } else {
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}})
        };
        // The actor sees a ping and then an interrupt while the turn owns
        // the only action slot. No platform call needs to run in this test.
        for req in [
            json!({"jsonrpc":"2.0","method":"initialize","id":1}),
            json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":"computer","arguments":{}},"id":2}),
            json!({"jsonrpc":"2.0","method":"ping","id":3}),
            interrupt,
        ] {
            tx.send(Ok(serde_json::from_value(req).unwrap()))
                .await
                .unwrap();
        }
        // No one drains even the initialize response until after Stop.
        tokio::time::timeout(
            Duration::from_secs(1),
            requests(&mut live, viewer, &out, None, rx),
        )
        .await
        .expect("actor waited for output")
        .unwrap();
        assert!(matches!(live.state, super::super::State::Stopped));
        let mut input = Receiver::new(BufReader::new(read));
        let received = async {
            let mut ids = vec![];
            while let Some(record) = input.receive().await.unwrap() {
                let Event::Reply(value) = record.message else {
                    panic!("unexpected notice")
                };
                if value["id"] == 2 {
                    assert_eq!(value["error"]["code"], -32800);
                }
                ids.push(value["id"].as_u64().unwrap());
            }
            ids
        };
        let (result, ids) = tokio::join!(out.finish(), received);
        result.unwrap();
        assert_eq!(ids, if stop { vec![1, 3, 2, 4] } else { vec![1, 3] });
    }
    sdk.shutdown().await.unwrap();
}

#[tokio::test]
async fn state_and_interruption_share_the_receipt_sequence() {
    let (read, writer) = tokio::io::duplex(1024);
    let out = Output::open_async(writer, Some(FrameWriter::new().unwrap()));
    out.epoch(31);
    out.snapshot(Some(preview::Snapshot {
        focus: Some(11),
        modals: vec![14],
        popups: vec![22],
        blocked: true,
    }))
    .unwrap();
    out.send(Response::ok(json!("ping"), json!({}))).unwrap();
    let mut input = Receiver::new(BufReader::new(read));
    for n in 1..=4 {
        let record = input.receive().await.unwrap().unwrap();
        assert_eq!(record.seq, n);
        match (n, record.message) {
            (
                1,
                Event::Focus {
                    epoch: TargetEpoch(31),
                    window: Some(11),
                },
            ) => {}
            (
                2,
                Event::Windows {
                    epoch: TargetEpoch(31),
                    modals,
                    popups,
                },
            ) => {
                assert_eq!((modals, popups), (vec![14], vec![22]));
            }
            (
                3,
                Event::Interrupted {
                    epoch: TargetEpoch(31),
                    reason,
                },
            ) => assert_eq!(reason, "modal"),
            (4, Event::Reply(r)) => assert_eq!(r["id"], "ping"),
            _ => panic!("watch event out of order"),
        }
    }
    out.finish().await.unwrap();
}

#[tokio::test]
async fn connections_on_one_daemon_do_not_share_live_sessions() {
    let sdk = crate::sdk_adapter::host_driver();
    for label in ["live-actor", "live-lookup", "live-preview"] {
        for transport in ["mcp-first", "mcp-second", "mcp-first"] {
            let driver = super::super::Driver {
                sdk: sdk.clone(),
                target: Arc::new(super::super::target::Target::unbound()),
                foreground: false,
                allow_focus: false,
                image: Default::default(),
                transport: Some(transport.into()),
                scope: super::super::new_scope(),
            };
            let args = json!({"pid":1, "window_id":1, "session":label, "display_only":true});
            let result = super::super::invoke(&driver, "get_window_state", args)
                .await
                .unwrap();
            // The capture itself fails here. The session must not refuse it.
            let data = super::super::structured(&result).unwrap_or_default();
            assert_ne!(data["status"], "refused", "{label}: {}", result.text);
        }
    }
    sdk.shutdown().await.unwrap();
}

#[test]
fn only_live_labels_get_the_connection_suffix() {
    let scoped = |session: &str| {
        let mut args = json!({ "session": session });
        super::super::scope_label(&mut args, "3f9a12bc", "mcp-first");
        args["session"].clone()
    };
    assert_eq!(scoped("live-actor"), "live-actor-3f9a12bc");
    assert_eq!(scoped("packed-browser"), "packed-browser-3f9a12bc");
    // The transport ID, the unnamed session, stays unchanged.
    assert_eq!(scoped("mcp-first"), "mcp-first");
}

/// A desktop session with no app selected, so no call reaches the platform.
fn unselected(sdk: &Arc<cua_driver_sdk::CuaDriver>) -> (Live, preview::Viewer) {
    let driver = super::super::Driver {
        sdk: sdk.clone(),
        target: Arc::new(super::super::target::Target::unbound()),
        foreground: false,
        allow_focus: false,
        image: Default::default(),
        transport: None,
        scope: super::super::new_scope(),
    };
    super::super::new_session(driver, false)
}

fn insert(id: u64, text: &str) -> String {
    let request = json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{
        "name":"computer","arguments":{"view":1,"actions":[{"insert":text}]}}});
    format!("{request}\n")
}

const INITIALIZE: &str = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}\n";
const PING: &str = "{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"ping\"}\n";

/// The reply to each line, sent once the one before it is answered. `None`
/// when the session closed instead.
async fn replies<const N: usize>(sent: [String; N]) -> [Option<Value>; N] {
    let sdk = crate::sdk_adapter::host_driver();
    let (mut live, viewer) = unselected(&sdk);
    let (input, mut requests) = tokio::io::duplex(4096);
    let (output, writer) = tokio::io::duplex(4096);
    let client = async move {
        let mut output = BufReader::new(output).lines();
        let mut replies = [const { None }; N];
        for (line, reply) in sent.iter().zip(&mut replies) {
            // Writing fails once the session is closed.
            let _ = requests.write_all(line.as_bytes()).await;
            let received = output.next_line().await.unwrap();
            *reply = received.map(|line| serde_json::from_str(&line).unwrap());
        }
        replies
    };
    let input = BufReader::new(input);
    let server = serve_io(&mut live, viewer, None, input, writer, None);
    let (served, replies) = tokio::join!(server, client);
    served.unwrap();
    sdk.shutdown().await.unwrap();
    replies
}

#[tokio::test]
async fn a_long_insertion_is_answered_and_keeps_the_session() {
    let long = insert(2, &"x".repeat(70_000));
    let [_, insertion, ping] = replies([INITIALIZE.into(), long, PING.into()]).await;
    let insertion = insertion.expect("the session closed without a reply");
    assert_eq!(insertion["id"], 2);
    let answer = insertion["result"]["content"].to_string();
    assert!(answer.contains("No app selected"), "{insertion}");
    assert_eq!(ping.expect("the session closed")["id"], 9);
}

#[tokio::test]
async fn a_request_over_the_limit_is_refused_and_keeps_the_session() {
    let long = insert(2, &"x".repeat(MAX_COMMAND));
    let [_, refusal, ping] = replies([INITIALIZE.into(), long, PING.into()]).await;
    let refusal = refusal.expect("the session closed without a reply");
    assert_eq!(refusal["id"], Value::Null);
    assert_eq!(refusal["error"]["code"], -32600);
    assert_eq!(ping.expect("the session closed")["id"], 9);
}

#[test]
fn stdin_reads_on_after_a_line_it_cannot_use() {
    let long = insert(3, &"x".repeat(MAX_COMMAND));
    let mut input = insert(1, &"x".repeat(70_000)).into_bytes();
    input.extend_from_slice(b"\"\xff\"\n");
    input.extend_from_slice(long.as_bytes());
    input.extend_from_slice(PING.trim_end().as_bytes());
    let mut input = &input[..];
    let mut next = || {
        let message = read_message(&mut input).unwrap()?;
        Some(message.map(|req| req.id.unwrap()).map_err(|reply| {
            let ResponseBody::Error { error } = reply.body else {
                panic!("expected an error")
            };
            error.code
        }))
    };
    assert_eq!(next(), Some(Ok(json!(1))));
    assert_eq!(next(), Some(Err(-32700)));
    assert_eq!(next(), Some(Err(-32600)));
    assert_eq!(next(), Some(Ok(json!(9))));
    assert_eq!(next(), None);
}

#[test]
fn stdin_reads_content_length_frames_alongside_unusable_jsonl_lines() {
    let first = br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
    let second = br#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#;
    let long = insert(3, &"x".repeat(MAX_COMMAND));
    let mut input = Vec::new();
    input.extend_from_slice(
        format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\nContent-Length: {}\r\n\r\n",
            first.len()
        )
        .as_bytes(),
    );
    input.extend_from_slice(first);
    input.extend_from_slice(b"\"\xff\"\n");
    input.extend_from_slice(long.as_bytes());
    input.extend_from_slice(format!("Content-Length: {}\r\n\r\n", second.len()).as_bytes());
    input.extend_from_slice(second);
    input.extend_from_slice(PING.trim_end().as_bytes());

    let mut input = &input[..];
    let mut next = || {
        let message = read_message(&mut input).unwrap()?;
        Some(message.map(|req| req.id.unwrap()).map_err(|reply| {
            let ResponseBody::Error { error } = reply.body else {
                panic!("expected an error")
            };
            error.code
        }))
    };
    assert_eq!(next(), Some(Ok(json!(1))));
    assert_eq!(next(), Some(Err(-32700)));
    assert_eq!(next(), Some(Err(-32600)));
    assert_eq!(next(), Some(Ok(json!(2))));
    assert_eq!(next(), Some(Ok(json!(9))));
    assert_eq!(next(), None);
}
