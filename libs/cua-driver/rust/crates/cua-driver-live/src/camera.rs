// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A window subscription survives model turns. One publisher, a four-frame
//! history, no catch-up bursts. Only a fresh actor view can extend the lease.
//! The event watch only wakes capture, and capture runs only on demand. A
//! failed capture publishes nothing and never ends the watch or its view.

use super::{
    frame::{self, LiveFrame},
    preview,
    source::{Media, Source},
    window_image, Driver, Journal,
};
use anyhow::{ensure, Context, Result};
use cua_driver_core::desktop_state::{CaptureCheck, Dispatch};
use cua_driver_core::image_defaults::ImageDefaults;
use cua_driver_core::image_utils::{RgbaFrame, ScreenshotEncoding};
use serde_json::{json, Value};
use std::{collections::VecDeque, sync::Arc, time::Duration};
use tokio::{
    sync::watch,
    task::JoinHandle,
    time::{sleep, sleep_until, Instant},
};

const FALLBACK: Duration = Duration::from_millis(160);
const MIN_PERIOD: Duration = Duration::from_millis(80);
const CARET_BLINK_WAIT: Duration = Duration::from_millis(1200);
pub(super) const FIRST_FRAME: Duration = Duration::from_millis(450);

/// The SDK sizes the native pixels once and maps the actor's input coordinates.
/// The selected encoding applies only to images sent to the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Capture {
    pub max_dim: u32,
    pub encoding: ScreenshotEncoding,
}

impl Default for Capture {
    fn default() -> Self {
        Self {
            max_dim: 1024,
            encoding: ScreenshotEncoding::Png,
        }
    }
}

impl Capture {
    pub fn parse(args: &Value, defaults: ImageDefaults) -> Result<Self> {
        let max_dim = match args.get("max_width").filter(|n| !n.is_null()) {
            None => Self::default().max_dim,
            Some(n) => n
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n > 0)
                .context("max_width must be a positive integer")?,
        };
        let encoding = defaults.encoding(args).map_err(anyhow::Error::msg)?;
        Ok(Self { max_dim, encoding })
    }

    pub fn apply(self, args: &mut Value) {
        args["max_image_dimension"] = json!(self.max_dim);
    }
}

const HEARTBEAT: Duration = Duration::from_secs(3);
const IDLE: Duration = Duration::from_secs(300);
const HISTORY: usize = 4;

#[derive(Clone, Default)]
pub struct Film {
    pub sequence: u64,
    pub samples: u64,
    sampled_at: Option<Instant>,
    latest: Option<[u8; 32]>,
    check: CaptureCheck,
    recent: VecDeque<(Instant, Arc<RgbaFrame>)>,
    // Why the latest capture attempt produced no frame, such as a modal.
    fault: Option<String>,
    ended: bool,
}

impl Film {
    fn fail(&mut self, at: Instant, reason: String) {
        self.sampled_at = Some(at);
        self.fault = Some(reason);
        // A refusal revokes the old history. Republish a freshly admitted
        // frame even when its pixel digest is unchanged after an unlock.
        self.recent.clear();
        self.latest = None;
        self.check = CaptureCheck::default();
    }

    fn push(&mut self, at: Instant, frame: LiveFrame) -> Option<Arc<RgbaFrame>> {
        self.samples += 1;
        self.sampled_at = Some(at);
        self.fault = None;
        let LiveFrame { hash, pixels } = frame;
        if self.latest.replace(hash) == Some(hash) {
            return None;
        }
        if self.recent.len() == HISTORY {
            self.recent.pop_front();
        }
        self.sequence += 1;
        self.recent.push_back((at, pixels.clone()));
        Some(pixels)
    }

    async fn replay(&self, log: &mut Journal, capture: Capture) -> Result<()> {
        if !self.check.allows_replay().await {
            return Ok(());
        }
        for (i, (at, frame)) in self.recent.iter().enumerate() {
            let sequence = self.sequence - self.recent.len() as u64 + i as u64 + 1;
            log.push(format!(
                "Historical preview #{sequence}, {} ms ago. Do not use for input.",
                at.elapsed().as_millis()
            ));
            log.image(capture.encode(frame.clone()).await?);
        }
        Ok(())
    }
}

struct Feed(preview::Publisher);

impl Feed {
    fn clear(&self) {
        self.0.latest.send_if_modified(|last| last.take().is_some());
        self.0.state.send_if_modified(|last| last.take().is_some());
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.clear();
    }
}

// One actor per connection. Release demand on timeout, cancellation and
// Stop as well as success, without affecting a concurrent viewer.
struct Reading(watch::Sender<preview::Demand>);

impl Reading {
    fn start(demand: &watch::Sender<preview::Demand>) -> Self {
        demand.send_modify(|d| d.actor = Some(Instant::now()));
        Self(demand.clone())
    }
}

impl Drop for Reading {
    fn drop(&mut self) {
        self.0.send_modify(|d| d.actor = None);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum TargetMatch {
    Match,
    /// Only a single narrow, vertically contiguous caret-shaped bar differed
    /// inside each mismatched target crop. Carries a digest of the mismatched
    /// crops so `verify_pixels` waits for the exact original pixels to return
    /// without accepting a third state inside any target crop.
    CaretBlink([u8; 32]),
    Changed,
}

fn crop_caret_shaped(
    before: &RgbaFrame,
    after: &RgbaFrame,
    left: u32,
    top: u32,
    w: u32,
    h: u32,
) -> Option<bool> {
    // Standard 1 px carets (up to 3 px for HiDPI scaling or thicker cursor
    // settings). Allow a 2 px stub when a neighboring field's caret is clipped
    // by the crop's top or bottom edge; otherwise require at least 6 px so
    // isolated 1x1 pixels and tiny changes fail immediately.
    const MAX_CARET_WIDTH: u32 = 3;
    const MIN_CARET_HEIGHT: u32 = 6;
    const MIN_EDGE_CARET_HEIGHT: u32 = 2;
    const MAX_CARET_HEIGHT: u32 = 48;

    let mut min_x = u32::MAX;
    let mut max_x = 0u32;
    let mut min_y = u32::MAX;
    let mut max_y = 0u32;
    let mut rows_with_diff = 0u32;

    for y in top..top + h {
        let mut row_changed = false;
        for x in left..left + w {
            if before.rgba_at(x, y) != after.rgba_at(x, y) {
                row_changed = true;
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                if max_x - min_x + 1 > MAX_CARET_WIDTH {
                    return None;
                }
            }
        }
        if row_changed {
            min_y = min_y.min(y);
            max_y = max_y.max(y);
            rows_with_diff += 1;
            if max_y - min_y + 1 != rows_with_diff || rows_with_diff > MAX_CARET_HEIGHT {
                return None;
            }
        }
    }

    if rows_with_diff == 0 {
        return Some(false);
    }
    let touches_edge = min_y == top || max_y + 1 == top + h;
    let min_height = if touches_edge {
        MIN_EDGE_CARET_HEIGHT
    } else {
        MIN_CARET_HEIGHT
    };
    if rows_with_diff < min_height {
        return None;
    }
    Some(true)
}

fn compare_targets(before: &RgbaFrame, after: &RgbaFrame, points: &[[u32; 2]]) -> TargetMatch {
    // A 65-pixel square in the same image coordinates the actor used.
    const RADIUS: u32 = 32;
    let (width, height) = (before.width, before.height);
    if (width, height) != (after.width, after.height) {
        return TargetMatch::Changed;
    }
    let mut any_caret = false;
    for &[x, y] in points {
        if x >= width || y >= height {
            return TargetMatch::Changed;
        }
        let left = x.saturating_sub(RADIUS);
        let top = y.saturating_sub(RADIUS);
        let w = x.saturating_add(RADIUS + 1).min(width) - left;
        let h = y.saturating_add(RADIUS + 1).min(height) - top;
        match crop_caret_shaped(before, after, left, top, w, h) {
            Some(false) => {}
            Some(true) => any_caret = true,
            None => return TargetMatch::Changed,
        }
    }
    if !any_caret {
        return TargetMatch::Match;
    }
    let mut hasher = blake3::Hasher::new();
    for &[x, y] in points {
        let left = x.saturating_sub(RADIUS);
        let top = y.saturating_sub(RADIUS);
        let w = x.saturating_add(RADIUS + 1).min(width) - left;
        let h = y.saturating_add(RADIUS + 1).min(height) - top;
        hasher.update(&left.to_le_bytes());
        hasher.update(&top.to_le_bytes());
        hasher.update(&w.to_le_bytes());
        hasher.update(&h.to_le_bytes());
        for py in top..top + h {
            for px in left..left + w {
                hasher.update(&after.rgba_at(px, py));
            }
        }
    }
    TargetMatch::CaretBlink(hasher.finalize().into())
}

#[derive(Debug, PartialEq, Eq)]
pub enum FrameCheck {
    /// Match the image dimensions and each static target. A scroll-only
    /// plan has no static targets and still needs matching dimensions.
    Points(Vec<[u32; 2]>),
    #[cfg(feature = "experimental-realtime")]
    WaitForAnchor,
    Surface,
}

impl FrameCheck {
    /// The check compares the view's original pixels before the first input.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub fn is_anchor(&self) -> bool {
        *self != Self::Surface
    }
}

pub struct Camera {
    pub window: u64,
    pub settings: Capture,
    pub backend: &'static str,
    pub media: Media,
    film: watch::Receiver<Film>,
    lease: watch::Sender<Instant>,
    request: watch::Sender<preview::Demand>,
    // The actor keeps its lossless anchor even after it leaves preview history.
    anchor: Option<LiveFrame>,
    // Frames can arrive between reporting the previous film and issuing
    // the next actor view. Account for them without waking that view's wait.
    reported: (u64, u64),
    view_sequence: u64,
    worker: JoinHandle<()>,
}

async fn expired(mut lease: watch::Receiver<Instant>) {
    loop {
        let deadline = *lease.borrow_and_update() + IDLE;
        tokio::select! {
            _=sleep_until(deadline)=>return,
            update=lease.changed()=>if update.is_err(){return},
        }
    }
}

// source.run keeps draining native signals even while the SDK sleeps.
// An actor request must wake a quiet subscribed stream immediately, even
// when it arrives during an older capture. Polls coalesce at MIN_PERIOD.
async fn next_read(
    demand: &mut watch::Receiver<preview::Demand>,
    changes: &mut watch::Receiver<u64>,
    polls: &mut u64,
    last: Option<Instant>,
    period: Duration,
) -> bool {
    loop {
        let interest = *demand.borrow_and_update();
        if interest.actor.is_none() && !interest.subscribed && interest.polls == *polls {
            if demand.changed().await.is_err() {
                return false;
            }
            continue;
        }
        if let Some(at) = last {
            if interest.actor.is_none_or(|start| start <= at) {
                tokio::select! {
                    _ = demand.changed() => continue,
                    _ = async {
                        if interest.polls == *polls {
                            tokio::select! {
                                _ = sleep_until(at + period) => {},
                                _ = changes.changed() => {},
                            }
                        }
                        sleep_until(at + MIN_PERIOD).await;
                    } => {}
                }
            }
        }
        *polls = interest.polls;
        return true;
    }
}

impl Drop for Camera {
    // A Stop can drop a turn mid-plan. Never leave its capture running.
    fn drop(&mut self) {
        self.worker.abort();
    }
}

impl Camera {
    /// Watch the window before minting its first view. Starting a stream
    /// can change decorations, bounds and the window list.
    pub async fn open(
        driver: &Driver,
        window: u64,
        publisher: preview::Publisher,
        retry: bool,
        settings: Capture,
    ) -> Result<Self> {
        let source = Source::prepare(driver, window, retry).await?;
        let driver = driver.clone();
        let period = if source.sampled() {
            FALLBACK
        } else {
            HEARTBEAT
        };
        let Source {
            name: backend,
            media,
            mut changes,
            run,
        } = source;
        let (send, film) = watch::channel(Film::default());
        let (lease, lifetime) = watch::channel(Instant::now());
        let request = publisher.demand.clone();
        let mut demand = request.subscribe();
        let mut polls = demand.borrow().polls;
        let feed = Feed(publisher);
        let worker = tokio::spawn(async move {
            let feed = feed;
            let capture = async {
                let mut last = None;
                loop {
                    if !next_read(&mut demand, &mut changes, &mut polls, last, period).await {
                        return;
                    }
                    let repaints = *changes.borrow_and_update();
                    let at = Instant::now();
                    last = Some(at);
                    let (read, check) = Dispatch::with_capture_check(capture_frame(|| {
                        read_preview(&driver, window, Some(&feed.0), settings)
                    }))
                    .await;
                    let frame = match read {
                        Ok(frame) => frame,
                        // A lost process ends the watch. Anything else is
                        // reported to the next check and retried on demand.
                        Err(_) if driver.target.verify().is_err() => return,
                        Err(error) => {
                            feed.clear();
                            send.send_modify(|film| film.fail(at, error.to_string()));
                            continue;
                        }
                    };
                    send.send_modify(|film| {
                        film.check = check.clone();
                        if let Some(image) = film.push(at, frame) {
                            feed.0.latest.send_replace(Some(preview::Frame {
                                window,
                                sequence: film.sequence,
                                repaints,
                                at: at.into_std(),
                                payload: image,
                                check,
                            }));
                        }
                    });
                }
            };
            tokio::select! {
                biased;
                _=expired(lifetime)=>{},
                _=run=>{},
                _=capture=>{},
            }
            send.send_modify(|f| {
                f.ended = true;
                f.recent.clear();
            });
        });
        Ok(Self {
            window,
            settings,
            backend,
            media,
            film,
            lease,
            request,
            anchor: None,
            reported: (0, 0),
            view_sequence: 0,
            worker,
        })
    }

    /// A cold capture can race the first paint. Wait only after a missing
    /// first image, never on the successful path or after a policy refusal.
    /// A preview is just a wakeup: the actor still needs its own fresh read.
    pub async fn first_frame(&mut self) {
        if self.anchor.is_none() && self.film.borrow().samples == 0 {
            let _reading = Reading::start(&self.request);
            let _ = tokio::time::timeout(
                FIRST_FRAME,
                self.film
                    .wait_for(|f| f.samples > 0 || f.ended || f.fault.is_some()),
            )
            .await;
        }
    }

    /// Whether the window's own repaints reach the desktop state.
    pub fn streams(&self) -> bool {
        self.backend != "sampled"
    }

    pub fn ended(&self) -> bool {
        self.worker.is_finished()
            || self.film.borrow().ended
            || self.lease.borrow().elapsed() >= IDLE
    }

    /// Stream exit and lease expiry both publish the terminal film state.
    /// A worker panic closes the sender, which also ends this wait.
    pub async fn wait_for_end(&self) {
        if !self.ended() {
            let _ = self.film.clone().wait_for(|film| film.ended).await;
        }
    }

    /// Bind a new view's frame. True for the first view of this watch.
    pub fn renew(&mut self, frame: &LiveFrame) -> bool {
        self.view_sequence = self.film.borrow().sequence;
        self.lease.send_replace(Instant::now());
        self.anchor.replace(frame.clone()).is_none()
    }

    /// Why the latest capture after this view failed, until a capture succeeds.
    pub fn fault(&self) -> Option<String> {
        let from = *self.lease.borrow();
        let film = self.film.borrow();
        film.sampled_at
            .is_some_and(|at| at >= from)
            .then(|| film.fault.clone())
            .flatten()
    }

    pub async fn report(&mut self, log: &mut Journal, replay: Option<Capture>) -> Result<()> {
        let film = self.film.borrow().clone();
        let ended = self.ended();
        let samples = film.samples - self.reported.0;
        let changes = film.sequence - self.reported.1;
        self.reported = (film.samples, film.sequence);
        let lost = changes.saturating_sub(HISTORY as u64);
        let first = film.sequence - film.recent.len() as u64 + 1;
        let frames: Vec<_> = film
            .recent
            .iter()
            .enumerate()
            .map(|(i, (at, _))| json!({"sequence":first + i as u64, "read_ms":log.offset(*at)}))
            .collect();
        log.history = Some(json!({
            "window":self.window, "frames":frames, "overwritten":lost,
            "samples":samples, "new_frames":changes, "ended":ended
        }));
        if let Some(reason) = self.fault() {
            log.push(format!(
                "Preview unavailable for window {}: {reason}",
                self.window
            ));
        }
        if let Some(capture) = replay {
            film.replay(log, capture).await?;
        }
        Ok(())
    }

    pub async fn verify_pixels(&mut self, check: &FrameCheck) -> Result<()> {
        let start = Instant::now();
        let _reading = Reading::start(&self.request);
        let sample = self
            .film
            .wait_for(|f| f.ended || f.sampled_at.is_some_and(|at| at >= start));
        let (mut ended, mut fault, mut latest, image) = {
            let fresh = tokio::time::timeout(Duration::from_millis(1500), sample)
                .await
                .context("verification frame timed out")?
                .context("verification stream closed")?;
            (
                fresh.ended,
                fresh.fault.clone(),
                fresh.latest,
                fresh.recent.back().map(|(_, image)| image.clone()),
            )
        };
        let anchor = self.anchor.as_ref().map(|a| a.hash);
        // A blinking caret may be in its opposite phase. For push clients
        // only, allow one transition back to the *exact* actor frame.
        // Never rebase onto a preview, accept a third image, or retry input.
        #[cfg(feature = "experimental-realtime")]
        if *check == FrameCheck::WaitForAnchor && !ended && fault.is_none() && latest != anchor {
            let other = latest;
            let change = self
                .film
                .wait_for(|f| f.ended || f.fault.is_some() || f.latest != other);
            let next = tokio::time::timeout(Duration::from_secs(1), change)
                .await
                .context("pixels changed")?
                .context("verification stream closed")?;
            ended = next.ended;
            fault = next.fault.clone();
            latest = next.latest;
        }
        #[cfg(not(feature = "experimental-realtime"))]
        let _ = (&mut ended, &mut fault, &mut latest);
        ensure!(!ended, "verification stream ended");
        if let Some(reason) = fault {
            anyhow::bail!("{reason}");
        }
        if *check == FrameCheck::Surface || (anchor.is_some() && latest == anchor) {
            return Ok(());
        }
        // Inspect just the target crops of the exact fresh sample above.
        if let (FrameCheck::Points(points), Some(anchor_data), Some(image)) =
            (check, &self.anchor, image)
        {
            match compare_targets(&anchor_data.pixels, &image, points) {
                TargetMatch::Match => return Ok(()),
                TargetMatch::Changed => {}
                TargetMatch::CaretBlink(first_patch_hash) => {
                    // A blinking caret inside or adjacent to a target crop may
                    // be in its opposite phase. Wait briefly for the exact
                    // original crop pixels to return; never accept a third crop
                    // state, rebase onto a preview, or retry input.
                    let deadline = Instant::now() + CARET_BLINK_WAIT;
                    let mut seen_hash = latest;
                    let mut next_nudge = Instant::now() + FALLBACK;
                    loop {
                        let now = Instant::now();
                        if now >= deadline {
                            break;
                        }
                        let wait_end = deadline.min(next_nudge);
                        let sample = {
                            match tokio::time::timeout_at(
                                wait_end,
                                self.film.wait_for(|f| {
                                    f.ended || f.fault.is_some() || f.latest != seen_hash
                                }),
                            )
                            .await
                            {
                                Ok(Ok(fresh)) => Some((
                                    fresh.ended,
                                    fresh.fault.clone(),
                                    fresh.latest,
                                    fresh.recent.back().map(|(_, img)| img.clone()),
                                )),
                                Ok(Err(_)) => anyhow::bail!("verification stream closed"),
                                Err(_) => None,
                            }
                        };
                        let Some((ended, fault, latest, image)) = sample else {
                            let now = Instant::now();
                            if now < deadline {
                                // If the capture backend did not signal a
                                // caret repaint, request a fresh sample at
                                // the fallback cadence.
                                self.request.send_modify(|d| d.actor = Some(now));
                                next_nudge = now + FALLBACK;
                                continue;
                            }
                            break;
                        };
                        ensure!(!ended, "verification stream ended");
                        if let Some(reason) = fault {
                            anyhow::bail!("{reason}");
                        }
                        if anchor.is_some() && latest == anchor {
                            return Ok(());
                        }
                        let Some(image) = image else {
                            break;
                        };
                        match compare_targets(&anchor_data.pixels, &image, points) {
                            TargetMatch::Match => return Ok(()),
                            TargetMatch::CaretBlink(hash) if hash == first_patch_hash => {
                                seen_hash = latest;
                            }
                            TargetMatch::CaretBlink(_) | TargetMatch::Changed => break,
                        }
                    }
                }
            }
        }
        anyhow::bail!("pixels changed")
    }

    pub async fn wait_for_change(&mut self, duration: Duration) -> bool {
        let _reading = Reading::start(&self.request);
        let from = *self.lease.borrow();
        let anchor = self.anchor.as_ref().map(|a| a.hash);
        tokio::time::timeout(
            duration,
            self.film.wait_for(|f| {
                f.ended
                    || (f.sampled_at.is_some_and(|at| at >= from)
                        && (f.fault.is_some()
                            || f.sequence > self.view_sequence + 1
                            || f.latest.is_some_and(|hash| Some(hash) != anchor)))
            }),
        )
        .await
        .is_ok()
    }

    /// Wait for a *different* frame whose capture started during or after
    /// this edit. An earlier click in the same program can already have
    /// satisfied wait_for_change. A repaint is not proof of a correct edit.
    pub async fn response_since(&mut self, start: Instant, until: Instant) -> bool {
        let _reading = Reading::start(&self.request);
        let anchor = self.anchor.as_ref().map(|a| a.hash);
        let response = self.film.wait_for(|film| {
            film.ended
                || film.recent.back().is_some_and(|(at, _)| {
                    *at >= start && (film.sequence > 1 || film.latest != anchor)
                })
        });
        matches!(tokio::time::timeout_at(until, response).await, Ok(Ok(film)) if !film.ended)
    }

    /// Wait for the worker so its native stream is released before the
    /// next watch opens.
    pub async fn close(mut self) {
        self.worker.abort();
        let _ = (&mut self.worker).await;
    }
}

// Retry only a missing display-only capture. Identity, modal, authorization
// and invalid frame errors are terminal. Never retry a dispatched action.
async fn capture_frame<F, Fut>(mut read: F) -> Result<LiveFrame>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Option<LiveFrame>>>,
{
    if let Some(frame) = read().await? {
        return Ok(frame);
    }
    sleep(MIN_PERIOD).await;
    read().await?.context("preview unavailable")
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
pub async fn preview(driver: &Driver, window: u64) -> Result<LiveFrame> {
    capture_frame(|| read_preview(driver, window, None, Capture::default())).await
}

async fn read_preview(
    driver: &Driver,
    window: u64,
    watch: Option<&preview::Publisher>,
    settings: Capture,
) -> Result<Option<LiveFrame>> {
    let mut args = json!({
        "pid":driver.target.pid, "window_id":window, "session":"live-preview", "display_only":true,
        "include_screenshot":true,"include_accessibility_tree":false
    });
    settings.apply(&mut args);
    let result = frame::read(driver, args).await?;
    let data = result.data;
    ensure!(data["status"] != "refused", "{}", result.text);
    ensure!(data["display_only"] == true, "preview unavailable");
    if let Some(watch) = watch.filter(|_| !result.is_error) {
        watch.observe(driver, window, &data).await;
    }
    if result.frame.is_none() && !data["screenshot_error"].is_null() {
        super::check_surface(window, &data, driver.foreground)?;
        return Ok(None);
    }
    ensure!(!result.is_error, "preview unavailable");
    window_image(window, result.frame.as_ref(), &data, driver.foreground).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel_frame(value: u8) -> LiveFrame {
        LiveFrame::new(Arc::new(RgbaFrame {
            width: 1,
            height: 1,
            format: Default::default(),
            pixels: vec![value, 0, 0, 255],
        }))
        .unwrap()
    }

    #[test]
    fn transient_changes_survive_a_return_to_the_same_frame() {
        let mut film = Film::default();
        for n in [0, 0, 1, 2, 3, 2, 2] {
            film.push(Instant::now(), pixel_frame(n));
        }
        assert_eq!((film.samples, film.sequence), (7, 5));
        assert_eq!(
            film.recent
                .iter()
                .map(|(_, x)| x.pixels[0])
                .collect::<Vec<_>>(),
            [1, 2, 3, 2]
        );
    }

    #[tokio::test]
    async fn replay_encodes_the_same_history_in_the_requested_format() {
        let mut film = Film::default();
        for i in 0..6 {
            film.push(Instant::now(), pixel_frame(i));
        }
        let pixels = film.recent.front().unwrap().1.clone();
        for encoding in [
            ScreenshotEncoding::Png,
            ScreenshotEncoding::Jpeg { quality: 85 },
        ] {
            let mut log = Journal::new(0);
            film.replay(
                &mut log,
                Capture {
                    max_dim: 1,
                    encoding,
                },
            )
            .await
            .unwrap();
            assert_eq!(log.images.len(), HISTORY);
            assert!(log.images.iter().all(|image| image.encoding == encoding));
            assert!(log.content[0]["text"].as_str().unwrap().contains("#3,"));
            assert!(Arc::ptr_eq(&pixels, &film.recent.front().unwrap().1));
        }
    }

    fn camera(matching: &LiveFrame) -> (watch::Sender<Film>, Camera) {
        let mut film = Film::default();
        film.push(Instant::now(), matching.clone());
        let (sender, receiver) = watch::channel(film);
        let mut camera = Camera {
            window: 1,
            settings: Capture::default(),
            backend: "sampled",
            media: Media::Off,
            lease: watch::channel(Instant::now()).0,
            request: watch::Sender::new(preview::Demand::default()),
            reported: (0, 0),
            view_sequence: 0,
            film: receiver,
            anchor: None,
            worker: tokio::spawn(std::future::pending()),
        };
        assert!(camera.renew(matching));
        (sender, camera)
    }

    fn scene(width: u32, changed: Option<[u32; 2]>) -> LiveFrame {
        scene_with_pixels(width, changed.as_slice())
    }

    async fn verify_frame(
        camera: &mut Camera,
        sender: &watch::Sender<Film>,
        check: &FrameCheck,
        frame: LiveFrame,
    ) -> Result<()> {
        let sample = async {
            sender.send_modify(|film| {
                film.push(Instant::now(), frame);
            });
        };
        let (result, ()) = tokio::join!(biased; camera.verify_pixels(check), sample);
        result
    }

    #[tokio::test]
    async fn film_and_anchor_share_pixels_and_ignore_only_padding_and_byte_order() {
        use cua_driver_core::image_utils::PixelFormat::*;
        let make = |format, pixel: [u8; 4]| {
            LiveFrame::new(Arc::new(RgbaFrame {
                width: 3,
                height: 2,
                format,
                pixels: pixel.repeat(6),
            }))
            .unwrap()
        };
        let original = make(Bgrx8, [3, 2, 1, 0]);
        let (sender, mut camera) = camera(&original);
        assert!(Arc::ptr_eq(
            &camera.anchor.as_ref().unwrap().pixels,
            &original.pixels
        ));
        for (format, pixel) in [
            (Bgrx8, [3, 2, 1, 17]),
            (Rgbx8, [1, 2, 3, 41]),
            (Bgra8, [3, 2, 1, 255]),
            (Rgba8, [1, 2, 3, 255]),
        ] {
            verify_frame(
                &mut camera,
                &sender,
                &FrameCheck::Points(vec![[0, 0]]),
                make(format, pixel),
            )
            .await
            .unwrap();
        }
        assert_eq!((sender.borrow().samples, sender.borrow().sequence), (5, 1));
        assert!(Arc::ptr_eq(&sender.borrow().recent[0].1, &original.pixels));
        assert!(!camera.wait_for_change(Duration::from_millis(1)).await);
        let different = make(Bgra8, [3, 2, 1, 254]);
        let check = FrameCheck::Points(vec![[0, 0]]);
        assert!(
            verify_frame(&mut camera, &sender, &check, different.clone())
                .await
                .is_err()
        );
        assert!(camera.wait_for_change(Duration::from_millis(10)).await);
        assert!(!camera.renew(&different));
        assert!(Arc::ptr_eq(
            &camera.anchor.as_ref().unwrap().pixels,
            &different.pixels
        ));
    }

    #[tokio::test]
    async fn a_different_native_format_outside_the_click_does_not_change_its_crop() {
        use cua_driver_core::image_utils::PixelFormat;
        let anchor = LiveFrame::new(Arc::new(RgbaFrame {
            width: 133,
            height: 1,
            format: PixelFormat::Bgrx8,
            pixels: [8, 9, 10, 0].repeat(133),
        }))
        .unwrap();
        let (sender, mut camera) = camera(&anchor);
        let mut other = RgbaFrame {
            width: 133,
            height: 1,
            format: PixelFormat::Rgbx8,
            pixels: [10, 9, 8, 99].repeat(133),
        };
        other.pixels[0] ^= 1;
        let other = LiveFrame::new(Arc::new(other)).unwrap();
        for (x, matches) in [(33, true), (32, false)] {
            let check = FrameCheck::Points(vec![[x, 0]]);
            assert_eq!(
                verify_frame(&mut camera, &sender, &check, other.clone())
                    .await
                    .is_ok(),
                matches
            );
        }
    }

    #[tokio::test]
    async fn animation_outside_a_click_does_not_replace_the_actor_frame() {
        let (sender, mut camera) = camera(&scene(200, None));
        let click = FrameCheck::Points(vec![[50, 50]]);
        // Roll the original frame out of preview history while the actor thinks.
        for x in 0..=HISTORY {
            sender.send_modify(|f| {
                f.push(Instant::now(), scene(200, Some([150 + x as u32, 50])));
            });
        }
        let animated = scene(200, Some([150, 50]));
        verify_frame(&mut camera, &sender, &click, animated.clone())
            .await
            .unwrap();
        assert_eq!(
            verify_frame(
                &mut camera,
                &sender,
                &FrameCheck::Points(vec![[150, 50]]),
                animated,
            )
            .await
            .unwrap_err()
            .to_string(),
            "pixels changed"
        );
    }

    #[tokio::test]
    async fn scrolling_allows_motion_under_the_pointer_but_not_a_resize() {
        let (sender, mut camera) = camera(&scene(200, None));
        let scroll = FrameCheck::Points(vec![]);
        verify_frame(&mut camera, &sender, &scroll, scene(200, Some([50, 50])))
            .await
            .unwrap();
        assert!(
            verify_frame(&mut camera, &sender, &scroll, scene(201, None))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_change_near_any_planned_point_or_a_resize_still_refuses_input() {
        let (sender, mut camera) = camera(&scene(200, None));
        let clicks = FrameCheck::Points(vec![[50, 50], [199, 99]]);
        for frame in [
            scene(200, Some([50, 50])),
            scene(200, Some([45, 57])),
            scene(200, Some([199, 99])),
            scene(201, None),
        ] {
            assert_eq!(
                verify_frame(&mut camera, &sender, &clicks, frame)
                    .await
                    .unwrap_err()
                    .to_string(),
                "pixels changed"
            );
        }
    }

    #[tokio::test]
    async fn a_drag_is_refused_only_for_changes_near_either_end() {
        let drag: crate::program::Action =
            serde_json::from_value(json!({"drag":[40, 50, 260, 50]})).unwrap();
        let drag = FrameCheck::Points(drag.check_points().unwrap());
        let (sender, mut camera) = camera(&scene(400, None));
        // On the path between the ends, and far from both.
        for away in [[150, 50], [390, 10]] {
            verify_frame(&mut camera, &sender, &drag, scene(400, Some(away)))
                .await
                .unwrap();
        }
        for near in [[40, 50], [60, 70], [260, 50], [240, 30]] {
            let changed = verify_frame(&mut camera, &sender, &drag, scene(400, Some(near))).await;
            assert_eq!(
                changed.unwrap_err().to_string(),
                "pixels changed",
                "{near:?}"
            );
        }
    }

    fn scene_with_pixels(width: u32, changed: &[[u32; 2]]) -> LiveFrame {
        let mut pixels = [0, 0, 0, 255].repeat(width as usize * 100);
        for &[x, y] in changed {
            pixels[(y * width + x) as usize * 4] = 255;
        }
        LiveFrame::new(Arc::new(RgbaFrame {
            width,
            height: 100,
            format: Default::default(),
            pixels,
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn caret_blink_inside_target_crop_waits_for_exact_return() {
        let anchor = scene_with_pixels(200, &[]);
        let caret_pixels: Vec<[u32; 2]> = (45..58).map(|y| [40, y]).collect();
        let caret = scene_with_pixels(200, &caret_pixels);
        let mut caret_plus_outside = caret_pixels;
        caret_plus_outside.push([180, 10]);
        let caret_outside = scene_with_pixels(200, &caret_plus_outside);
        let anchor_outside = scene_with_pixels(200, &[[180, 10]]);
        let target = FrameCheck::Points(vec![[50, 50]]);

        // Direct return to the exact anchor frame (e.g. Win32 caret blink back).
        let (sender, mut cam) = camera(&anchor);
        let samples = async {
            sender.send_modify(|f| {
                f.push(Instant::now(), caret.clone());
            });
            tokio::task::yield_now().await;
            sender.send_modify(|f| {
                f.push(Instant::now(), anchor.clone());
            });
        };
        let (res, ()) = tokio::join!(biased; cam.verify_pixels(&target), samples);
        res.unwrap();

        // Unrelated paint outside the crop produces the exact same target-crop
        // caret digest, does not break the wait, and succeeds once the crop
        // itself matches the anchor bit-for-bit.
        assert_eq!(
            compare_targets(&anchor.pixels, &caret.pixels, &[[50, 50]]),
            compare_targets(&anchor.pixels, &caret_outside.pixels, &[[50, 50]]),
        );
        let (sender, mut cam) = camera(&anchor);
        let samples = async {
            sender.send_modify(|f| {
                f.push(Instant::now(), caret.clone());
            });
            tokio::task::yield_now().await;
            sender.send_modify(|f| {
                f.push(Instant::now(), caret_outside);
            });
            tokio::task::yield_now().await;
            sender.send_modify(|f| {
                f.push(Instant::now(), anchor_outside);
            });
        };
        let (res, ()) = tokio::join!(biased; cam.verify_pixels(&target), samples);
        res.unwrap();

        // A caret stub clipped by the top edge of the 65x65 crop (top = 18 for
        // target y = 50, matching a neighboring text box above a button) also
        // waits for exact return.
        let clipped_caret = scene_with_pixels(200, &[[40, 18], [40, 19], [40, 20]]);
        let (sender, mut cam) = camera(&anchor);
        let samples = async {
            sender.send_modify(|f| {
                f.push(Instant::now(), clipped_caret);
            });
            tokio::task::yield_now().await;
            sender.send_modify(|f| {
                f.push(Instant::now(), anchor.clone());
            });
        };
        let (res, ()) = tokio::join!(biased; cam.verify_pixels(&target), samples);
        res.unwrap();
    }

    #[tokio::test]
    async fn non_caret_changes_third_crop_state_and_faults_fail_closed() {
        let anchor = scene_with_pixels(200, &[]);
        let target = FrameCheck::Points(vec![[50, 50]]);

        // 4 px wide bar and vertically gapped bar fail immediately as Changed.
        let wide_bar: Vec<[u32; 2]> = (45..55)
            .flat_map(|y| (40..44).map(move |x| [x, y]))
            .collect();
        let gapped_bar: Vec<[u32; 2]> = (45..50).chain(52..57).map(|y| [40, y]).collect();
        for frame in [
            scene_with_pixels(200, &wide_bar),
            scene_with_pixels(200, &gapped_bar),
        ] {
            assert_eq!(
                compare_targets(&anchor.pixels, &frame.pixels, &[[50, 50]]),
                TargetMatch::Changed
            );
        }

        // A third distinct state inside the crop fails immediately.
        let caret = scene_with_pixels(200, &(45..58).map(|y| [40, y]).collect::<Vec<_>>());
        let shifted = scene_with_pixels(200, &(45..58).map(|y| [45, y]).collect::<Vec<_>>());
        for (next, expected) in [(Some(shifted), "pixels changed"), (None, "modal")] {
            let (sender, mut cam) = camera(&anchor);
            let samples = async {
                sender.send_modify(|f| {
                    f.push(Instant::now(), caret.clone());
                });
                tokio::task::yield_now().await;
                sender.send_modify(|f| match next {
                    Some(frame) => {
                        f.push(Instant::now(), frame);
                    }
                    None => f.fail(Instant::now(), "modal".into()),
                });
            };
            let (res, ()) = tokio::join!(biased; cam.verify_pixels(&target), samples);
            assert_eq!(res.unwrap_err().to_string(), expected);
        }
    }

    #[tokio::test]
    async fn permanent_caret_shaped_change_times_out_and_nudges_capture() {
        let anchor = scene_with_pixels(200, &[]);
        let caret = scene_with_pixels(200, &(45..58).map(|y| [40, y]).collect::<Vec<_>>());
        let target = FrameCheck::Points(vec![[50, 50]]);
        let (sender, mut cam) = camera(&anchor);
        let mut demand = cam.request.subscribe();
        let samples = async {
            let initial_actor = demand.borrow_and_update().actor;
            sender.send_modify(|f| {
                f.push(Instant::now(), caret);
            });
            // Observe at least one fallback nudge after Reading::start.
            let mut nudged = false;
            let _ = tokio::time::timeout(CARET_BLINK_WAIT + FALLBACK, async {
                while demand.changed().await.is_ok() {
                    if let (Some(first), Some(later)) = (initial_actor, demand.borrow().actor) {
                        if later > first {
                            nudged = true;
                            break;
                        }
                    }
                }
            })
            .await;
            nudged
        };
        let (res, nudged) = tokio::join!(biased; cam.verify_pixels(&target), samples);
        assert_eq!(res.unwrap_err().to_string(), "pixels changed");
        assert!(nudged, "expected fallback capture nudge during caret wait");
        assert!(cam.request.borrow().actor.is_none());
    }

    #[tokio::test]
    async fn first_frame_wait_is_bounded_and_never_becomes_an_input_anchor() {
        let (sender, mut camera) = camera(&pixel_frame(10));
        camera.anchor = None;
        sender.send_replace(Film::default());
        let start = Instant::now();
        camera.first_frame().await;
        assert!(start.elapsed() >= FIRST_FRAME);
        assert_eq!(FIRST_FRAME, Duration::from_millis(450));
        let paint = async {
            tokio::task::yield_now().await;
            sender.send_modify(|f| {
                f.push(Instant::now(), pixel_frame(11));
            });
        };
        tokio::time::timeout(Duration::from_millis(200), async {
            tokio::join!(camera.first_frame(), paint);
            camera.first_frame().await;
        })
        .await
        .expect("cold camera must wake on paint");
        assert!(camera.anchor.is_none());
    }

    #[tokio::test]
    async fn idle_cameras_ignore_repaints_and_heartbeats_until_requested() {
        let (publisher, _viewer) = preview::channel();
        let mut demand = publisher.demand.subscribe();
        let (pulse, mut changes) = watch::channel(0);
        let mut polls = 0;
        pulse.send_replace(1);
        let old = Instant::now() - HEARTBEAT;
        let idle = next_read(&mut demand, &mut changes, &mut polls, Some(old), HEARTBEAT);
        assert!(tokio::time::timeout(Duration::ZERO, idle).await.is_err());
        publisher.demand.send_modify(|d| d.polls += 1);
        assert!(next_read(&mut demand, &mut changes, &mut polls, Some(old), HEARTBEAT).await);
        assert_eq!(polls, 1);
        changes.borrow_and_update();
        let idle = next_read(&mut demand, &mut changes, &mut polls, Some(old), HEARTBEAT);
        assert!(tokio::time::timeout(Duration::ZERO, idle).await.is_err());
        publisher.demand.send_modify(|d| d.subscribed = true);
        pulse.send_replace(2);
        assert!(
            next_read(
                &mut demand,
                &mut changes,
                &mut polls,
                Some(Instant::now() - MIN_PERIOD),
                HEARTBEAT
            )
            .await
        );
        changes.borrow_and_update();
        let at = Instant::now() - MIN_PERIOD;
        let reading = Reading::start(&publisher.demand);
        let forced = next_read(&mut demand, &mut changes, &mut polls, Some(at), HEARTBEAT);
        assert!(tokio::time::timeout(Duration::ZERO, forced).await.unwrap());
        drop(reading);
        assert!(demand.borrow().actor.is_none());
        assert!(demand.borrow().subscribed);
    }

    #[tokio::test]
    async fn only_a_missing_capture_gets_one_retry() {
        let mut reads = [None, Some(pixel_frame(9))].into_iter();
        let frame = capture_frame(|| std::future::ready(Ok(reads.next().unwrap())))
            .await
            .unwrap();
        assert_eq!(frame.pixels.pixels[0], 9);
        let mut count = 0;
        let error = capture_frame(|| {
            count += 1;
            std::future::ready(Ok(None))
        })
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "preview unavailable");
        assert_eq!(count, 2);
        let mut count = 0;
        let error = capture_frame(|| {
            count += 1;
            std::future::ready(Err(anyhow::anyhow!("denied")))
        })
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "denied");
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn repaints_during_observation_are_counted_once_but_do_not_wake_a_new_wait() {
        let same = pixel_frame(12);
        let (sender, mut camera) = camera(&same);
        let mut log = Journal::new(0);
        camera.report(&mut log, None).await.unwrap();
        sender.send_modify(|f| {
            for n in 0..5 {
                f.push(Instant::now(), pixel_frame(n));
            }
            f.push(Instant::now(), same.clone());
        });
        assert!(!camera.renew(&same));
        sender.send_modify(|f| {
            f.push(Instant::now(), same.clone());
        });
        assert!(!camera.wait_for_change(Duration::ZERO).await);
        camera.report(&mut log, None).await.unwrap();
        let history = log.history.take().unwrap();
        assert_eq!(history["new_frames"], 6);
        assert_eq!(history["samples"], 7);
        assert_eq!(history["overwritten"], 2);
        assert_eq!(history["frames"][0]["sequence"], 4);
        camera.report(&mut log, None).await.unwrap();
        assert_eq!(log.history.unwrap()["new_frames"], 0);
        assert!(log.content.is_empty());
    }

    #[tokio::test]
    async fn capture_faults_stay_visible_until_a_new_frame_arrives() {
        let frame = pixel_frame(13);
        let (sender, mut camera) = camera(&frame);
        let mut log = Journal::new(0);
        sender.send_modify(|film| film.fail(Instant::now(), "blocked".into()));
        assert!(sender.borrow().recent.is_empty());
        camera
            .report(&mut log, Some(Capture::default()))
            .await
            .unwrap();
        assert_eq!(log.content.len(), 1);
        assert_eq!(
            log.content[0]["text"],
            "Preview unavailable for window 1: blocked"
        );
        sender.send_modify(|film| {
            film.push(Instant::now(), frame);
        });
        camera.report(&mut log, None).await.unwrap();
        assert_eq!(log.content.len(), 1);
        camera
            .report(&mut log, Some(Capture::default()))
            .await
            .unwrap();
        assert!(log.content[1]["text"]
            .as_str()
            .unwrap()
            .contains("Do not use for input"));
    }

    #[tokio::test]
    async fn an_earlier_repaint_and_a_heartbeat_do_not_confirm_a_text_edit() {
        let (sender, mut camera) = camera(&pixel_frame(10));
        let click = pixel_frame(14);
        sender.send_modify(|f| {
            f.push(Instant::now(), click.clone());
        });
        let start = Instant::now();
        sender.send_modify(|f| {
            f.push(Instant::now(), click);
        });
        assert!(!camera.response_since(start, Instant::now()).await);
        sender.send_modify(|f| {
            f.push(Instant::now(), pixel_frame(15));
        });
        assert!(camera.response_since(start, Instant::now()).await);
        sender.send_modify(|f| f.ended = true);
        assert!(!camera.response_since(start, Instant::now()).await);
    }

    #[tokio::test]
    async fn a_failed_capture_refuses_the_next_check_without_ending_the_view() {
        let same = pixel_frame(12);
        let (sender, mut camera) = camera(&same);
        // A fault before the view was minted does not refuse it.
        let earlier = Instant::now() - Duration::from_secs(1);
        sender.send_modify(|f| f.fail(earlier, "preview unavailable".into()));
        camera.lease.send_replace(Instant::now());
        assert_eq!(camera.fault(), None);
        {
            let check = camera.verify_pixels(&FrameCheck::Surface);
            tokio::pin!(check);
            tokio::select! {
                biased;
                _=&mut check=>panic!("accepted a fault from before the check"),
                _=tokio::task::yield_now()=>{}
            }
            sender.send_modify(|f| {
                f.fail(Instant::now(), "a modal dialog blocks this window".into())
            });
            assert_eq!(
                check.await.unwrap_err().to_string(),
                "a modal dialog blocks this window"
            );
        }
        assert_eq!(
            camera.fault().as_deref(),
            Some("a modal dialog blocks this window")
        );
        assert!(camera.wait_for_change(Duration::ZERO).await);
        assert!(!camera.ended());
        // The next good frame clears it, and the anchor still holds.
        sender.send_modify(|f| {
            f.push(Instant::now(), same.clone());
        });
        assert_eq!(camera.fault(), None);
        let target = FrameCheck::Points(vec![[0, 0]]);
        let check = camera.verify_pixels(&target);
        tokio::pin!(check);
        tokio::select! {
            biased;
            _=&mut check=>panic!("accepted a cached preview"),
            _=tokio::task::yield_now()=>{}
        }
        sender.send_modify(|f| {
            f.push(Instant::now(), same.clone());
        });
        check.await.unwrap();
    }

    #[cfg(feature = "experimental-realtime")]
    #[tokio::test]
    async fn push_waits_for_the_original_frame_and_fails_closed_on_drift_or_modal() {
        for (next, expected) in [
            (Some(16), None),
            (Some(19), Some("pixels changed")),
            (None, Some("modal")),
        ] {
            let (sender, mut camera) = camera(&pixel_frame(16));
            let samples = async {
                tokio::task::yield_now().await;
                sender.send_modify(|f| {
                    f.push(Instant::now(), pixel_frame(17));
                });
                tokio::task::yield_now().await;
                sender.send_modify(|f| match next {
                    Some(data) => {
                        f.push(Instant::now(), pixel_frame(data));
                    }
                    None => f.fail(Instant::now(), "modal".into()),
                });
            };
            let (result, ()) =
                tokio::join!(biased; camera.verify_pixels(&FrameCheck::WaitForAnchor), samples);
            assert_eq!(result.err().map(|e| e.to_string()).as_deref(), expected);
        }
    }

    #[tokio::test]
    async fn pixel_guard_requires_a_new_sample_even_when_cached_pixels_match() {
        let (sender, mut camera) = camera(&pixel_frame(12));
        for check in [FrameCheck::Points(vec![[0, 0]]), FrameCheck::Surface] {
            let sample = camera.verify_pixels(&check);
            tokio::pin!(sample);
            tokio::select! {
                biased;
                _=&mut sample=>panic!("accepted a cached preview"),
                _=tokio::task::yield_now()=>{}
            }
            sender.send_modify(|f| {
                f.push(Instant::now(), pixel_frame(18));
            });
            if check.is_anchor() {
                assert_eq!(sample.await.unwrap_err().to_string(), "pixels changed");
            } else {
                sample.await.unwrap();
            }
        }
        sender.send_modify(|f| f.ended = true);
        assert_eq!(
            camera
                .verify_pixels(&FrameCheck::Surface)
                .await
                .unwrap_err()
                .to_string(),
            "verification stream ended"
        );
    }

    #[tokio::test]
    async fn a_refused_preview_reports_the_drivers_reason() {
        let sdk = crate::sdk_adapter::host_driver();
        // The driver refuses its own process. `sort` waits on its open stdin.
        let mut app = std::process::Command::new("sort")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let target = crate::target::Target::bind(app.id()).unwrap();
        let mut driver = Driver::new(sdk.clone(), target, crate::Grant::default());
        // One shared label, held by the first transport.
        driver.transport = Some("mcp-holder".into());
        let _ = read_preview(&driver, 1, None, Capture::default()).await;
        driver.transport = Some("mcp-refused".into());
        let error = read_preview(&driver, 1, None, Capture::default())
            .await
            .unwrap_err();
        app.kill().unwrap();
        app.wait().unwrap();
        assert!(
            error.to_string().contains("is live on another connection"),
            "{error}"
        );
        sdk.shutdown().await.unwrap();
    }
}
