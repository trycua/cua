// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

#![cfg(target_os = "linux")]

// Injected only into disposable source exports. Replace capture at the
// publisher, before coalescing, JSON conversion or handoff in either build.
use super::{preview, Live};
use crate::stats::{now, PUBLISHED};
use base64::{engine::general_purpose::STANDARD, Engine};
use std::{
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};

pub(super) fn start(live: &mut Live) {
    // No platform cursor or camera work in the synthetic waiting turn.
    live.push = true;
    let fps: u64 = std::env::var("LANE_FPS").unwrap().parse().unwrap();
    if fps == 0 {
        return;
    }
    let image = std::fs::read(std::env::var("LANE_JPEG").unwrap()).unwrap();
    let image = Arc::new(serde_json::json!({
        "type":"image", "mimeType":"image/jpeg", "data": STANDARD.encode(image)
    }));
    let feed = live.preview.clone();
    std::thread::spawn(move || {
        while !feed.demand.borrow().subscribed {
            if feed.latest.is_closed() {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let start = Instant::now();
        let mut i = 0;
        while !feed.latest.is_closed() {
            let deadline = start + Duration::from_nanos(i * 1_000_000_000 / fps);
            std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
            feed.latest.send_replace(Some(preview::Frame {
                sequence: now(),
                window: 7,
                repaints: i,
                at: tokio::time::Instant::now(),
                image: image.clone(),
            }));
            PUBLISHED.fetch_add(1, Ordering::Relaxed);
            // Never make up missed deadlines by delivering a burst.
            i = (i + 1).max(start.elapsed().as_nanos() as u64 * fps / 1_000_000_000);
        }
    });
}
