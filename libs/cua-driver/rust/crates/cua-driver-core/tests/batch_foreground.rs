// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_contract::Platform;
use cua_driver_core::{
    desktop_state::{desktop, spawn_blocking, Dispatch, Mode, Window, Worker},
    protocol::ToolResult,
    restrictions::PermissionMode,
    wire::{Operation, Wire},
};
use serde_json::json;
use std::sync::{Arc, Mutex};

// Isolate the process-wide desktop. The key handler uses the real loan and
// input admission, substituting a log for the native focus and key events.
#[tokio::test]
async fn foreground_runs_share_one_handback_including_on_drop() {
    static EVENTS: Mutex<Vec<(&str, u64)>> = Mutex::new(Vec::new());
    static FIRST: tokio::sync::Notify = tokio::sync::Notify::const_new();

    fn press(args: serde_json::Value) -> ToolResult {
        let dispatch = Dispatch::current();
        let target = dispatch.target();
        let id = target.id;
        if args["delivery_mode"] != "foreground" {
            assert!(dispatch.focus_guard().is_none());
            return ToolResult::text("background");
        }
        // After the first key the target itself is now in front. The next
        // worker must keep the original restore callback and its prior.
        let user = Window { pid: 99, id: 1 };
        let (prior, mode) = match dispatch.focus_guard() {
            Some((Mode::Borrowed, held)) if held == target => (target, Mode::Active),
            None => (user, Mode::Borrowed),
            other => panic!("unexpected prior loan: {other:?}"),
        };
        let worker = Worker::begin(target, prior, mode, move |_| {
            assert_eq!(prior, user);
            EVENTS.lock().unwrap().push(("restore", id));
            Ok(())
        })
        .unwrap();
        if worker.first {
            EVENTS.lock().unwrap().push(("activate", id));
        }
        worker.validate(|| Ok(())).unwrap();
        worker.run(|| dispatch.admit()).unwrap();
        let event = if dispatch.shares_foreground(target) {
            "shared"
        } else {
            "single"
        };
        EVENTS.lock().unwrap().push((event, id));
        if args["key"] == "down" {
            FIRST.notify_one();
        }
        if args["key"] == "escape" {
            return ToolResult::error("test refusal");
        }
        ToolResult::text("sent")
    }

    let take = || std::mem::take(&mut *EVENTS.lock().unwrap());
    let mut wire = Wire::new();
    wire.mode = PermissionMode::Unrestricted;
    wire.lock_probe = Some(Arc::new(|_| Ok(())));
    wire.register_session_tools();
    let key = Operation::PressKey.definition(Platform::Macos);
    wire.register_handler(key, |args| async move {
        spawn_blocking(move || press(args)).await.unwrap()
    });

    let mut args = json!({"pid":42, "window_id":7, "delivery_mode":"foreground", "key":"up"});
    let result = wire.invoke("press_key", args.clone()).await;
    assert_ne!(result.is_error, Some(true), "{result:?}");
    assert_eq!(take(), [("activate", 7), ("single", 7), ("restore", 7)]);

    args.as_object_mut().unwrap().remove("key");
    let key = json!({"press_key":{"key":"up"}});
    args["steps"] = json!(vec![key.clone(); 10]);
    let result = wire.invoke("run_steps", args.clone()).await;
    assert_ne!(result.is_error, Some(true), "{result:?}");
    let mut expected = vec![("activate", 7)];
    expected.extend([("shared", 7); 10]);
    expected.push(("restore", 7));
    assert_eq!(take(), expected);

    // Each gap exceeds the idle limit. A different target or a background
    // action must give focus back before sleeping, without expiring the run.
    args["delay_ms"] = json!(300);
    args["steps"] = json!([key, {"press_key":{"key":"up","window_id":8}},
        {"press_key":{"key":"up","delivery_mode":"background"}}]);
    let result = wire.invoke("run_steps", args.clone()).await;
    assert_ne!(result.is_error, Some(true), "{result:?}");
    assert_eq!(
        take(),
        [
            ("activate", 7),
            ("single", 7),
            ("restore", 7),
            ("activate", 8),
            ("single", 8),
            ("restore", 8)
        ]
    );

    args["delay_ms"] = json!(0);
    args["steps"] = json!([key, {"press_key":{"key":"escape"}}, key]);
    assert_eq!(
        wire.invoke("run_steps", args.clone()).await.is_error,
        Some(true)
    );
    assert_eq!(
        take(),
        [
            ("activate", 7),
            ("shared", 7),
            ("shared", 7),
            ("restore", 7)
        ]
    );

    args["delay_ms"] = json!(100);
    args["steps"] = json!([{"press_key":{"key":"down"}}, key]);
    tokio::select! {
        reply = wire.invoke("run_steps", args) => panic!("completed before drop: {reply:?}"),
        () = FIRST.notified() => {}
    }
    desktop().drain_cancelled().await.unwrap();
    assert_eq!(take(), [("activate", 7), ("shared", 7), ("restore", 7)]);
}
