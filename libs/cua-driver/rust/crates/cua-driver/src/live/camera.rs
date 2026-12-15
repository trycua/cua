// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Sample independently of model turns. No action tokens, disk, frame queue,
//! or catch-up bursts. A slow reader sees at most the last four changes.

use super::{call, image, structured, Driver};
use anyhow::{ensure, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::VecDeque, sync::Arc, time::Duration};
use tokio::{sync::watch, task::JoinHandle, time::Instant};

const PERIOD: Duration = Duration::from_millis(160);
const IDLE: Duration = Duration::from_secs(45);

#[derive(Clone, Default)]
pub struct Film {
    pub sequence: u64,
    pub samples: u64,
    sampled_at: Option<Instant>,
    pub recent: VecDeque<(Instant, Arc<Value>)>,
    pub ended: bool,
}

impl Film {
    fn push(&mut self, at: Instant, frame: Value) {
        self.samples += 1;
        self.sampled_at = Some(at);
        if self.recent.back().is_some_and(|(_, f)| **f == frame) {
            return;
        }
        if self.recent.len() == 4 {
            self.recent.pop_front();
        }
        self.sequence += 1;
        self.recent.push_back((at, Arc::new(frame)));
    }

    pub fn replay(&self, output: &mut Vec<Value>) {
        for (at, frame) in &self.recent {
            output.push(json!({"type":"text","text":format!("Historical preview, {} ms ago. Do not use for input.", at.elapsed().as_millis())}));
            output.push((**frame).clone());
        }
    }
}

fn digest(frame: &Value) -> [u8; 32] {
    Sha256::digest(frame["data"].as_str().unwrap_or_default().as_bytes()).into()
}

pub struct Camera {
    pub window: u64,
    pub film: watch::Receiver<Film>,
    anchor: [u8; 32],
    worker: JoinHandle<()>,
}

impl Camera {
    pub fn start(driver: Driver, pid: u32, window: u64, frame: &Value) -> Self {
        let (send, film) = watch::channel(Film::default());
        let worker = tokio::spawn(async move {
            let deadline = Instant::now() + IDLE;
            while Instant::now() < deadline && !send.is_closed() {
                let at = Instant::now();
                let Ok(Ok(frame)) =
                    tokio::time::timeout_at(deadline, preview(&driver, pid, window)).await
                else {
                    break;
                };
                send.send_modify(|film| film.push(at, frame));
                tokio::time::sleep_until(at + PERIOD).await;
            }
            send.send_modify(|film| {
                film.ended = true;
                film.recent.clear();
            });
        });
        Self {
            window,
            film,
            anchor: digest(frame),
            worker,
        }
    }

    // Ask the already running sampler for a frame *started* after
    // receipt of the program. Never aim with preview pixels.
    pub async fn still_current(&mut self) -> bool {
        let start = Instant::now();
        let sample = self
            .film
            .wait_for(|f| f.ended || f.sampled_at.is_some_and(|at| at >= start));
        matches!(tokio::time::timeout(Duration::from_millis(1500),sample).await,
            Ok(Ok(f)) if !f.ended && f.recent.back().is_some_and(|(_,frame)|digest(frame)==self.anchor))
    }

    pub async fn wait_for_change(&mut self, ms: u64) {
        let _ = tokio::time::timeout(
            Duration::from_millis(ms),
            self.film.wait_for(|f| {
                f.ended
                    || f.sequence > 1
                    || f.recent
                        .back()
                        .is_some_and(|(_, frame)| digest(frame) != self.anchor)
            }),
        )
        .await;
    }

    pub async fn close(self) {
        self.worker.abort();
        let _ = self.worker.await;
    }
}

pub async fn preview(driver: &Driver, pid: u32, window: u64) -> Result<Value> {
    let result = call(
        driver,
        "get_window_state",
        json!({
            "pid":pid, "window_id":window, "session":"live-preview", "display_only":true,
            "include_screenshot":true,"include_accessibility_tree":false,"max_image_dimension":1024
        }),
    )
    .await?;
    ensure!(
        !result.is_error && structured(&result)?["display_only"] == true,
        "preview unavailable"
    );
    image(&result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_changes_survive_a_return_to_the_same_frame() {
        let mut film = Film::default();
        for n in [0, 0, 1, 2, 3, 2, 2] {
            film.push(Instant::now(), json!(n));
        }
        assert_eq!((film.samples, film.sequence), (7, 5));
        assert_eq!(
            film.recent
                .iter()
                .map(|(_, x)| x.as_u64().unwrap())
                .collect::<Vec<_>>(),
            [1, 2, 3, 2]
        );
    }

    #[tokio::test]
    async fn pixel_guard_requires_a_new_sample_even_when_cached_pixels_match() {
        let matching = json!({"data":"same"});
        let mut film = Film::default();
        film.push(Instant::now(), matching.clone());
        let (sender, receiver) = watch::channel(film);
        let mut camera = Camera {
            window: 1,
            film: receiver,
            anchor: digest(&matching),
            worker: tokio::spawn(std::future::pending()),
        };
        let sample = camera.still_current();
        tokio::pin!(sample);
        tokio::select! {
            biased;
            _=&mut sample=>panic!("accepted a cached preview"),
            _=tokio::task::yield_now()=>{}
        }
        sender.send_modify(|f| f.push(Instant::now(), json!({"data":"changed"})));
        assert!(!sample.await);
    }
}
