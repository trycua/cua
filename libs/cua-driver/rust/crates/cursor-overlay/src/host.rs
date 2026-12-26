// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What every platform's overlay is made of: the tools queue commands without
//! waiting for a frame, and the platform's renderer thread drains them into
//! the keyed [`RenderMap`] that both sides read.

use std::io::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use cua_driver_core::agent_cursor::{
    overlay_suppressed, overlay_unavailable_from_try_send, OverlayHostTracker,
    OverlayUnavailableReason, DEFAULT_OVERLAY_STARTUP_TIMEOUT,
};
use cua_driver_core::cursor_events::{install_cursor_event_sink, CursorEvent, CursorEventPhase};

use crate::{
    CursorConfig, CursorKey, CursorThemeState, KeyedOverlayCommand, MotionConfig, OverlayCommand,
    OverlayMsg, RenderEntry, RenderMap, ScreenFrame,
};

/// Commands a busy renderer may fall behind by before new ones are dropped.
const QUEUE: usize = 4096;

/// A process's one overlay. `S` is the platform's cursor, `P` its screen state
/// and `M` what its renderer thread receives.
pub struct Overlay<S, P, M = OverlayMsg> {
    /// Whether a renderer is up, and why not.
    pub state: OverlayHostTracker,
    /// Set once: by [`Self::init`], or by a renderer that starts on demand.
    pub queue: OnceLock<SyncSender<M>>,
    /// The queue's other end, until the renderer takes it.
    pub receiver: Mutex<Option<Receiver<M>>>,
    /// `None` before initialization and once the renderer stopped.
    pub map: Mutex<Option<RenderMap<S, P>>>,
    /// Another window was raised over the pin target, so the overlay has to go
    /// above it again although neither the target nor a pixel changed.
    pub repin: Request,
    /// The displays or their scaling changed.
    pub refit: Request,
}

/// Work any thread, or a window procedure in the middle of a frame, leaves for
/// the renderer's next frame.
#[derive(Default)]
pub struct Request(AtomicBool);

impl Request {
    pub fn raise(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_raised(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    pub fn take(&self) -> bool {
        self.0.swap(false, Ordering::AcqRel)
    }
}

/// Appends the measured frame rate once a second to the file named by
/// `CUA_DRIVER_RS_OVERLAY_FPS_FILE`. Diagnostic only.
pub struct FrameLog {
    path: Option<std::ffi::OsString>,
    since: Option<Instant>,
    frames: u32,
}

impl FrameLog {
    pub fn from_env() -> Self {
        Self {
            path: std::env::var_os("CUA_DRIVER_RS_OVERLAY_FPS_FILE"),
            since: None,
            frames: 0,
        }
    }

    pub fn frame(&mut self, now: Instant, cursors: impl FnOnce() -> usize) {
        let Some(path) = &self.path else { return };
        self.frames += 1;
        let elapsed = now.duration_since(*self.since.get_or_insert(now));
        if elapsed < Duration::from_secs(1) {
            return;
        }
        let (secs, frames) = (elapsed.as_secs_f64(), f64::from(self.frames));
        let file = std::fs::File::options()
            .create(true)
            .append(true)
            .open(path);
        if let Ok(mut file) = file {
            let _ = writeln!(
                file,
                "overlay fps={:.1} avg_dt_ms={:.1} cursors={}",
                frames / secs,
                secs * 1000.0 / frames,
                cursors()
            );
        }
        (self.since, self.frames) = (Some(now), 0);
    }
}

impl<S, P, M> Default for Overlay<S, P, M> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S, P, M> Overlay<S, P, M> {
    pub const fn new() -> Self {
        Self {
            state: OverlayHostTracker::new(),
            queue: OnceLock::new(),
            receiver: Mutex::new(None),
            map: Mutex::new(None),
            repin: Request(AtomicBool::new(false)),
            refit: Request(AtomicBool::new(false)),
        }
    }

    /// The cursors, also after a panic elsewhere while they were locked.
    pub fn cursors(&self) -> MutexGuard<'_, Option<RenderMap<S, P>>> {
        self.map.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn read<T>(&self, read: impl FnOnce(&RenderMap<S, P>) -> T) -> Option<T> {
        self.cursors().as_ref().map(read)
    }

    /// Record that nothing draws any more. The first reason given is kept.
    pub fn stop(&self, reason: OverlayUnavailableReason) {
        *self.cursors() = None;
        self.state.mark_unavailable(reason);
    }

    /// Wait for a renderer that is still starting.
    pub async fn ready(&'static self) -> Result<(), OverlayUnavailableReason>
    where
        Self: Sync,
    {
        self.state
            .wait_ready_async(DEFAULT_OVERLAY_STARTUP_TIMEOUT)
            .await
    }
}

impl<S: RenderEntry, P, M: From<OverlayMsg>> Overlay<S, P, M> {
    /// Create the queue and the cursors. Returns `false` if they exist.
    pub fn init(&self, cfg: CursorConfig, platform: P) -> bool {
        let mut created = false;
        self.queue.get_or_init(|| {
            created = true;
            let (tx, rx) = sync_channel(QUEUE);
            *self.receiver.lock().unwrap() = Some(rx);
            *self.cursors() = Some(RenderMap::new(cfg, platform));
            tx
        });
        created
    }

    /// Queue `msg` without blocking. `false` when nothing will read it.
    pub fn post(&self, msg: OverlayMsg) -> bool {
        self.queue
            .get()
            .is_some_and(|tx| tx.try_send(msg.into()).is_ok())
    }

    /// Raise `request` and wake a parked renderer for it.
    pub fn ask(&self, request: &Request) {
        request.raise();
        self.post(OverlayMsg::Wake);
    }

    /// Queue `cmd` for `key`'s cursor, unless it has none (see [`draws_cursor`]).
    pub fn send(&self, key: CursorKey, cmd: OverlayCommand) -> bool {
        draws_cursor(&key) && self.post(OverlayMsg::Cmd(KeyedOverlayCommand { key, cmd }))
    }

    /// Turn `key`'s cursor on or off, only if a live renderer takes the
    /// command. The map changes along with it, so a query right after the reply
    /// agrees with the reply.
    pub async fn set_enabled(
        &'static self,
        key: CursorKey,
        enabled: bool,
    ) -> Result<(), OverlayUnavailableReason>
    where
        Self: Sync,
    {
        controllable(&key)?;
        self.ready().await?;
        self.deliver_enabled(key, enabled)
    }

    /// The delivery half of [`Self::set_enabled`].
    pub fn deliver_enabled(
        &self,
        key: CursorKey,
        enabled: bool,
    ) -> Result<(), OverlayUnavailableReason> {
        let Some(tx) = self.queue.get() else {
            return Err(OverlayUnavailableReason::NotEnabledByHost);
        };
        let mut cursors = self.cursors();
        let queued = match cursors.as_mut() {
            Some(map) => {
                let cmd = OverlayCommand::SetEnabled(enabled);
                let command = KeyedOverlayCommand {
                    key: key.clone(),
                    cmd: cmd.clone(),
                };
                overlay_unavailable_from_try_send(tx.try_send(OverlayMsg::Cmd(command).into()))
                    .map(|()| drop(map.apply_command(key, cmd)))
            }
            None => Err(OverlayUnavailableReason::RendererStopped),
        };
        if queued == Err(OverlayUnavailableReason::RendererStopped) {
            self.state
                .mark_unavailable(OverlayUnavailableReason::RendererStopped);
        }
        queued
    }

    /// The command that glides `key`'s cursor to `(x, y)`, or `None` when the
    /// cursor is off. One never shown before starts near the target, within
    /// the frame `screen` gives, so its first action glides in too.
    ///
    /// Nothing waits for the glide. The renderer retargets it when the next
    /// action comes first.
    pub fn glide(
        &self,
        key: &str,
        (x, y): (f64, f64),
        target: Option<[f64; 4]>,
        screen: impl FnOnce(&P) -> Option<ScreenFrame>,
    ) -> Option<OverlayCommand> {
        if !draws_cursor(key) {
            return None;
        }
        let mut cursors = self.cursors();
        let map = cursors.as_mut()?;
        let frame = screen(&map.platform);
        map.seed_start_if_unplaced(key, x, y, frame);
        map.cursors.get(key)?.core().animates().then_some({
            // Arrive pointing up and to the left, like the system cursor.
            let end_heading_radians = std::f64::consts::FRAC_PI_4;
            OverlayCommand::MoveTo {
                x,
                y,
                end_heading_radians,
                target,
            }
        })
    }
}

/// What the tools ask about cursors. A session without a cursor of its own is
/// described by the default one, except where noted.
pub trait CursorViews: Send + Sync {
    fn is_enabled(&self, key: &str) -> bool;
    /// Whether this very session's cursor paints pixels.
    fn is_visible(&self, key: &str) -> bool;
    fn motion(&self, key: &str) -> MotionConfig;
    fn show_session_label(&self, key: &str) -> bool;
    fn theme_state(&self, key: &str) -> Option<CursorThemeState>;
}

impl<S, P, M> CursorViews for Overlay<S, P, M>
where
    S: RenderEntry + Send,
    P: Send,
    M: Send,
{
    fn is_enabled(&self, key: &str) -> bool {
        self.read(|map| map.is_enabled(key)).unwrap_or(false)
    }

    fn is_visible(&self, key: &str) -> bool {
        self.read(|map| map.cursors.get(key).is_some_and(|c| c.core().is_shown()))
            .unwrap_or(false)
    }

    fn motion(&self, key: &str) -> MotionConfig {
        self.read(|map| map.motion(key)).unwrap_or_default()
    }

    fn show_session_label(&self, key: &str) -> bool {
        self.read(|map| map.show_session_label(key)).unwrap_or(true)
    }

    fn theme_state(&self, key: &str) -> Option<CursorThemeState> {
        self.read(|map| map.theme_state(key)).flatten()
    }
}

/// Whether commands for `key` reach a renderer: not for the empty no-cursor key
/// of a call outside any session, and not for a human-origin session, whose
/// client draws the person's own cursor.
pub fn draws_cursor(key: &str) -> bool {
    controllable(key).is_ok()
}

/// Why `key` has no cursor to control, if it has none.
pub fn controllable(key: &str) -> Result<(), OverlayUnavailableReason> {
    if key.is_empty() {
        Err(OverlayUnavailableReason::NotEnabledByHost)
    } else if overlay_suppressed(key) {
        Err(OverlayUnavailableReason::SuppressedForSession)
    } else {
        Ok(())
    }
}

/// Send the cursor events of the core tools to `send` as overlay commands.
pub fn install_event_sink(send: fn(CursorKey, OverlayCommand)) {
    install_cursor_event_sink(Arc::new(move |event| {
        let (session, cmd) = match event {
            CursorEvent::SetSessionLabel { session, label } => {
                (session, OverlayCommand::SetSessionLabel(label))
            }
            CursorEvent::Action {
                session,
                phase: CursorEventPhase::Begin,
                semantics,
            } => (
                session,
                OverlayCommand::BeginAction {
                    action: semantics.action,
                    delivery: semantics.delivery,
                    target: semantics.target,
                },
            ),
            CursorEvent::Action {
                session,
                phase: CursorEventPhase::End,
                semantics,
            } => (session, OverlayCommand::EndAction(semantics.action)),
            CursorEvent::SelectTheme { session, selection } => (
                session,
                OverlayCommand::SetTheme {
                    theme_id: selection.theme_id,
                    reduced_motion: selection.reduced_motion,
                },
            ),
            CursorEvent::KeyCombo { session, keys } => {
                (session, OverlayCommand::ShowKeyCombo(keys))
            }
            CursorEvent::SelectMotion { session, motion } => {
                (session, OverlayCommand::ApplyMotion(motion))
            }
            CursorEvent::SetSessionLabelVisible { session, visible } => {
                (session, OverlayCommand::SetSessionLabelVisible(visible))
            }
        };
        send(session, cmd);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RenderStateCore;

    fn overlay(queue: usize) -> (Overlay<RenderStateCore, ()>, Receiver<OverlayMsg>) {
        let overlay = Overlay::new();
        let (tx, rx) = sync_channel(queue);
        overlay.queue.set(tx).unwrap();
        *overlay.cursors() = Some(RenderMap::new(CursorConfig::default(), ()));
        (overlay, rx)
    }

    #[test]
    fn a_cursor_is_switched_only_when_a_live_renderer_takes_the_command() {
        let never = Overlay::<RenderStateCore, ()>::new();
        assert!(!never.post(OverlayMsg::Wake));
        assert_eq!(
            never.deliver_enabled("s".into(), true),
            Err(OverlayUnavailableReason::NotEnabledByHost)
        );

        let (stopped, _rx) = overlay(1);
        *stopped.cursors() = None;
        assert_eq!(
            stopped.deliver_enabled("s".into(), true),
            Err(OverlayUnavailableReason::RendererStopped)
        );

        let (abandoned, rx) = overlay(1);
        drop(rx);
        assert_eq!(
            abandoned.deliver_enabled("s".into(), false),
            Err(OverlayUnavailableReason::RendererStopped)
        );
        assert!(abandoned.is_enabled("s"));

        let (full, _rx) = overlay(1);
        assert!(full.post(OverlayMsg::Wake));
        assert_eq!(
            full.deliver_enabled("s".into(), false),
            Err(OverlayUnavailableReason::CommandQueueFull)
        );
        assert!(full.is_enabled("s"));

        let (healthy, rx) = overlay(4);
        for enabled in [false, true] {
            healthy.deliver_enabled("alpha".into(), enabled).unwrap();
            assert_eq!(healthy.is_enabled("alpha"), enabled);
            assert!(healthy.is_enabled("beta"));
            assert!(matches!(
                rx.try_recv(),
                Ok(OverlayMsg::Cmd(KeyedOverlayCommand {
                    ref key,
                    cmd: OverlayCommand::SetEnabled(sent),
                })) if key == "alpha" && sent == enabled
            ));
        }
    }

    #[test]
    fn a_first_glide_starts_near_its_target_and_a_hidden_cursor_never_glides() {
        let (overlay, _rx) = overlay(1);
        let glide = |key| overlay.glide(key, (240.0, 180.0), None, |()| None);
        assert!(matches!(
            glide("s"),
            Some(OverlayCommand::MoveTo { x, y, .. }) if (x, y) == (240.0, 180.0)
        ));
        assert!(overlay
            .read(|map| map.placed_position("s"))
            .flatten()
            .is_some());
        overlay.deliver_enabled("s".into(), false).unwrap();
        assert!(glide("s").is_none());
        assert!(glide("").is_none());
    }

    #[test]
    fn a_human_origin_session_has_no_cursor_to_send_to_or_switch() {
        use cua_driver_core::agent_cursor::{set_input_origin, InputOrigin};
        let human = "overlay-test-human-origin-session";
        assert!(draws_cursor(human));
        set_input_origin(human, InputOrigin::Human);
        assert!(!draws_cursor(human));
        assert_eq!(
            controllable(human),
            Err(OverlayUnavailableReason::SuppressedForSession)
        );
        assert!(draws_cursor("overlay-test-agent-session"));
        assert!(!draws_cursor(""));
        set_input_origin(human, InputOrigin::Agent);
        assert!(draws_cursor(human));
    }
}
