// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use cua_driver_core::ipc::lanes::{Receiver, SLOTS};
use image::{codecs::png::PngEncoder, ExtendedColorType, ImageEncoder};
use std::time::Duration;
use tokio::io::BufReader;

fn png() -> String {
    let mut bytes = Vec::new();
    PngEncoder::new(&mut bytes)
        .write_image(&[127; 16 * 16 * 3], 16, 16, ExtendedColorType::Rgb8)
        .unwrap();
    STANDARD.encode(bytes)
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
        out.update(preview::Update::Preview(Some(preview::Frame {
            window: 9,
            sequence: width.into(),
            at: tokio::time::Instant::now().into_std(),
            repaints: 0,
            payload: Arc::new(
                json!({"type":"image","mimeType":"image/jpeg","data":STANDARD.encode(&jpeg)}),
            ),
        })))
        .unwrap();
        let record = tokio::time::timeout(Duration::from_secs(2), input.receive())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let Event::Frame { frame, .. } = record.message else {
            panic!("expected JPEG")
        };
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
    out.update(preview::Update::Preview(Some(preview::Frame {
        window: 7,
        sequence: 8,
        at: tokio::time::Instant::now().into_std(),
        repaints: 2,
        payload: Arc::new(image.clone()),
    })))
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
            tx.send(serde_json::from_value(req)).await.unwrap();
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
