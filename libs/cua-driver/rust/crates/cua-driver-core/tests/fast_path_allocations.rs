// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Resource regressions for the turn-based image and tree hot paths.
//! The counting allocator lives in this test binary only, not in benchmarks
//! or in the shipped driver. Counters are local to the invoking test thread.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use cua_driver_core::image_utils::encode_rgba_to_png;
use cua_driver_core::protocol::Content;
use cua_driver_core::window_state_view::{apply, ViewContext, ViewKey, ViewOptions};
use image::{DynamicImage, ImageBuffer, ImageFormat};
use serde_json::json;

#[derive(Clone, Copy, Default, Debug)]
struct Allocations {
    calls: usize,
    bytes: usize,
}

thread_local! {
    static COUNT: Cell<Option<Allocations>> = const { Cell::new(None) };
}

struct CountingAllocator;

fn record(size: usize) {
    let _ = COUNT.try_with(|count| {
        if let Some(mut value) = count.get() {
            value.calls += 1;
            value.bytes += size;
            count.set(Some(value));
        }
    });
}

// SAFETY: every operation delegates the original pointer/layout unchanged to
// System. The thread-local counter neither allocates nor changes ownership.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = System.alloc(layout);
        if !pointer.is_null() {
            record(layout.size());
        }
        pointer
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let pointer = System.alloc_zeroed(layout);
        if !pointer.is_null() {
            record(layout.size());
        }
        pointer
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let pointer = System.realloc(pointer, layout, size);
        if !pointer.is_null() {
            record(size);
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        System.dealloc(pointer, layout);
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn allocations<T>(run: impl FnOnce() -> T) -> (T, Allocations) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            COUNT.with(|count| count.set(None));
        }
    }
    COUNT.with(|count| {
        assert!(count.get().is_none(), "allocation probes must not nest");
        count.set(Some(Allocations::default()));
    });
    let _reset = Reset;
    let result = run();
    let count = COUNT.with(|count| count.get().unwrap());
    (result, count)
}

/// The original owned-buffer encoder, kept only as a byte/allocation oracle.
fn owned_png(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
    let image = ImageBuffer::from_raw(width, height, rgba.to_vec()).unwrap();
    let mut bytes = Vec::new();
    DynamicImage::ImageRgba8(image)
        .write_to(&mut std::io::Cursor::new(&mut bytes), ImageFormat::Png)
        .unwrap();
    bytes
}

#[test]
fn rgba_png_encoding_avoids_a_frame_sized_copy() {
    let (width, height) = (257u32, 129u32);
    let rgba: Vec<u8> = (0..width * height * 4)
        .map(|index| (index.wrapping_mul(37) % 251) as u8)
        .collect();
    let (expected, owned) = allocations(|| owned_png(&rgba, width, height));
    let (actual, borrowed) = allocations(|| encode_rgba_to_png(&rgba, width, height).unwrap());
    assert_eq!(actual, expected, "the PNG wire bytes must not change");
    assert!(
        borrowed.bytes + rgba.len() <= owned.bytes,
        "encoding a borrowed frame must avoid its full copy: borrowed={borrowed:?}, owned={owned:?}, frame_bytes={}",
        rgba.len()
    );
}

#[test]
fn rgba_png_bytes_and_error_messages_match_the_owned_encoder() {
    for (width, height) in [(1, 1), (3, 7), (17, 19), (256, 128)] {
        for alpha in [0, 1, 128, 254, 255] {
            let rgba: Vec<u8> = (0..width * height)
                .flat_map(|index| [index as u8, (index * 7) as u8, (index * 13) as u8, alpha])
                .collect();
            assert_eq!(
                encode_rgba_to_png(&rgba, width, height).unwrap(),
                owned_png(&rgba, width, height),
                "{width}x{height}, alpha={alpha}"
            );
        }
    }
    for (bytes, width, height) in [(vec![], 1, 1), (vec![0; 5], 1, 1)] {
        let expected = format!(
            "encode_rgba_to_png: buffer size {} != w({width}) * h({height}) * 4",
            bytes.len()
        );
        assert_eq!(
            encode_rgba_to_png(&bytes, width, height)
                .unwrap_err()
                .to_string(),
            expected
        );
    }
}

#[test]
fn identical_since_latest_does_not_allocate_per_tree_row() {
    let options = ViewOptions::from_args(&json!({"since": "latest"})).unwrap();
    let initial = ViewOptions::from_args(&json!({})).unwrap();
    let mut calls = Vec::new();
    for rows in [250, 2000] {
        let markdown = (0..rows)
            .map(|index| format!("  - [{index}] AXButton \"Button {index}\" [id=button{index}]\n"))
            .collect::<String>();
        let context = ViewContext {
            pid: 9650 + rows as i64,
            window_id: 1,
            key: ViewKey {
                query: None,
                max_elements: rows,
                max_depth: Some(25),
            },
            focus_probe: Some(&|| Some("[1] AXButton \"Button 1\"".to_owned())),
        };
        let mut before = json!({"snapshot_id": format!("allocation-{rows}-old"), "tree_markdown": markdown, "elements": []});
        let mut content = vec![Content::text(format!(
            "window_id=1 elements={rows}\n\n{markdown}"
        ))];
        apply(&initial, &context, &mut content, &mut before);
        let revision = before["ui_tree_revision"].clone();
        let mut after = json!({"snapshot_id": format!("allocation-{rows}-new"), "tree_markdown": markdown, "elements": []});
        let mut content = vec![Content::text(format!(
            "window_id=1 elements={rows}\n\n{markdown}"
        ))];
        let (_, count) = allocations(|| apply(&options, &context, &mut content, &mut after));
        assert_eq!(after["since_status"], "no_change");
        assert_eq!(after["ui_tree_revision"], revision);
        assert_eq!(after["focused_element"], "[1] AXButton \"Button 1\"");
        assert_eq!(after["since"], format!("allocation-{rows}-old"));
        assert_eq!(
            after["diff_counts"],
            json!({"added": 0, "changed": 0, "removed": 0})
        );
        calls.push(count.calls);
    }
    // The response/store still copy the whole markdown; those allocations
    // grow in bytes, not in count. Allow map growth without allowing Row churn.
    assert!(
        calls[1] <= calls[0] + 32,
        "identical trees should not parse/allocate every row twice: allocation calls {calls:?}"
    );
}
