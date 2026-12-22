// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! libei-based input synthesis via the `reis` crate + xdg-desktop-portal
//! RemoteDesktop.
//!
//! Reaches GNOME/Mutter (47+, mutter shipped EIS in 45, ei_text in 46)
//! and KDE/KWin (Plasma 6.0+, ei_text in 6.1) — the cross-DE input
//! complement that doesn't depend on the wlroots-only
//! `zwlr_virtual_pointer_v1` / `zwlr_virtual_keyboard_v1` protocols.
//!
//! Sequence:
//! 1. Open the attested session’s direct EIS socket when a compositor or test
//!    environment already exports `$LIBEI_SOCKET`.
//! 2. Fallback: ashpd `RemoteDesktop::create_session` →
//!    `select_devices(KEYBOARD|POINTER)` →
//!    `start(session, parent)` (user consent dialog the first time) →
//!    `connect_to_eis()` returns a Unix fd → `ei::Context::new(fd)`.
//! 3. Worker thread runs a calloop event loop on the ei::Context;
//!    handshake → connection.seat events → seat.bind(capabilities) →
//!    device.frame + emulate events.
//! 4. Public API sends commands over a crossbeam-channel and blocks
//!    until EIS acknowledges the preceding input through ei_connection.sync.
//!    Text goes out one acknowledged step at a time from the worker loop, which
//!    keeps serving EIS meanwhile.
//!
//! Persistence: ashpd `PersistMode::ExplicitlyRevoked` keeps the user's consent
//! until they revoke it in desktop settings. The restore token is stored via
//! [`super::portal::RestoreToken::RemoteDesktopInput`] and reused across
//! daemon restarts.
//!
//! Coordinates: ei_pointer_absolute takes desktop-layout positions that must
//! lie inside an announced ei_device.Region — collected between device creation
//! and the first device.Done event. Multi-monitor: the region containing the
//! target (x, y) selects the device; the point is sent unchanged.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
#[cfg(test)]
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use crate::wayland::xkb;
use crossbeam_channel::{bounded, Receiver, Sender};

use super::kwin_keystate::{lock_keys, LockKeys};
use super::portal::RestoreToken;
use super::text_keys::{
    chromium_receives, find_key, modifier_chords, refused, text_sym, with_line_feeds, xkb1, Xkb1,
    EVDEV_OFFSET,
};
use crate::input::action::Action;

/// Buttons the public API exposes. Mapped to evdev codes in the worker
/// thread so the libei surface only sees evdev integers.
#[derive(Debug, Clone, Copy)]
pub enum Button {
    Left,
    Right,
    Middle,
}

impl Button {
    fn to_evdev(self) -> u32 {
        match self {
            Button::Left => 0x110,   // BTN_LEFT
            Button::Right => 0x111,  // BTN_RIGHT
            Button::Middle => 0x112, // BTN_MIDDLE
        }
    }
}

/// One evdev keyboard state transition in a [`key_sequence`] request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyTransition {
    Press(u32),
    Release(u32),
}

const MAX_KEY_SEQUENCE_TRANSITIONS: usize = 64;

/// EIS frame timestamps are CLOCK_MONOTONIC microseconds, not per-command
/// sequence numbers. Mutter discards transactions carrying the old 0,1,2...
/// placeholders. Keep them strictly increasing even when several frames are
/// emitted inside one microsecond.
fn event_time_us() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};

    static LAST: AtomicU64 = AtomicU64::new(0);
    let mut ts = unsafe {
        let mut value: libc::timespec = std::mem::zeroed();
        if libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut value) == 0 {
            (value.tv_sec as u64)
                .saturating_mul(1_000_000)
                .saturating_add((value.tv_nsec as u64) / 1_000)
        } else {
            0
        }
    };
    loop {
        let previous = LAST.load(Ordering::Relaxed);
        ts = ts.max(previous.saturating_add(1));
        if LAST
            .compare_exchange_weak(previous, ts, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            return ts;
        }
    }
}

/// Commands the worker thread accepts. Each carries a reply channel so
/// the caller blocks until the EIS server has received the event.
enum Cmd {
    WaitReady {
        interface: &'static str,
        reply: Sender<anyhow::Result<()>>,
    },
    Click {
        x: f64,
        y: f64,
        button: Button,
        reply: Sender<anyhow::Result<()>>,
    },
    MoveAbsolute {
        x: f64,
        y: f64,
        reply: Sender<anyhow::Result<()>>,
    },
    Scroll {
        dx: f64,
        dy: f64,
        reply: Sender<anyhow::Result<()>>,
    },
    TypeText {
        text: String,
        desktop: DesktopFacts,
        ticket: Arc<TextTicket>,
        reply: Sender<anyhow::Result<()>>,
    },
    PressKey {
        keycode: u32,
        reply: Sender<anyhow::Result<()>>,
    },
    KeySequence {
        transitions: Vec<KeyTransition>,
        reply: Sender<anyhow::Result<()>>,
    },
    Drag {
        from_x: f64,
        from_y: f64,
        to_x: f64,
        to_y: f64,
        steps: u32,
        duration_ms: u64,
        button: Button,
        reply: Sender<anyhow::Result<()>>,
    },
}

/// How long a caller waits for the worker to take up a command. A portal consent
/// dialog can hold it that long.
const REPLY_WAIT: Duration = Duration::from_secs(20);
const NOT_READY: &str = "libei input backend did not become ready within 20s; the desktop portal may be waiting for Remote Desktop consent or its EIS session may be wedged";

// Portal consent owns an attempt, never a pending gesture. The detecting
// call reports a loss. Only a subsequent explicit call can start a worker.
use anyhow::{bail, ensure};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

static SUPERVISOR: Supervisor = Supervisor::new();

/// A saved portal token is not a grant. Inspect only this generation's
/// active channel, without starting a worker or a consent request.
pub(crate) fn ready_for(generation: u64) -> bool {
    let slot = lock(&SUPERVISOR.0);
    matches!(&*slot, SupervisorState::Running(attempt)
        if attempt.generation==generation && matches!(*lock(&attempt.phase),Phase::Ready(_)))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Supervisor(Mutex<SupervisorState>);
enum SupervisorState {
    Idle,
    Running(Arc<Attempt>),
}

enum Phase {
    Restarting,
    Connecting,
    AwaitingConsent,
    Ready(Sender<Request>),
    Disconnected(String),
}

struct Attempt {
    generation: u64,
    phase: Mutex<Phase>,
    changed: Condvar,
    deadline: Instant,
}

impl Supervisor {
    const fn new() -> Self {
        Self(Mutex::new(SupervisorState::Idle))
    }

    // Creating an attempt is serialized, waiting for its portal is not.
    fn attempt(
        &self,
        start: impl FnOnce(Arc<Attempt>) -> anyhow::Result<()>,
    ) -> anyhow::Result<Arc<Attempt>> {
        let generation = crate::session::current().generation;
        let mut slot = lock(&self.0);
        let next = match &*slot {
            SupervisorState::Idle => Phase::Connecting,
            SupervisorState::Running(existing) => {
                if existing.generation == generation && !existing.stopped() {
                    return Ok(Arc::clone(existing));
                }
                if !existing.stopped() {
                    existing.stop("libei worker belongs to a retired desktop".into());
                }
                Phase::Restarting
            }
        };
        let attempt = Arc::new(Attempt {
            generation,
            phase: Mutex::new(next),
            changed: Condvar::new(),
            deadline: Instant::now() + REPLY_WAIT,
        });
        start(attempt.clone())?;
        *slot = SupervisorState::Running(attempt.clone());
        Ok(attempt)
    }

    fn ready(&self, ticket: &Ticket) -> anyhow::Result<Sender<Request>> {
        ticket.check()?;
        self.attempt(|attempt| {
            std::thread::Builder::new()
                .name("cua-libei-worker".into())
                .spawn(move || {
                    let reason = match std::panic::catch_unwind(|| worker(&attempt)) {
                        Ok(Ok(())) => "libei worker stopped".to_owned(),
                        Ok(Err(err)) => format!("libei worker exited: {err:#}"),
                        Err(_) => "libei worker panicked".to_owned(),
                    };
                    attempt.stop(reason);
                })?;
            Ok(())
        })?
        .wait(ticket)
    }

    fn shutdown(&self) {
        if let SupervisorState::Running(worker) =
            std::mem::replace(&mut *lock(&self.0), SupervisorState::Idle)
        {
            worker.stop("libei worker shut down".into());
        }
    }

    #[cfg(test)]
    fn fixture(&self, tx: Sender<Request>) {
        let attempt = self.attempt(|a| a.announce(tx)).unwrap();
        assert!(matches!(*lock(&attempt.phase), Phase::Ready(_)));
    }
}

impl Attempt {
    fn request_consent(&self) -> anyhow::Result<()> {
        let mut phase = lock(&self.phase);
        ensure!(
            matches!(*phase, Phase::Connecting | Phase::Restarting)
                && Instant::now() < self.deadline,
            "{NOT_READY}"
        );
        *phase = Phase::AwaitingConsent;
        Ok(())
    }

    fn announce(&self, channel: Sender<Request>) -> anyhow::Result<()> {
        let mut phase = lock(&self.phase);
        ensure!(
            matches!(
                *phase,
                Phase::Connecting | Phase::Restarting | Phase::AwaitingConsent
            ) && Instant::now() < self.deadline,
            "{NOT_READY}"
        );
        *phase = Phase::Ready(channel);
        self.changed.notify_all();
        Ok(())
    }

    fn wait(&self, ticket: &Ticket) -> anyhow::Result<Sender<Request>> {
        let mut phase = lock(&self.phase);
        loop {
            ticket.check()?;
            match &*phase {
                Phase::Ready(worker) => return Ok(worker.clone()),
                Phase::Disconnected(reason) => bail!("{reason}"),
                Phase::Connecting | Phase::Restarting | Phase::AwaitingConsent => {}
            }
            let left = self
                .deadline
                .min(ticket.deadline)
                .saturating_duration_since(Instant::now());
            if left.is_zero() {
                if Instant::now() >= self.deadline {
                    *phase = Phase::Disconnected(NOT_READY.into());
                    self.changed.notify_all();
                }
                bail!(NOT_READY);
            }
            // The caller can abandon its Action without touching the portal.
            phase = self
                .changed
                .wait_timeout(phase, left.min(Duration::from_millis(25)))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    fn stopped(&self) -> bool {
        matches!(*lock(&self.phase), Phase::Disconnected(_))
    }

    fn stop(&self, reason: String) {
        *lock(&self.phase) = Phase::Disconnected(reason);
        self.changed.notify_all();
    }
}

struct Request {
    ticket: Ticket,
    cmd: Cmd,
}

/// The initial device wait is counted from submission, including consent.
/// Progress may extend a text's idle timeout but never the tool's deadline.
#[derive(Clone)]
struct Ticket {
    action: Arc<Action>,
    aim: Option<super::Aimed>,
    /// Revalidate the transaction target on the EIS thread as well as the
    /// caller. The caller may have been waiting for consent or a device.
    keyboard_target: Option<(u32, u64)>,
    deadline: Instant,
    sent: Arc<AtomicBool>,
}

impl Ticket {
    fn new(wait: Duration, budget: Duration) -> Self {
        let deadline = Instant::now() + wait;
        let action = crate::input::action::current().unwrap_or_else(|| Action::new(budget));
        Self {
            deadline: deadline.min(action.deadline()),
            action,
            aim: None,
            keyboard_target: super::current_foreground_target(),
            sent: Arc::new(AtomicBool::new(false)),
        }
    }

    fn check(&self) -> anyhow::Result<()> {
        ensure!(
            !self.action.is_abandoned() && Instant::now() < self.deadline,
            "{NOT_READY}"
        );
        Ok(())
    }

    fn enqueue(&self, worker: &Sender<Request>, cmd: Cmd) -> anyhow::Result<()> {
        self.check()?;
        worker
            .send_deadline(
                Request {
                    ticket: self.clone(),
                    cmd,
                },
                self.deadline,
            )
            .map_err(|_| anyhow::anyhow!("libei worker unavailable before submission"))
    }

    fn check_target(&self) -> anyhow::Result<()> {
        if let Some(aim) = self.aim {
            aim.holds()?;
        } else if let Some((pid, id)) = self.keyboard_target {
            ensure!(
                crate::inventory::exact(pid, id)?.has_focus()?,
                "foreground_unavailable: target lost focus while waiting for the keyboard"
            );
        }
        Ok(())
    }

    fn admit<T>(&self, send: impl FnOnce() -> T) -> anyhow::Result<T> {
        self.check()?;
        // Never block a caller's cancellation while reading compositor
        // state. Check the deadline again inside the admitted send.
        self.check_target()?;
        self.action.admit(|| {
            self.check()?;
            self.sent.store(true, Ordering::Release);
            Ok(send())
        })?
    }

    fn wait(&self, reply: Receiver<anyhow::Result<()>>) -> anyhow::Result<()> {
        match reply.recv_deadline(self.deadline) {
            Ok(result) => result,
            Err(_) => {
                // Serialize with any send already in progress. A channel loss
                // after a press is not permission to run a second route.
                self.action.abandon();
                if self.sent.load(Ordering::Acquire) {
                    bail!("libei reply lost after dispatch, delivery is unknown")
                }
                bail!("libei worker unavailable or timed out before dispatch, nothing was sent")
            }
        }
    }
}

fn request_channel() -> (Sender<Request>, Receiver<Request>) {
    bounded(64)
}

#[cfg(test)]
mod supervisor_tests {
    use super::*;
    use std::thread;

    #[test]
    fn delayed_consent_can_never_pick_up_an_expired_click() {
        let supervisor = Supervisor::new();
        let attempt = supervisor.attempt(|_| Ok(())).unwrap();
        attempt.request_consent().unwrap();
        let ticket = Ticket::new(Duration::from_millis(15), REPLY_WAIT);
        let (tx, rx) = request_channel();
        let (reply, _result) = bounded(1);
        let request = attempt.wait(&ticket).and_then(|worker| {
            ticket.enqueue(
                &worker,
                Cmd::Click {
                    x: 0.,
                    y: 0.,
                    button: Button::Left,
                    reply,
                },
            )
        });
        assert!(request.is_err());
        attempt.announce(tx).unwrap();
        assert!(rx.try_recv().is_err());
        assert!(ticket.admit(|| panic!("late event")).is_err());
    }

    #[test]
    fn denial_or_worker_loss_wakes_waiters_and_only_the_next_call_reconnects() {
        let supervisor = Supervisor::new();
        let denied = supervisor.attempt(|_| Ok(())).unwrap();
        denied.request_consent().unwrap();
        let waiter = thread::spawn({
            let attempt = Arc::clone(&denied);
            move || attempt.wait(&Ticket::new(REPLY_WAIT, REPLY_WAIT))
        });
        denied.stop("consent denied".into());
        assert!(waiter
            .join()
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("denied"));
        let (first, rx) = request_channel();
        let worker = supervisor.attempt(|a| a.announce(first)).unwrap();
        assert!(!Arc::ptr_eq(&denied, &worker));
        assert!(Arc::ptr_eq(
            &worker,
            &supervisor.attempt(|_| panic!("already running")).unwrap()
        ));
        let ticket = Ticket::new(REPLY_WAIT, REPLY_WAIT);
        let (reply, result) = bounded(1);
        ticket
            .enqueue(
                &worker.wait(&ticket).unwrap(),
                Cmd::PressKey { keycode: 12, reply },
            )
            .unwrap();
        let sent = rx.recv().unwrap();
        sent.ticket.admit(|| ()).unwrap();
        worker.stop("lost after press".into());
        drop(sent);
        assert!(ticket
            .wait(result)
            .unwrap_err()
            .to_string()
            .contains("unknown"));
        let (next, rx) = request_channel();
        let replacement = supervisor.attempt(|a| a.announce(next)).unwrap();
        assert!(!Arc::ptr_eq(&worker, &replacement));
        assert!(rx.try_recv().is_err(), "no automatic replay");
        let ticket = Ticket::new(REPLY_WAIT, REPLY_WAIT);
        let (reply, result) = bounded(1);
        ticket
            .enqueue(
                &replacement.wait(&ticket).unwrap(),
                Cmd::PressKey { keycode: 15, reply },
            )
            .unwrap();
        let next = rx.recv().unwrap();
        let Cmd::PressKey { keycode, reply } = next.cmd else {
            panic!()
        };
        assert_eq!(keycode, 15);
        reply.send(Ok(())).unwrap();
        ticket.wait(result).unwrap();
    }

    #[test]
    fn enqueue_time_and_parent_cancellation_both_gate_first_send() {
        for cancel in [false, true] {
            let deadline = if cancel {
                REPLY_WAIT
            } else {
                Duration::from_millis(15)
            };
            let ticket = Ticket::new(deadline, REPLY_WAIT);
            let (tx, rx) = request_channel();
            let (reply, _result) = bounded(1);
            ticket
                .enqueue(&tx, Cmd::PressKey { keycode: 30, reply })
                .unwrap();
            if cancel {
                ticket.action.abandon()
            } else {
                thread::sleep(deadline)
            };
            let request = rx.recv().unwrap();
            assert!(request
                .ticket
                .admit(|| panic!("no press after timeout"))
                .is_err());
        }
    }
}

fn submit(
    aim: Option<super::Aimed>,
    build: impl FnOnce(Sender<anyhow::Result<()>>) -> Cmd,
) -> anyhow::Result<()> {
    let mut ticket = Ticket::new(REPLY_WAIT, REPLY_WAIT);
    ticket.aim = aim;
    let worker = SUPERVISOR.ready(&ticket)?;
    let (reply, result) = bounded(1);
    ticket.enqueue(&worker, build(reply))?;
    ticket.wait(result)
}

#[cfg(test)]
fn tx() -> anyhow::Result<Sender<Request>> {
    SUPERVISOR.ready(&Ticket::new(REPLY_WAIT, REPLY_WAIT))
}

/// A queued text between its caller and the worker, so a caller never reports a
/// failure while the text still goes out. Text takes as long as it takes, so the
/// caller gives up only when the worker has stopped moving: on text it never
/// started, or after a whole wait with no step acknowledged.
#[derive(Default)]
struct TextTicket(AtomicU64);

impl TextTicket {
    const QUEUED: u64 = 0;
    const ABANDONED: u64 = u64::MAX;

    /// The worker claims the text. False once its caller has given up.
    fn begin(&self) -> bool {
        self.0
            .compare_exchange(Self::QUEUED, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    fn advance(&self) {
        let _ = self
            .0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |progress| {
                (progress != Self::ABANDONED).then(|| progress + 1)
            });
    }

    fn progress(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }

    fn is_abandoned(&self) -> bool {
        self.progress() == Self::ABANDONED
    }

    /// Stop the text. True when the worker never started it.
    fn abandon(&self) -> bool {
        self.0.swap(Self::ABANDONED, Ordering::AcqRel) == Self::QUEUED
    }
}

/// Wait for a text's reply. `wait` is how long the worker may go without moving.
#[cfg(test)]
fn wait_for_text(
    rx: &Receiver<anyhow::Result<()>>,
    ticket: &TextTicket,
    wait: Duration,
) -> anyhow::Result<()> {
    wait_text_until(rx, ticket, wait, None)
}

fn wait_text_until(
    rx: &Receiver<anyhow::Result<()>>,
    ticket: &TextTicket,
    wait: Duration,
    budget: Option<&Ticket>,
) -> anyhow::Result<()> {
    let mut seen = ticket.progress();
    loop {
        let limit = match budget {
            Some(t) if seen == TextTicket::QUEUED => t.deadline,
            Some(t) => t.action.deadline(),
            None => Instant::now() + wait,
        };
        match rx.recv_deadline((Instant::now() + wait).min(limit)) {
            Ok(result) => return result,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                anyhow::bail!("libei worker reply channel closed")
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
        }
        let progress = ticket.progress();
        if progress != seen
            && progress != TextTicket::QUEUED
            && budget.is_none_or(|t| Instant::now() < t.action.deadline())
        {
            seen = progress;
            continue;
        }
        let unstarted = ticket.abandon();
        if let Some(t) = budget {
            t.action.abandon();
        }
        if unstarted {
            return Err(refused(NOT_READY));
        }
        anyhow::bail!(
            "type_text stopped: the libei worker stopped moving, so part of the text may have \
             gone out and no more of it will. Read the field before retrying"
        );
    }
}

/// The name this process gives its libei client. KWin prefixes every device
/// it creates for the client with it, which is how the KWin input gate tells
/// this process's devices from any other program's (see `kwin_gate`).
pub fn client_name() -> String {
    format!("cua-driver {}", std::process::id())
}

/// Open one negotiated connection for this desktop generation. A denied or
/// disconnected attempt is replaced only on the next explicit call.
pub fn ensure_started() -> anyhow::Result<()> {
    SUPERVISOR
        .ready(&Ticket::new(REPLY_WAIT, REPLY_WAIT))
        .map(drop)
}

fn wait_until_ready(interface: &'static str) -> anyhow::Result<()> {
    submit(None, |reply| Cmd::WaitReady { interface, reply })
}

/// Negotiate a resumed absolute-pointer device without emitting input.
/// Callers can then restore target activation after a portal consent dialog.
pub fn wait_pointer_ready() -> anyhow::Result<()> {
    wait_until_ready("ei_pointer_absolute")
}

/// Negotiate a resumed scroll device without emitting input.
pub fn wait_scroll_ready() -> anyhow::Result<()> {
    wait_until_ready("ei_scroll")
}

/// Negotiate a resumed keyboard device without emitting input.
pub fn wait_keyboard_ready() -> anyhow::Result<()> {
    wait_until_ready("ei_keyboard")
}

// ── Public API ───────────────────────────────────────────────────────────

/// Move the cursor to absolute (x, y) within the announced device region,
/// then press + release `button`. Blocks until the EIS server has
/// received the event sequence.
pub fn click(at: super::Aimed, button: Button) -> anyhow::Result<()> {
    let (x, y) = at.xy();
    submit(Some(at), |reply| Cmd::Click {
        x: x.into(),
        y: y.into(),
        button,
        reply,
    })
}

/// Move the cursor to absolute (x, y) inside the device region (no
/// button press).
pub fn move_absolute(at: super::Aimed) -> anyhow::Result<()> {
    let (x, y) = at.xy();
    submit(Some(at), |reply| Cmd::MoveAbsolute {
        x: x.into(),
        y: y.into(),
        reply,
    })
}

/// Scroll by (dx, dy) logical units. Positive y scrolls down.
pub(super) fn scroll(at: super::Aimed, dx: f64, dy: f64) -> anyhow::Result<()> {
    submit(Some(at), |reply| Cmd::Scroll { dx, dy, reply })
}

/// Type `text` into whatever has keyboard focus: exactly, or refused with
/// nothing typed. It goes as key presses on the active layout, or through
/// `ei_text` (libei 1.6+) when that is the only way and no X11 app has focus.
/// Returns once all of it has been sent and acknowledged, however long that takes.
pub fn type_text(text: &str) -> anyhow::Result<()> {
    let ticket = text_budget(text, REPLY_WAIT);
    let worker = SUPERVISOR.ready(&ticket)?;
    submit_text(&worker, text, DesktopFacts::read(), REPLY_WAIT, ticket)
}

fn text_budget(text: &str, wait: Duration) -> Ticket {
    // Standalone calls have no enclosing Action. Budget for acknowledged
    // steps as well as consent. Each idle interval is still bounded.
    let steps = u32::try_from(text.len())
        .unwrap_or(u32::MAX)
        .saturating_add(2);
    Ticket::new(wait, REPLY_WAIT.saturating_mul(steps))
}

#[cfg(test)]
fn send_text(
    worker: &Sender<Request>,
    text: &str,
    desktop: DesktopFacts,
    wait: Duration,
) -> anyhow::Result<()> {
    submit_text(worker, text, desktop, wait, text_budget(text, wait))
}

fn submit_text(
    worker: &Sender<Request>,
    text: &str,
    desktop: DesktopFacts,
    wait: Duration,
    budget: Ticket,
) -> anyhow::Result<()> {
    let (reply, result) = bounded(1);
    let ticket = Arc::new(TextTicket::default());
    budget.enqueue(
        worker,
        Cmd::TypeText {
            text: text.to_owned(),
            desktop,
            ticket: ticket.clone(),
            reply,
        },
    )?;
    wait_text_until(&result, &ticket, wait, Some(&budget))
}

/// What decides how a text goes out that EIS doesn't say, read by the caller so a
/// slow answer can't stall the worker.
#[derive(Clone, Copy, Debug, Default)]
struct DesktopFacts {
    /// Whether an X11 app has or may have keyboard focus.
    x11_app_may_have_focus: bool,
    /// The active layout, from the compositor itself.
    active_layout: Option<u32>,
    /// The lock keys, from the compositor itself, when it says.
    lock_keys: Option<LockKeys>,
    /// Whether a KWin input gate binds this input to one window. The gate sees
    /// only events that pass KWin's input filters, and KWin hands `ei_text`'s
    /// text to the input method outside them, so text must go as keys.
    window_bound: bool,
}

impl DesktopFacts {
    fn read() -> Self {
        let keyboard_known = EIS_REPORTS_KEYBOARD.load(Ordering::Acquire);
        Self {
            x11_app_may_have_focus: x11_app_may_have_focus(),
            active_layout: (!keyboard_known)
                .then(super::kwin_helper::active_layout)
                .flatten(),
            lock_keys: (!keyboard_known).then(lock_keys).flatten(),
            window_bound: super::kwin_gate::armed(),
        }
    }
}

/// Set once EIS has reported the keyboard's state, which it then keeps current,
/// so a caller needn't ask the compositor.
static EIS_REPORTS_KEYBOARD: AtomicBool = AtomicBool::new(false);

/// The time the worker spends between the parts of `text`, at most, for sizing
/// the budget of the tool call that types it.
pub fn text_pacing(text: &str) -> Duration {
    let parts = u32::try_from(text_parts(text).len()).unwrap_or(u32::MAX);
    PART_SETTLE.saturating_mul(2).saturating_mul(parts)
}

/// Press + release a key by evdev code (e.g. `KEY_ENTER` = 28). For
/// modifier combos use the keyboard interface's modifier state explicitly.
pub fn press_key(keycode: u32) -> anyhow::Result<()> {
    submit(None, |reply| Cmd::PressKey { keycode, reply })
}

/// Submit an ordered sequence of evdev key press/release transitions.
///
/// The worker emits every transition in one emulation session and frames each
/// transition separately, allowing callers to hold modifiers while pressing a
/// key. Requests are capped to keep the synchronous worker responsive.
pub fn key_sequence(transitions: &[KeyTransition]) -> anyhow::Result<()> {
    validate_key_sequence(transitions)?;
    if transitions.is_empty() {
        return Ok(());
    }

    submit(None, |reply| Cmd::KeySequence {
        transitions: transitions.to_vec(),
        reply,
    })
}

fn validate_key_sequence(transitions: &[KeyTransition]) -> anyhow::Result<()> {
    if transitions.len() > MAX_KEY_SEQUENCE_TRANSITIONS {
        anyhow::bail!(
            "libei key sequence has {} transitions; maximum is {}",
            transitions.len(),
            MAX_KEY_SEQUENCE_TRANSITIONS
        );
    }
    Ok(())
}

fn emit_key_transitions(transitions: &[KeyTransition], mut emit: impl FnMut(KeyTransition, u64)) {
    for (frame, transition) in transitions.iter().copied().enumerate() {
        emit(transition, frame as u64);
    }
}

/// Press `button` at (from_x, from_y), move through `steps` interpolated points
/// to (to_x, to_y), then release — a genuine button-held drag (text selection /
/// drag-and-drop / slider). Coordinates are absolute within the announced
/// device region, like [`click`].
pub(super) fn drag(
    from: super::Aimed,
    to: super::Aimed,
    steps: u32,
    duration_ms: u64,
    button: Button,
) -> anyhow::Result<()> {
    ensure!(
        from.same_target(to),
        "layout_changed: drag endpoints use different targets or layouts"
    );
    let ((from_x, from_y), (to_x, to_y)) = (from.xy(), to.xy());
    submit(Some(from), |reply| Cmd::Drag {
        from_x: from_x.into(),
        from_y: from_y.into(),
        to_x: to_x.into(),
        to_y: to_y.into(),
        steps,
        duration_ms,
        button,
        reply,
    })
}

/// Cleanly stop the worker thread.
pub fn shutdown() {
    SUPERVISOR.shutdown();
}

// ── Worker thread ────────────────────────────────────────────────────────
//
// The worker owns the `reis::ei::Context`, the per-seat device map, and
// the negotiated input region. It runs a calloop event loop that handles
// both the EIS protocol and the inbound command channel.

/// Owns the resources that must outlive a single libei call so the portal
/// RemoteDesktop + EIS session stays alive for the whole worker-thread lifetime.
///
/// GNOME/Mutter (and KDE) tie the RemoteDesktop session — and therefore the
/// handed-off EIS fd — to the D-Bus connection that created it. The previous
/// code dropped the ashpd proxy/session (and the tokio runtime backing their
/// zbus connection) at the end of `open_eis_context`, before the calloop loop
/// even started, so the session died immediately on those compositors (#2105).
/// Holding these for the worker's lifetime keeps the connection — and the
/// session — open. The direct `$LIBEI_SOCKET` fast path has no portal
/// session, so it carries `None`.
#[allow(dead_code)] // fields are keep-alive only; never read
enum PortalKeepAlive {
    None,
    Portal {
        _rt: tokio::runtime::Runtime,
        _proxy: ashpd::desktop::remote_desktop::RemoteDesktop,
        _session: ashpd::desktop::Session<ashpd::desktop::remote_desktop::RemoteDesktop>,
    },
}

fn worker(attempt: &Attempt) -> anyhow::Result<()> {
    // Phase 1 — acquire an EIS context (plus, on the portal path, a keep-alive
    // that owns the ashpd RemoteDesktop session + its tokio runtime).
    let (context, _portal_keepalive) = open_eis_context(attempt)
        .map_err(|e| anyhow::anyhow!("failed to obtain EIS connection: {e}"))?;

    // Phase 2 — handshake. The reis API requires we call context.handshake()
    // and flush before the event loop starts polling.
    let _handshake = context.handshake();
    flush_to_eis(&context)?;

    // Phase 3 — run the calloop event loop. We use a calloop Generic source
    // wrapping the ei::Context's underlying socket so the loop wakes up on
    // EIS messages. The command channel is polled at the top of each loop
    // iteration. `_portal_keepalive` stays bound until this fn returns — i.e.
    // across the entire loop — so the portal session is never dropped early (#2105).
    EIS_REPORTS_KEYBOARD.store(false, Ordering::Release);
    let (tx, rx) = request_channel();
    run_calloop(context, rx, Some((attempt, tx)))
}

/// Open the EIS context. Fast path: `$LIBEI_SOCKET` supplied by the environment.
/// Fallback: ashpd portal RemoteDesktop handshake.
fn open_eis_context(attempt: &Attempt) -> anyhow::Result<(reis::ei::Context, PortalKeepAlive)> {
    let deadline = attempt.deadline;
    if let Some(path) = crate::session::current().endpoints.libei_path()? {
        let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
        socket.connect_timeout(
            &socket2::SockAddr::unix(path)?,
            deadline.saturating_duration_since(Instant::now()),
        )?;
        return Ok((
            reis::ei::Context::new(socket.into())?,
            PortalKeepAlive::None,
        ));
    }

    // Portal RemoteDesktop fallback.
    use ashpd::desktop::{
        remote_desktop::{
            ConnectToEISOptions, DeviceType, RemoteDesktop, SelectDevicesOptions, StartOptions,
        },
        CreateSessionOptions, PersistMode,
    };
    use ashpd::enumflags2::BitFlags;
    use std::os::unix::net::UnixStream;

    // A multi-threaded runtime (1 worker) so the zbus connection backing the
    // RemoteDesktop session keeps being driven after this fn returns. The
    // session must stay live for the whole worker lifetime (#2105); a
    // current-thread runtime would freeze the connection the moment we stop
    // calling `block_on`, and GNOME/KDE would tear the session down.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .map_err(|e| anyhow::anyhow!("failed to build tokio runtime for ashpd: {e}"))?;

    let connect = async {
        let connection = super::portal::fresh_session_connection().await?;
        let proxy = RemoteDesktop::with_connection(connection)
            .await
            .map_err(|e| anyhow::anyhow!("portal RemoteDesktop proxy unreachable: {e}. Install xdg-desktop-portal-gnome / xdg-desktop-portal-kde."))?;
        let session = proxy
            .create_session(CreateSessionOptions::default())
            .await
            .map_err(|e| anyhow::anyhow!("portal create_session failed: {e}"))?;

        let mut select_opts = SelectDevicesOptions::default()
            .set_devices(BitFlags::<DeviceType>::from(DeviceType::Keyboard) | DeviceType::Pointer)
            .set_persist_mode(PersistMode::ExplicitlyRevoked);
        if let Some(tok) = RestoreToken::RemoteDesktopInput.read() {
            select_opts = select_opts.set_restore_token(Some(tok.as_str()));
        }

        proxy
            .select_devices(&session, select_opts)
            .await
            .map_err(|e| anyhow::anyhow!("portal select_devices failed: {e}"))?
            .response()
            .map_err(|e| anyhow::anyhow!("portal select_devices response error: {e}"))?;

        attempt.request_consent()?;
        let started = proxy
            .start(&session, None, StartOptions::default())
            .await
            .map_err(|e| anyhow::anyhow!("portal start failed: {e}"))?
            .response()
            .map_err(|e| anyhow::anyhow!("portal start response error (user denied?): {e}"))?;

        // Best-effort persist of the restore_token. Without this, every
        // process restart re-prompts the user for consent — with it, ashpd
        // 0.13's explicitly-revoked mode and the stored token together
        // skip the dialog for the lifetime of the persistence grant
        // until the user explicitly revokes the grant in desktop settings.
        if let Some(tok) = started.restore_token() {
            let _ = RestoreToken::RemoteDesktopInput.write(tok);
        }

        let fd = proxy
            .connect_to_eis(&session, ConnectToEISOptions::default())
            .await
            .map_err(|e| anyhow::anyhow!("portal connect_to_eis failed: {e}"))?;
        anyhow::Ok((fd, proxy, session))
    };
    let (fd, proxy, session) = rt
        .block_on(async { tokio::time::timeout_at(deadline.into(), connect).await })
        .map_err(|_| anyhow::anyhow!(NOT_READY))??;

    let stream = UnixStream::from(fd);
    let ctx = reis::ei::Context::new(stream)
        .map_err(|e| anyhow::anyhow!("reis ei::Context::new failed: {e}"))?;
    Ok((
        ctx,
        PortalKeepAlive::Portal {
            _rt: rt,
            _proxy: proxy,
            _session: session,
        },
    ))
}

// ── calloop dispatch ────────────────────────────────────────────────────
//
// The EIS protocol is event-driven and non-trivial — handshake → connection
// → seat → device → frame negotiation. We model the worker as a calloop
// EventLoop driving the ei::Context Generic source, with a separate
// channel source for inbound Cmd messages.
//
// For v1 we implement the handshake + seat-bind dance and provide
// click/move/type via the negotiated pointer/keyboard/text interfaces.
// Region selection picks the first announced ei_device::Region.

fn run_calloop(
    context: reis::ei::Context,
    rx: Receiver<Request>,
    worker: Option<(&Attempt, Sender<Request>)>,
) -> anyhow::Result<()> {
    use calloop::{generic::Generic, EventLoop, Interest, Mode};

    let mut event_loop: EventLoop<EisState> = EventLoop::try_new()
        .map_err(|e| anyhow::anyhow!("calloop EventLoop::try_new failed: {e}"))?;
    let handle = event_loop.handle();

    // EIS protocol source.
    let ctx_source = Generic::new(context, Interest::READ, Mode::Level);
    handle
        .insert_source(ctx_source, |_event, ctx, state: &mut EisState| {
            state.handle_eis_readable(unsafe { ctx.get_mut() })
        })
        .map_err(|e| anyhow::anyhow!("calloop insert_source(eis) failed: {e}"))?;

    let mut state = EisState::default();

    let attempt = worker.as_ref().map(|(attempt, _)| *attempt);
    let mut announce = worker.map(|(_, channel)| channel);
    let mut pending: VecDeque<Request> = VecDeque::new();
    loop {
        if let Some(attempt) = attempt {
            if attempt.stopped() {
                break;
            }
            if let Some(channel) = &announce {
                anyhow::ensure!(Instant::now() < attempt.deadline, NOT_READY);
                if state.device_is_settled() && state.devices.values().any(|d| d.resumed) {
                    attempt.announce(channel.clone())?;
                    announce = None;
                }
            }
        }
        // A device may pause after readiness. Keep the original absolute
        // deadline and bounded queue, even if the seat never resumes.
        if pending.len() < 64 {
            match rx.try_recv() {
                Ok(request) => pending.push_back(request),
                Err(crossbeam_channel::TryRecvError::Empty) => {}
                Err(crossbeam_channel::TryRecvError::Disconnected) => break,
            }
        }

        event_loop
            .dispatch(Some(state.poll_timeout()), &mut state)
            .map_err(|e| anyhow::anyhow!("calloop dispatch failed: {e}"))?;
        anyhow::ensure!(!state.lost.get(), "EIS disconnected");
        if attempt.is_some_and(Attempt::stopped) {
            break;
        }
        pending.retain(|request| request.ticket.check().is_ok());
        if let Some(next) = pending.front().filter(|_| state.text_job.is_none()) {
            if let Cmd::TypeText { ticket, .. } = &next.cmd {
                if !ticket.is_abandoned() {
                    state.probe_keyboard(&next.ticket);
                }
            }
            if state.cmd_ready(&next.cmd) {
                let request = pending.pop_front().expect("pending request");
                state.handle_command(request);
            }
        }
        state.advance_text();

        state.pending_sync.retain(|_, (reply, sent)| {
            if sent.elapsed() < ACK_WAIT {
                return true;
            }
            let _ = reply.send(Err(anyhow::anyhow!(NOT_ACKNOWLEDGED)));
            false
        });

        anyhow::ensure!(!state.lost.get(), "EIS write failed");
        if let Some(ctx) = state.context.as_ref() {
            flush_to_eis(ctx)?;
        }
    }

    Ok(())
}

#[derive(Default)]
struct EisState {
    lost: std::cell::Cell<bool>,
    context: Option<reis::ei::Context>,
    connection: Option<reis::ei::Connection>,
    pending_sync: HashMap<reis::ei::Callback, (Sender<anyhow::Result<()>>, std::time::Instant)>,
    seats: HashMap<reis::ei::Seat, SeatData>,
    devices: HashMap<reis::ei::Device, DeviceData>,
    sequence: u32,
    /// The latest serial emitted by the EIS connection. Request serials are
    /// connection-global (libei's `ei_get_serial`), while readiness is tracked
    /// per device below.
    last_serial: u32,
    /// Last device lifecycle event. Mutter 46 may advertise a provisional
    /// absolute pointer before seat binding, then a second live device. Waiting
    /// briefly for this stream to settle avoids dispatching to the transient one.
    last_device_event: Option<std::time::Instant>,
    /// The compositor's xkb keymap (delivered by the `ei_keyboard` device), so
    /// key typing follows the user's real layout. `None` until the `Keymap` event
    /// arrives, and typing keys is refused until it does.
    keymap: Option<xkb::Keymap>,
    /// The compositor's keyboard state, from the `ei_keyboard` `Modifiers` event.
    /// KWin sends it only when it changes, and before 6.8 not at all; Mutter sends
    /// it when the device is created.
    keyboard: Option<KeyboardState>,
    /// A Shift tap asking a compositor that reports only changes for the state.
    keyboard_probe: KeyboardProbe,
    /// The text going out now. The worker keeps serving EIS while it does.
    text_job: Option<TextJob>,
}

#[derive(Default)]
struct SeatData {
    capabilities: HashMap<String, u64>,
}

/// One announced ei_device::Region — a single monitor's pixel rectangle
/// inside the seat's logical coordinate space. Multi-monitor sessions
/// announce one Region per output; we route each absolute (x, y) to the
/// region containing it so the cursor lands on the correct monitor.
#[derive(Clone, Copy, Debug)]
struct RegionRect {
    offset_x: f32,
    offset_y: f32,
    width: f32,
    height: f32,
}

impl RegionRect {
    fn contains(&self, x: f64, y: f64) -> bool {
        let xf = x as f32;
        let yf = y as f32;
        xf >= self.offset_x
            && xf < self.offset_x + self.width
            && yf >= self.offset_y
            && yf < self.offset_y + self.height
    }
}

/// First candidate whose regions contain `(x, y)`. `Ok(None)` means no
/// candidate announced any region (caller falls back). Regions that exist but
/// exclude the point are an error: EIS would silently discard the motion and
/// the button would land at the stale pointer position. A negative layout
/// point is always an error, even on an output: region offsets are unsigned,
/// and KWin drops such a motion with the same result.
fn route_absolute<'a, K>(
    candidates: impl IntoIterator<Item = (K, &'a [RegionRect])>,
    x: f64,
    y: f64,
) -> anyhow::Result<Option<K>> {
    if x < 0.0 || y < 0.0 {
        anyhow::bail!(
            "libei: ({x}, {y}) is left of or above the layout origin, which libei cannot address"
        );
    }
    let mut announced = false;
    for (key, regions) in candidates {
        if regions.iter().any(|r| r.contains(x, y)) {
            return Ok(Some(key));
        }
        announced |= !regions.is_empty();
    }
    if announced {
        anyhow::bail!("libei: ({x}, {y}) lies outside every announced pointer region");
    }
    Ok(None)
}

#[derive(Default)]
struct DeviceData {
    device_type: Option<reis::ei::device::DeviceType>,
    /// Every Region the device announces between its creation and its
    /// first Done event. Empty until the EIS server has sent at least
    /// one Region.
    regions: Vec<RegionRect>,
    interfaces: HashMap<String, reis::Object>,
    resumed: bool,
    resumed_serial: Option<u32>,
}

impl EisState {
    fn handle_eis_readable(
        &mut self,
        context: &mut reis::ei::Context,
    ) -> std::io::Result<calloop::PostAction> {
        use reis::PendingRequestResult;
        if self.context.is_none() {
            self.context = Some(context.clone());
        }
        if let Err(e) = context.read() {
            if e.kind() == std::io::ErrorKind::WouldBlock {
                return Ok(calloop::PostAction::Continue);
            }
            self.lost.set(true);
            return Err(e);
        }
        while let Some(result) = context.pending_event() {
            let request = match result {
                PendingRequestResult::Request(r) => r,
                _ => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "invalid EIS wire event",
                    ))
                }
            };
            self.dispatch_eis_event(request);
        }
        context.flush().map_err(std::io::Error::from)?;
        Ok(calloop::PostAction::Continue)
    }

    fn dispatch_eis_event(&mut self, event: reis::ei::Event) {
        use reis::ei::Event;
        match event {
            Event::Handshake(handshake, reis::ei::handshake::Event::HandshakeVersion { .. }) => {
                handshake.handshake_version(1);
                handshake.name(&client_name());
                handshake.context_type(reis::ei::handshake::ContextType::Sender);
                // Advertise the interface set + versions that reis 0.7's own
                // EIS client examples use against real compositors. The
                // previous list advertised ei_device v2 and omitted
                // ei_pingpong, which Mutter rejects — it closes the EIS
                // connection immediately after our handshake `finish()`
                // (observed: one Handshake event, then read() errors). reis's
                // handshaker also requires ei_pingpong / ei_callback /
                // ei_connection. See reis 0.7 examples/type-text.rs.
                for (iface, ver) in [
                    ("ei_callback", 1u32),
                    ("ei_connection", 1),
                    ("ei_pingpong", 1),
                    ("ei_seat", 1),
                    ("ei_device", 1),
                    ("ei_pointer", 1),
                    ("ei_pointer_absolute", 1),
                    ("ei_button", 1),
                    ("ei_scroll", 1),
                    ("ei_keyboard", 1),
                    ("ei_text", 1),
                ] {
                    handshake.interface_version(iface, ver);
                }
                handshake.finish();
            }
            Event::Callback(callback, reis::ei::callback::Event::Done { .. }) => {
                if let Some(job) = self.text_job.as_mut() {
                    job.acknowledge(&callback);
                }
                if matches!(&self.keyboard_probe, KeyboardProbe::Sent(sent, _) if *sent == callback)
                {
                    self.keyboard_probe = KeyboardProbe::Finished;
                }
                if let Some((reply, _)) = self.pending_sync.remove(&callback) {
                    let _ = reply.send(Ok(()));
                }
            }
            Event::Connection(conn, ev) => {
                self.connection = Some(conn);
                match ev {
                    reis::ei::connection::Event::Disconnected { .. } => self.lost.set(true),
                    reis::ei::connection::Event::Seat { seat } => {
                        self.seats.insert(seat, SeatData::default());
                    }
                    // The EIS server pings to check liveness; failing to answer
                    // makes it drop the connection. Mirror reis's examples.
                    reis::ei::connection::Event::Ping { ping } => {
                        ping.done(0);
                    }
                    _ => {}
                }
            }
            Event::Seat(seat, ev) => {
                let data = self.seats.entry(seat.clone()).or_default();
                match ev {
                    reis::ei::seat::Event::Capability { mask, interface } => {
                        data.capabilities.insert(interface, mask);
                    }
                    reis::ei::seat::Event::Done => {
                        // Bind every input capability the seat advertises
                        // (pointer / pointer_absolute / button / scroll /
                        // keyboard / text). The server then announces
                        // matching devices.
                        let mut mask = 0u64;
                        for k in [
                            "ei_pointer",
                            "ei_pointer_absolute",
                            "ei_button",
                            "ei_scroll",
                            "ei_keyboard",
                            "ei_text",
                        ] {
                            if let Some(m) = data.capabilities.get(k) {
                                mask |= *m;
                            }
                        }
                        if mask != 0 {
                            seat.bind(mask);
                        }
                    }
                    reis::ei::seat::Event::Device { device } => {
                        self.devices.insert(device, DeviceData::default());
                    }
                    _ => {}
                }
            }
            Event::Device(device, ev) => {
                self.last_device_event = Some(std::time::Instant::now());
                if let reis::ei::device::Event::Destroyed { serial } = &ev {
                    self.last_serial = *serial;
                    self.devices.remove(&device);
                    return;
                }
                let data = self.devices.entry(device.clone()).or_default();
                match ev {
                    reis::ei::device::Event::DeviceType { device_type } => {
                        data.device_type = Some(device_type);
                    }
                    reis::ei::device::Event::Interface { object } => {
                        data.interfaces
                            .insert(object.interface().to_owned(), object);
                    }
                    reis::ei::device::Event::Region {
                        offset_x,
                        offset_y,
                        width,
                        hight,
                        scale: _,
                    } => {
                        // reis 0.7 keeps the misspelled "hight" field name
                        // for ABI compatibility — see the protocol comment.
                        if width > 0 && hight > 0 {
                            data.regions.push(RegionRect {
                                offset_x: offset_x as f32,
                                offset_y: offset_y as f32,
                                width: width as f32,
                                height: hight as f32,
                            });
                        }
                    }
                    reis::ei::device::Event::Resumed { serial } => {
                        data.resumed = true;
                        data.resumed_serial = Some(serial);
                        self.last_serial = serial;
                        // A RemoteDesktop session is one emulation transaction,
                        // not one transaction per click. Mutter can neutralize a
                        // device stopped in the same batch as its frame. Match
                        // libei's reference client: start on Resumed and keep it
                        // active until the device is paused or disconnected.
                        self.sequence = self.sequence.wrapping_add(1);
                        device.start_emulating(serial, self.sequence);
                    }
                    reis::ei::device::Event::Paused { serial } => {
                        data.resumed = false;
                        data.resumed_serial = None;
                        self.last_serial = serial;
                    }
                    _ => {}
                }
            }
            Event::Keyboard(
                _kb,
                reis::ei::keyboard::Event::Keymap {
                    keymap_type: reis::ei::keyboard::KeymapType::Xkb,
                    size,
                    keymap,
                },
            ) => {
                self.load_xkb_keymap(keymap, size);
            }
            Event::Keyboard(
                _kb,
                reis::ei::keyboard::Event::Modifiers {
                    serial,
                    depressed,
                    locked,
                    latched,
                    group,
                },
            ) => {
                self.last_serial = serial;
                self.keyboard = Some(KeyboardState {
                    depressed,
                    latched,
                    locked,
                    group,
                });
                EIS_REPORTS_KEYBOARD.store(true, Ordering::Release);
            }
            _ => {}
        }
    }

    /// Compile the compositor's xkb keymap (from the `ei_keyboard` `Keymap` fd), so
    /// key typing follows the user's real layout. On any failure there is no
    /// keymap, and typing keys is refused rather than guessed.
    fn load_xkb_keymap(&mut self, fd: std::os::unix::io::OwnedFd, size: u32) {
        use std::io::{Read, Seek, SeekFrom};
        self.keymap = None;
        // Sanity-cap the size from the (trusted, but possibly buggy) compositor
        // event: real xkb keymaps are a few KiB; refuse absurd values rather
        // than attempt a multi-GB allocation.
        if size == 0 || size as usize > 16 * 1024 * 1024 {
            return;
        }
        let mut file = std::fs::File::from(fd);
        let mut buf = vec![0u8; size as usize];
        let _ = file.seek(SeekFrom::Start(0));
        if file.read_exact(&mut buf).is_err() {
            return;
        }
        // The keymap buffer is NUL-terminated text.
        let text = match buf.iter().position(|&b| b == 0) {
            Some(n) => String::from_utf8_lossy(&buf[..n]).into_owned(),
            None => String::from_utf8_lossy(&buf).into_owned(),
        };
        self.keymap = xkb::Keymap::new_from_string(
            &xkb::Context::new(
                xkb::CONTEXT_NO_DEFAULT_INCLUDES | xkb::CONTEXT_NO_ENVIRONMENT_NAMES,
            ),
            text,
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        );
    }

    /// True once the device THIS command needs has been negotiated and
    /// `Resumed`. Gating per-command (rather than on one global pointer check)
    /// means a keyboard-only session doesn't stall keyboard commands waiting for
    /// an absolute-pointer device that never arrives — and vice versa. Commands
    /// run before their device exists fail with "no EIS device negotiated yet",
    /// so `run_calloop` queues them until this holds (or READY_TIMEOUT elapses).
    fn cmd_ready(&self, cmd: &Cmd) -> bool {
        if !self.device_is_settled() {
            return false;
        }
        match cmd {
            Cmd::WaitReady { interface, .. } => self.device_with_interface(interface).is_some(),
            Cmd::Click { .. } | Cmd::MoveAbsolute { .. } | Cmd::Drag { .. } => {
                self.device_with_interface("ei_pointer_absolute").is_some()
            }
            Cmd::Scroll { .. } => self.device_with_interface("ei_scroll").is_some(),
            Cmd::PressKey { .. } | Cmd::KeySequence { .. } => {
                self.device_with_interface("ei_keyboard").is_some()
            }
            Cmd::TypeText { .. } => {
                let keyboard = self.device_with_interface("ei_keyboard").is_some();
                (self.device_with_interface("ei_text").is_some() || keyboard)
                    && (!keyboard || self.keyboard_settled())
            }
        }
    }

    fn handle_command(
        &mut self,
        Request {
            cmd,
            ticket: budget,
        }: Request,
    ) {
        if let Cmd::TypeText {
            text,
            desktop,
            ticket,
            reply,
        } = cmd
        {
            self.start_text(&text, desktop, ticket, budget, reply);
            return;
        }
        let result = self.run_command(&cmd, &budget);
        let needs_sync = !matches!(cmd, Cmd::WaitReady { .. });
        let reply = cmd.into_reply();
        if result.is_ok() && needs_sync {
            if let (Some(connection), Some(context)) = (&self.connection, &self.context) {
                // A socket flush is not delivery. Hold the caller's focus guard
                // until EIS acknowledges all preceding input frames.
                let callback = connection.sync(1);
                if let Err(error) = flush_to_eis(context) {
                    self.lost.set(true);
                    let _ = reply.send(Err(error));
                    return;
                }
                self.pending_sync
                    .insert(callback, (reply, std::time::Instant::now()));
            } else {
                let _ = reply.send(Err(anyhow::anyhow!(
                    "EIS connection unavailable for input acknowledgement"
                )));
            }
        } else {
            let _ = reply.send(result);
        }
    }

    /// Flush within the same admission as the events. A failed flush
    /// retires the connection, so later loop iterations cannot transmit
    /// buffered input after the caller has been told the attempt failed.
    fn emit(&self, ticket: &Ticket, send: impl FnOnce()) -> anyhow::Result<()> {
        ticket.admit(|| {
            send();
            self.flush_input()
        })?
    }

    fn flush_input(&self) -> anyhow::Result<()> {
        let context = self
            .context
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing EIS connection"))?;
        flush_to_eis(context).inspect_err(|_| self.lost.set(true))
    }

    fn run_command(&mut self, cmd: &Cmd, budget: &Ticket) -> anyhow::Result<()> {
        match cmd {
            Cmd::WaitReady { interface, .. } => {
                self.device_with_interface(interface).ok_or_else(|| {
                    anyhow::anyhow!("no resumed EIS {interface} device negotiated within 20s")
                })?;
            }
            Cmd::Click { x, y, button, .. } => {
                let device = self.pointer_device_for(*x, *y)?;
                let serial = self.last_serial;
                let ptr_abs =
                    require_device_interface::<reis::ei::PointerAbsolute>(&self.devices, &device)?;
                let btn = require_device_interface::<reis::ei::Button>(&self.devices, &device)?;

                self.emit(budget, || {
                    ptr_abs.motion_absolute(*x as f32, *y as f32);
                    btn.button(button.to_evdev(), reis::ei::button::ButtonState::Press);
                    device.frame(serial, event_time_us());
                    btn.button(button.to_evdev(), reis::ei::button::ButtonState::Released);
                    device.frame(serial, event_time_us());
                })?;
            }
            Cmd::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
                steps,
                duration_ms,
                button,
                ..
            } => {
                let device = self.pointer_device_for(*from_x, *from_y)?;
                let serial = self.last_serial;
                let ptr_abs =
                    require_device_interface::<reis::ei::PointerAbsolute>(&self.devices, &device)?;
                let btn = require_device_interface::<reis::ei::Button>(&self.devices, &device)?;
                // A single EIS emulation session can't span devices: the end
                // must lie in a region of the device the start resolved to.
                let regions = self
                    .devices
                    .get(&device)
                    .map(|d| d.regions.as_slice())
                    .unwrap_or_default();
                route_absolute([((), regions)], *to_x, *to_y)?;
                let (from_rx, from_ry) = (*from_x as f32, *from_y as f32);
                let (to_rx, to_ry) = (*to_x as f32, *to_y as f32);

                self.emit(budget, || {
                    ptr_abs.motion_absolute(from_rx, from_ry);
                    device.frame(serial, event_time_us());
                })?;
                self.emit(budget, || {
                    btn.button(button.to_evdev(), reis::ei::button::ButtonState::Press);
                    device.frame(serial, event_time_us());
                })?;
                let motion = (|| -> anyhow::Result<()> {
                    // Bound the interpolation: run_command executes synchronously in
                    // the worker loop, so a huge step count would block EIS event
                    // processing (incl. Ping) and balloon the unflushed request queue.
                    let n = (*steps).clamp(1, 500);
                    let delay = drag_step_delay(*duration_ms, n);
                    for s in 1..=n {
                        let t = s as f32 / n as f32;
                        let ix = from_rx + (to_rx - from_rx) * t;
                        let iy = from_ry + (to_ry - from_ry) * t;
                        self.emit(budget, || {
                            ptr_abs.motion_absolute(ix, iy);
                            device.frame(serial, event_time_us());
                        })?;
                        if !delay.is_zero() && s < n {
                            thread::sleep(
                                delay
                                    .min(budget.deadline.saturating_duration_since(Instant::now())),
                            );
                        }
                    }
                    Ok(())
                })();
                // A release is cleanup, even after cancellation. It is the
                // only frame allowed outside admission.
                btn.button(button.to_evdev(), reis::ei::button::ButtonState::Released);
                device.frame(serial, event_time_us());
                self.flush_input()?;
                motion?;
            }
            Cmd::MoveAbsolute { x, y, .. } => {
                let device = self.pointer_device_for(*x, *y)?;
                let serial = self.last_serial;
                let ptr_abs =
                    require_device_interface::<reis::ei::PointerAbsolute>(&self.devices, &device)?;

                self.emit(budget, || {
                    ptr_abs.motion_absolute(*x as f32, *y as f32);
                    device.frame(serial, event_time_us());
                })?;
            }
            Cmd::Scroll { dx, dy, .. } => {
                let device = self.device_with_interface("ei_scroll").ok_or_else(|| {
                    anyhow::anyhow!("no EIS scroll device negotiated yet — wait for handshake")
                })?;
                let serial = self.last_serial;
                let scroll = require_device_interface::<reis::ei::Scroll>(&self.devices, &device)?;

                self.emit(budget, || {
                    scroll.scroll(*dx as f32, *dy as f32);
                    device.frame(serial, event_time_us());
                })?;
            }
            Cmd::PressKey { keycode, .. } => {
                let device = self.device_with_interface("ei_keyboard").ok_or_else(|| {
                    anyhow::anyhow!("no EIS keyboard device negotiated yet — wait for handshake")
                })?;
                let serial = self.last_serial;
                let kb = require_device_interface::<reis::ei::Keyboard>(&self.devices, &device)?;

                self.emit(budget, || {
                    kb.key(*keycode, reis::ei::keyboard::KeyState::Press);
                    device.frame(serial, event_time_us());
                    kb.key(*keycode, reis::ei::keyboard::KeyState::Released);
                    device.frame(serial, event_time_us());
                })?;
            }
            Cmd::KeySequence { transitions, .. } => {
                let device = self.device_with_interface("ei_keyboard").ok_or_else(|| {
                    anyhow::anyhow!("no EIS keyboard device negotiated yet — wait for handshake")
                })?;
                let serial = self.last_serial;
                let kb = require_device_interface::<reis::ei::Keyboard>(&self.devices, &device)?;

                self.emit(budget, || {
                    emit_key_transitions(transitions, |transition, _frame| {
                        let (keycode, state) = match transition {
                            KeyTransition::Press(keycode) => {
                                (keycode, reis::ei::keyboard::KeyState::Press)
                            }
                            KeyTransition::Release(keycode) => {
                                (keycode, reis::ei::keyboard::KeyState::Released)
                            }
                        };
                        kb.key(keycode, state);
                        device.frame(serial, event_time_us());
                    });
                })?;
            }
            Cmd::TypeText { .. } => unreachable!(),
        }
        Ok(())
    }

    /// Whether the worker has heard all it will about the keyboard.
    fn keyboard_settled(&self) -> bool {
        match self.keyboard_probe {
            KeyboardProbe::NotSent => self.keyboard.is_some(),
            KeyboardProbe::Sent(..) => false,
            KeyboardProbe::Finished => true,
        }
    }

    /// Before the first text, tap Shift: a no-op in any app, but a change, so KWin
    /// 6.8 reports the keyboard's layout and locks. EIS acknowledges the tap after
    /// any such report. A compositor that says nothing by then never will.
    fn probe_keyboard(&mut self, ticket: &Ticket) {
        const SHIFT: u32 = 42;
        match &self.keyboard_probe {
            KeyboardProbe::Finished => {}
            KeyboardProbe::Sent(_, sent) => {
                if sent.elapsed() >= ACK_WAIT {
                    self.keyboard_probe = KeyboardProbe::Finished;
                }
            }
            KeyboardProbe::NotSent if self.keyboard.is_some() => {
                self.keyboard_probe = KeyboardProbe::Finished;
            }
            KeyboardProbe::NotSent if self.device_is_settled() => {
                if let Ok(probe) = ticket.admit(|| self.tap_shift(SHIFT)) {
                    self.keyboard_probe = probe;
                }
            }
            KeyboardProbe::NotSent => {}
        }
    }

    fn tap_shift(&self, shift: u32) -> KeyboardProbe {
        let is_shift = self.keymap.as_ref().is_some_and(|map| {
            let code = xkb::Keycode::new(shift + EVDEV_OFFSET);
            map.key_get_syms_by_level(code, 0, 0) == [xkb::Keysym::Shift_L]
        });
        let (Some(connection), Some(context), true) = (&self.connection, &self.context, is_shift)
        else {
            return KeyboardProbe::Finished;
        };
        if self.send_tap(shift).is_err() {
            return KeyboardProbe::Finished;
        }
        let callback = connection.sync(1);
        if flush_to_eis(context).is_err() {
            self.lost.set(true);
        }
        KeyboardProbe::Sent(callback, Instant::now())
    }

    fn device_is_settled(&self) -> bool {
        const DEVICE_QUIET_PERIOD: Duration = Duration::from_millis(200);
        self.last_device_event
            .is_some_and(|last| last.elapsed() >= DEVICE_QUIET_PERIOD)
    }

    fn send_tap(&self, code: u32) -> anyhow::Result<()> {
        self.send_keys(&[TypedKey {
            code,
            modifiers: Vec::new(),
        }])
    }

    fn poll_timeout(&self) -> Duration {
        const IDLE_POLL: Duration = Duration::from_millis(20);
        self.text_job
            .as_ref()
            .filter(|job| job.unacknowledged.is_none())
            .map_or(IDLE_POLL, |job| {
                job.next_step_at
                    .saturating_duration_since(Instant::now())
                    .min(IDLE_POLL)
            })
    }

    /// Refuse `text` before anything goes out, or start sending it. The worker
    /// loop sends the rest, so it keeps serving EIS and the caller keeps waiting.
    fn start_text(
        &mut self,
        text: &str,
        desktop: DesktopFacts,
        ticket: Arc<TextTicket>,
        budget: Ticket,
        reply: Sender<anyhow::Result<()>>,
    ) {
        if budget.check().is_err() || !ticket.begin() {
            let _ = reply.send(Err(refused(NOT_READY)));
            return;
        }
        match self.text_route(text, desktop) {
            Ok((steps, settle)) => {
                self.text_job = Some(TextJob {
                    total: steps.iter().map(TextStep::chars).sum(),
                    done: 0,
                    steps: steps.into(),
                    settle,
                    next_step_at: Instant::now(),
                    unacknowledged: None,
                    ticket,
                    budget,
                    reply,
                });
                self.advance_text();
            }
            Err(refusal) => {
                let _ = reply.send(Err(refusal));
            }
        }
    }

    /// How `text` goes out: every character, or a refusal with nothing sent.
    ///
    /// Keys follow the layout that is active now and apps get them in order, but
    /// the layout must have every character. `ei_text` takes any character, with
    /// three limits: it reaches apps by a different path from keys, so the two can
    /// swap, which takes time between them; KWin turns a line feed into the
    /// `Linefeed` key that most apps ignore; and X11 apps lose what the layout
    /// lacks. So it is for text the keys can't type, into an app that isn't X11.
    fn text_route(
        &self,
        text: &str,
        desktop: DesktopFacts,
    ) -> anyhow::Result<(Vec<TextStep>, Duration)> {
        let xkb = xkb1()?;
        let text = with_line_feeds(text);
        for ch in text.chars() {
            text_sym(xkb, ch)?;
        }
        if self.device_with_interface("ei_keyboard").is_none() {
            if desktop.x11_app_may_have_focus {
                return Err(refused(
                    "the compositor offers no keyboard, and an X11 app may have focus and \
                     lose text it gets another way",
                ));
            }
            if desktop.window_bound {
                return Err(refused(
                    "the compositor offers no keyboard, and the text it takes another way \
                     would bypass KWin's input gate that binds it to the target window",
                ));
            }
            if text.contains('\n') {
                return Err(refused(
                    "the compositor offers no keyboard to press Return for a line break",
                ));
            }
            return Ok((vec![TextStep::Utf8(text.into_owned())], Duration::ZERO));
        }
        let ei_text = self.device_with_interface("ei_text").is_some();
        let keys_only = !ei_text || desktop.x11_app_may_have_focus || desktop.window_bound;
        if keys_only || text.contains('\n') {
            // Return is a key too, so a line break needs a keyboard state keys can trust.
            let (map, keyboard) = match &self.keymap {
                Some(map) => (map, keyboard_now(self.keyboard, desktop, map)?),
                None => return Err(refused("the compositor announced no keyboard layout")),
            };
            match plan_keys(xkb, &text, map, keyboard) {
                Ok(keys) => {
                    let steps = keys
                        .chunks(KEYS_PER_STEP)
                        .map(|keys| TextStep::Keys(keys.to_vec()))
                        .collect();
                    return Ok((steps, Duration::ZERO));
                }
                Err(refusal) if keys_only => return Err(refusal),
                Err(_) => {}
            }
        }
        Ok((text_parts(&text), PART_SETTLE))
    }

    /// Move the text going out one step along, if its time has come.
    fn advance_text(&mut self) {
        let Some(mut job) = self.text_job.take() else {
            return;
        };
        match self.drive_text(&mut job) {
            Ok(false) => self.text_job = Some(job),
            Ok(true) => {
                let _ = job.reply.send(Ok(()));
            }
            Err(error) => {
                let error = job.stopped(error);
                let _ = job.reply.send(Err(error));
            }
        }
    }

    /// True once all of the text has gone out and been acknowledged.
    fn drive_text(&self, job: &mut TextJob) -> anyhow::Result<bool> {
        anyhow::ensure!(!job.ticket.is_abandoned(), "the caller stopped waiting");
        if let Some((_, sent, _)) = &job.unacknowledged {
            anyhow::ensure!(sent.elapsed() < ACK_WAIT, NOT_ACKNOWLEDGED);
            return Ok(false);
        }
        let Some(step) = job.steps.front() else {
            return Ok(true);
        };
        if Instant::now() < job.next_step_at {
            return Ok(false);
        }
        job.budget.check_target()?;
        let callback = job.budget.action.admit(|| {
            anyhow::ensure!(!job.ticket.is_abandoned(), "the caller stopped waiting");
            self.send_text_step(step)
        })??;
        let chars = step.chars();
        job.steps.pop_front();
        job.unacknowledged = Some((callback, Instant::now(), chars));
        Ok(false)
    }

    /// Send one step and ask EIS to acknowledge it. Its keys are all released by
    /// the end of the step, so stopping between steps leaves nothing held.
    fn send_text_step(&self, step: &TextStep) -> anyhow::Result<reis::ei::Callback> {
        let serial = self.last_serial;
        match step {
            TextStep::Utf8(text) => {
                let device = self
                    .device_with_interface("ei_text")
                    .ok_or_else(|| anyhow::anyhow!("the EIS text device went away"))?;
                require_device_interface::<reis::ei::Text>(&self.devices, &device)?.utf8(text);
                device.frame(serial, event_time_us());
            }
            TextStep::Return => self.send_tap(KEY_ENTER)?,
            TextStep::Keys(keys) => self.send_keys(keys)?,
        }
        let Some(connection) = &self.connection else {
            anyhow::bail!("EIS connection unavailable for input acknowledgement");
        };
        let callback = connection.sync(1);
        self.flush_input()?;
        Ok(callback)
    }

    fn send_keys(&self, keys: &[TypedKey]) -> anyhow::Result<()> {
        use reis::ei::keyboard::KeyState::{Press, Released};
        let device = self
            .device_with_interface("ei_keyboard")
            .ok_or_else(|| anyhow::anyhow!("the EIS keyboard device went away"))?;
        let kb = require_device_interface::<reis::ei::Keyboard>(&self.devices, &device)?;
        let serial = self.last_serial;
        let send = |code: u32, state| {
            kb.key(code, state);
            device.frame(serial, event_time_us());
        };
        for key in keys {
            key.modifiers.iter().for_each(|&m| send(m, Press));
            send(key.code, Press);
            send(key.code, Released);
            key.modifiers.iter().rev().for_each(|&m| send(m, Released));
        }
        Ok(())
    }

    /// Pick the absolute-pointer device whose announced Region contains
    /// `(x, y)`. The region only selects the device: coordinates are
    /// desktop-layout positions and are sent to EIS unchanged. When regions
    /// were announced but none contains the point this is an error, since EIS
    /// would silently drop the motion. Only when no region was announced at all
    /// does it fall back to the first absolute-pointer device.
    fn pointer_device_for(&self, x: f64, y: f64) -> anyhow::Result<reis::ei::Device> {
        // Mutter/KWin split the relative and absolute pointers onto separate
        // devices, and only the absolute one accepts an absolute warp.
        let candidates = self
            .devices
            .iter()
            .filter(|(_, data)| data.resumed && data.interfaces.contains_key("ei_pointer_absolute"))
            .map(|(device, data)| (device, data.regions.as_slice()));
        if let Some(device) = route_absolute(candidates, x, y)? {
            return Ok(device.clone());
        }
        self.device_with_interface("ei_pointer_absolute")
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "no EIS absolute-pointer device negotiated yet — wait for handshake"
                )
            })
    }

    /// The negotiated device that exposes `iface` (e.g. `ei_pointer_absolute`,
    /// `ei_scroll`, `ei_keyboard`, `ei_text`). Mutter/KWin announce one device
    /// per capability group — a relative pointer, an absolute pointer, a
    /// keyboard — so a command must pick the device carrying the interface it
    /// needs, not just "the first virtual device" (which may be the relative
    /// pointer that has no `ei_pointer_absolute`).
    fn device_with_interface(&self, iface: &str) -> Option<reis::ei::Device> {
        self.devices
            .iter()
            .filter(|(_, data)| data.resumed && data.interfaces.contains_key(iface))
            .max_by_key(|(_, data)| data.resumed_serial.unwrap_or(0))
            .map(|(d, _)| d.clone())
    }
}

fn require_device_interface<T: reis::Interface>(
    devices: &HashMap<reis::ei::Device, DeviceData>,
    device: &reis::ei::Device,
) -> anyhow::Result<T> {
    device_interface::<T>(devices, device)
        .ok_or_else(|| anyhow::anyhow!("EIS device lacks required {} interface", T::NAME))
}

fn device_interface<T: reis::Interface>(
    devices: &HashMap<reis::ei::Device, DeviceData>,
    device: &reis::ei::Device,
) -> Option<T> {
    devices
        .get(device)?
        .interfaces
        .get(T::NAME)?
        .clone()
        .downcast()
}

fn drag_step_delay(duration_ms: u64, steps: u32) -> std::time::Duration {
    let frames = u64::from(steps.clamp(1, 500));
    std::time::Duration::from_micros(
        duration_ms
            .min(10_000)
            .saturating_mul(1_000)
            .checked_div(frames)
            .unwrap_or(0),
    )
}

impl Cmd {
    fn into_reply(self) -> Sender<anyhow::Result<()>> {
        match self {
            Cmd::WaitReady { reply, .. }
            | Cmd::Click { reply, .. }
            | Cmd::MoveAbsolute { reply, .. }
            | Cmd::Scroll { reply, .. }
            | Cmd::TypeText { reply, .. }
            | Cmd::PressKey { reply, .. }
            | Cmd::KeySequence { reply, .. }
            | Cmd::Drag { reply, .. } => reply,
        }
    }
}

/// Never keep unsent frames for an unbounded later flush.
fn flush_to_eis(context: &reis::ei::Context) -> anyhow::Result<()> {
    context.flush().map_err(std::io::Error::from)?;
    Ok(())
}

const ACK_WAIT: Duration = Duration::from_secs(5);
const NOT_ACKNOWLEDGED: &str = "EIS did not acknowledge input within 5s; delivery is unknown";
/// Text and keys reach an app by separate paths, so each part gets time to land
/// before the next one is sent.
const PART_SETTLE: Duration = Duration::from_millis(50);
/// Keys sent before waiting for EIS to catch up, so a long text never outruns it.
const KEYS_PER_STEP: usize = 64;
const KEY_ENTER: u32 = 28;

/// A piece of a text going out, acknowledged by EIS before the next.
#[derive(Clone, Debug, PartialEq, Eq)]
enum TextStep {
    Utf8(String),
    Return,
    Keys(Vec<TypedKey>),
}

impl TextStep {
    fn chars(&self) -> usize {
        match self {
            TextStep::Utf8(text) => text.chars().count(),
            TextStep::Return => 1,
            TextStep::Keys(keys) => keys.len(),
        }
    }
}

struct TextJob {
    steps: VecDeque<TextStep>,
    settle: Duration,
    total: usize,
    done: usize,
    next_step_at: Instant,
    /// The step EIS has not acknowledged: its callback, when it went, its characters.
    unacknowledged: Option<(reis::ei::Callback, Instant, usize)>,
    ticket: Arc<TextTicket>,
    budget: Ticket,
    reply: Sender<anyhow::Result<()>>,
}

impl TextJob {
    fn acknowledge(&mut self, callback: &reis::ei::Callback) {
        if let Some((_, _, chars)) = self
            .unacknowledged
            .take_if(|(waiting_for, _, _)| waiting_for == callback)
        {
            self.done += chars;
            self.next_step_at = Instant::now() + self.settle;
            self.ticket.advance();
        }
    }

    /// `error` as the caller should see it. A stop before anything went out keeps
    /// its code; a later one says how far it got, without the code that means no
    /// effect, as niri's keyboard does.
    fn stopped(&self, error: anyhow::Error) -> anyhow::Error {
        let (done, total) = (self.done, self.total);
        match &self.unacknowledged {
            None if done == 0 => error,
            None => anyhow::anyhow!("type_text stopped after {done} of {total} characters: {error:#}"),
            Some((_, _, chars)) => anyhow::anyhow!(
                "type_text stopped after {done} of {total} characters, and the next {chars} may have gone out: {error:#}"
            ),
        }
    }
}

/// A compositor that reports the keyboard only when it changes has to see a change
/// first, or text would start out on a state nobody told the worker about.
#[derive(Default)]
enum KeyboardProbe {
    #[default]
    NotSent,
    Sent(reis::ei::Callback, Instant),
    Finished,
}

/// The compositor's keyboard state, which decides what a key press types: EIS
/// keys go through the compositor's own xkb state, with its active layout and
/// its locks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct KeyboardState {
    depressed: u32,
    latched: u32,
    locked: u32,
    group: u32,
}

/// The keyboard's state right now: what EIS last said or, when it has said
/// nothing, what the compositor said when asked. A keymap with several layouts and
/// no word on which is active is refused, since any guess can type wrong letters.
/// So is a held or latched modifier key, or no word on them, since a held Shift
/// turns `a` into `A`, `1` into `!` and Return into Shift+Return.
fn keyboard_now(
    reported: Option<KeyboardState>,
    desktop: DesktopFacts,
    map: &xkb::Keymap,
) -> anyhow::Result<KeyboardState> {
    if let Some(keyboard) = reported {
        if keyboard.depressed | keyboard.latched != 0 {
            return Err(refused(MODIFIER_HELD));
        }
        return Ok(keyboard);
    }
    let group = match desktop.active_layout {
        Some(group) => group,
        None if map.num_layouts() <= 1 => 0,
        None => {
            return Err(refused(format!(
                "the keymap has {} layouts and the compositor doesn't say which is active",
                map.num_layouts()
            )))
        }
    };
    let locks = desktop.lock_keys.ok_or_else(|| {
        refused(
            "the compositor doesn't say which lock and modifier keys are on, so keys could \
             type something else; on KDE Plasma 6.3 to 6.5, `cua-driver kwin-capture on` lets \
             the driver read them",
        )
    })?;
    if locks.modifier_held {
        return Err(refused(MODIFIER_HELD));
    }
    let lock_mask = |on: bool, name: &str| match on {
        true => 1_u32.checked_shl(map.mod_get_index(name)).unwrap_or(0),
        false => 0,
    };
    Ok(KeyboardState {
        group,
        locked: lock_mask(locks.caps, xkb::MOD_NAME_CAPS) | lock_mask(locks.num, xkb::MOD_NAME_NUM),
        ..KeyboardState::default()
    })
}

const MODIFIER_HELD: &str =
    "a modifier key is held or latched, so keys would not type what they say";

/// One key press that types a character on the active layout, and the modifier
/// keys to hold around it, in press order.
#[derive(Clone, Debug, PartialEq, Eq)]
struct TypedKey {
    code: u32,
    modifiers: Vec<u32>,
}

/// Whether holding `modifiers` and pressing `code` types `sym`, worked out with
/// the same xkb state machine the compositor runs.
fn types_sym(
    map: &xkb::Keymap,
    keyboard: KeyboardState,
    modifiers: &[u32],
    code: xkb::Keycode,
    sym: xkb::Keysym,
) -> bool {
    let mut state = xkb::State::new(map);
    state.update_mask(0, 0, keyboard.locked, 0, 0, keyboard.group);
    for &modifier in modifiers {
        state.update_key(
            xkb::Keycode::new(modifier + EVDEV_OFFSET),
            xkb::KeyDirection::Down,
        );
    }
    state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE) == keyboard.group
        && state.key_get_one_sym(code) == sym
}

/// The key that types `sym` now, on a key every app receives, and the fewest
/// modifiers to hold for it. Which ones depends on the locks: under Caps Lock, `a`
/// takes Shift. Modifier keys can depend on each other (Shift held first turns
/// some AltGr keys into `Multi_key`), so both press orders are tried.
fn typed_key(
    xkb: &Xkb1,
    map: &xkb::Keymap,
    keyboard: KeyboardState,
    chords: &[Vec<u32>],
    sym: xkb::Keysym,
) -> Option<TypedKey> {
    let (code, modifiers) = find_key(xkb, map, keyboard.group, sym, |code, _| {
        chords.iter().find_map(|chord| {
            let reversed = chord.iter().rev().copied().collect();
            let order = [chord.clone(), reversed]
                .into_iter()
                .find(|order| types_sym(map, keyboard, order, code, sym))?;
            Some((u32::try_from(order.len()).ok()?, order))
        })
    })?;
    chromium_receives(code).then_some(TypedKey { code, modifiers })
}

/// Resolve every character before any key is sent, so a string the keymap cannot
/// produce right now is refused whole instead of arriving wrong or short.
/// `keyboard` holds no modifier key: [`keyboard_now`] refuses one that does.
fn plan_keys(
    xkb: &Xkb1,
    text: &str,
    map: &xkb::Keymap,
    keyboard: KeyboardState,
) -> anyhow::Result<Vec<TypedKey>> {
    let chords = modifier_chords(map, keyboard.group);
    let mut known = HashMap::new();
    let mut plan = Vec::with_capacity(text.len());
    let mut missing = String::new();
    for ch in text.chars() {
        let sym = text_sym(xkb, ch)?;
        let key = known
            .entry(ch)
            .or_insert_with(|| typed_key(xkb, map, keyboard, &chords, sym));
        match key {
            Some(key) => plan.push(key.clone()),
            None if missing.contains(ch) => {}
            None => missing.push(ch),
        }
    }
    if missing.is_empty() {
        Ok(plan)
    } else {
        Err(refused(format!(
            "the active keyboard layout has no key for {missing:?}. Use set_value on the \
             element, or clipboard_write and then hotkey ctrl+v"
        )))
    }
}

/// Whether an X11 app has, or may have, keyboard focus. KWin types a character
/// the layout lacks by swapping in a keymap, pressing F24 and swapping back at
/// once. Xwayland apps read the keymap after that, so the character is lost with
/// no error, and such text must go as keys, which refuse it. So only a clear "no"
/// counts as no: no X server to ask, or one that says a Wayland app has focus. A
/// server that doesn't answer in time is a maybe, and one probe waits on it at a
/// time, so a hung server holds at most one thread and socket.
fn x11_app_may_have_focus() -> bool {
    const ANSWER_WITHIN: Duration = Duration::from_millis(250);
    static PROBING: AtomicBool = AtomicBool::new(false);
    if std::env::var_os("DISPLAY").is_none() && !x11_socket_exists() {
        return false;
    }
    if PROBING.swap(true, Ordering::AcqRel) {
        return true;
    }
    let (sender, receiver) = bounded(1);
    let probe = thread::Builder::new()
        .name("cua-libei-x11-focus".into())
        .spawn(move || {
            let answer = crate::x11::active_window_is_a_client();
            PROBING.store(false, Ordering::Release);
            let _ = sender.send(answer);
        });
    if probe.is_err() {
        PROBING.store(false, Ordering::Release);
        return true;
    }
    !matches!(receiver.recv_timeout(ANSWER_WITHIN), Ok(Some(false)))
}

/// Whether an X server has a socket here, for a driver started without `DISPLAY`.
fn x11_socket_exists() -> bool {
    std::fs::read_dir("/tmp/.X11-unix").is_ok_and(|mut sockets| {
        sockets.any(|socket| {
            socket.is_ok_and(|socket| socket.file_name().as_encoded_bytes().starts_with(b"X"))
        })
    })
}

/// Cut `text` at its line endings. KWin turns a newline sent as text into the
/// `Linefeed` key, which X11 apps ignore, so those go as presses of Return.
fn text_parts(text: &str) -> Vec<TextStep> {
    let text = with_line_feeds(text);
    let mut parts = Vec::new();
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            parts.push(TextStep::Return);
        }
        if !line.is_empty() {
            parts.push(TextStep::Utf8(line.to_string()));
        }
    }
    parts
}

#[cfg(test)]
pub(super) mod local_eis {
    use super::*;
    use reis::enumflags2::BitFlags;
    use reis::handshake::EisHandshaker;
    use reis::request::{DeviceCapability, EisRequest, EisRequestConverter};
    use reis::PendingRequestResult;
    use std::io::Write;
    use std::os::fd::AsFd;
    use std::sync::Mutex;

    #[derive(Clone, Debug, PartialEq)]
    pub(in crate::wayland) enum Emitted {
        Motion(String, f32, f32),
        Button(u32, bool),
        Scroll(f32, f32),
        Key(u32, bool),
        Text(String),
    }

    /// What a test asks the EIS server to do. The server answers on `done` once
    /// it has written the change, which then precedes any later acknowledgement.
    pub(in crate::wayland::libei) enum Control {
        Modifiers(KeyboardState),
        /// Pause or resume the `ei_text` device.
        TextDevice {
            resumed: bool,
        },
        /// Pause or resume the `ei_keyboard` device.
        KeyboardDevice {
            resumed: bool,
        },
        /// Pause every device once the next text arrives.
        PauseOnText,
        /// Resume every device.
        ResumeAll,
        /// Stop reading from the client: EIS is stuck.
        Wedge(bool),
    }

    const DEVICES: [(&str, &[u32]); 2] = [("wide", &[0, 3840]), ("far", &[10_000])];
    /// A real keymap: `us` is layout 0 and `de` is layout 1, with AltGr.
    const KEYMAP: &str = include_str!("../../tests/fixtures/niri-us-de.xkb");

    type Log = Arc<Mutex<Vec<Emitted>>>;

    struct Server {
        ctx: reis::eis::Context,
        handshaker: Option<EisHandshaker>,
        converter: Option<EisRequestConverter>,
        devices: Vec<reis::request::Device>,
        log: Log,
        keyboard: Option<reis::request::Device>,
        text: Option<reis::request::Device>,
        pause_on_text: bool,
        reports_on_key: Option<KeyboardState>,
        wedged: bool,
    }

    impl Server {
        fn pump(&mut self) {
            if self.wedged || self.ctx.read().is_err() {
                return;
            }
            while let Some(PendingRequestResult::Request(request)) = self.ctx.pending_request() {
                if let Some(handshaker) = self.handshaker.as_mut() {
                    if let Some(resp) = handshaker.handle_request(request).unwrap() {
                        let converter = EisRequestConverter::new(&self.ctx, resp, 1);
                        let _ = converter.handle().add_seat(
                            Some("seat"),
                            DeviceCapability::PointerAbsolute
                                | DeviceCapability::Button
                                | DeviceCapability::Scroll
                                | DeviceCapability::Keyboard
                                | DeviceCapability::Text,
                        );
                        self.converter = Some(converter);
                        self.handshaker = None;
                    }
                    continue;
                }
                let converter = self.converter.as_mut().unwrap();
                converter.handle_request(request).unwrap();
                let requests: Vec<_> = std::iter::from_fn(|| converter.next_request()).collect();
                for request in requests {
                    self.record(request);
                }
            }
            let _ = self.ctx.flush();
        }

        fn record(&mut self, request: EisRequest) {
            let log_handle = self.log.clone();
            let mut log = log_handle.lock().unwrap();
            match request {
                EisRequest::Bind(bind) => {
                    for (name, offsets) in DEVICES {
                        let device = bind.seat.add_device(
                            Some(name),
                            reis::eis::device::DeviceType::Virtual,
                            BitFlags::from(DeviceCapability::PointerAbsolute)
                                | DeviceCapability::Button
                                | DeviceCapability::Scroll,
                            |device| {
                                for &x in offsets {
                                    device.device().region(x, 0, 3840, 2160, 1.0);
                                }
                            },
                        );
                        device.resumed();
                        self.devices.push(device);
                    }
                    let keyboard = bind.seat.add_device(
                        Some("keyboard"),
                        reis::eis::device::DeviceType::Virtual,
                        BitFlags::from(DeviceCapability::Keyboard),
                        send_keymap,
                    );
                    keyboard.resumed();
                    self.keyboard = Some(keyboard);
                    let text = bind.seat.add_device(
                        Some("text"),
                        reis::eis::device::DeviceType::Virtual,
                        BitFlags::from(DeviceCapability::Text),
                        |_| {},
                    );
                    text.resumed();
                    self.text = Some(text);
                }
                EisRequest::PointerMotionAbsolute(m) => log.push(Emitted::Motion(
                    m.device.name().unwrap_or_default().to_owned(),
                    m.dx_absolute,
                    m.dy_absolute,
                )),
                EisRequest::Button(b) => log.push(Emitted::Button(
                    b.button,
                    b.state == reis::eis::button::ButtonState::Press,
                )),
                EisRequest::ScrollDelta(s) => log.push(Emitted::Scroll(s.dx, s.dy)),
                EisRequest::KeyboardKey(k) => {
                    log.push(Emitted::Key(
                        k.key,
                        k.state == reis::eis::keyboard::KeyState::Press,
                    ));
                    if let Some(state) = self.reports_on_key {
                        drop(log);
                        // As KWin 6.8 does for a modifier key: held, then not.
                        let pressed = k.state == reis::eis::keyboard::KeyState::Press;
                        self.control(Control::Modifiers(KeyboardState {
                            depressed: u32::from(pressed),
                            ..state
                        }));
                        if pressed {
                            // Long enough for the client to see the key held.
                            let _ = self.ctx.flush();
                            thread::sleep(Duration::from_millis(100));
                        }
                    }
                }
                EisRequest::TextUtf8(t) => {
                    log.push(Emitted::Text(t.text));
                    if std::mem::take(&mut self.pause_on_text) {
                        self.devices
                            .iter()
                            .chain(&self.keyboard)
                            .chain(&self.text)
                            .for_each(reis::request::Device::paused);
                    }
                }
                _ => {}
            }
        }

        fn control(&mut self, control: Control) {
            match control {
                Control::Modifiers(state) => {
                    let keyboard = self.keyboard.as_ref().expect("the seat is bound");
                    let converter = self.converter.as_ref().expect("the seat is bound");
                    let interface = keyboard
                        .interface::<reis::eis::Keyboard>()
                        .expect("the device has a keyboard");
                    converter.handle().with_next_serial(|serial| {
                        interface.modifiers(
                            serial,
                            state.depressed,
                            state.locked,
                            state.latched,
                            state.group,
                        );
                    });
                }
                Control::TextDevice { resumed } => {
                    let text = self.text.as_ref().expect("the seat is bound");
                    if resumed {
                        text.resumed();
                    } else {
                        text.paused();
                    }
                }
                Control::KeyboardDevice { resumed } => {
                    let keyboard = self.keyboard.as_ref().expect("the seat is bound");
                    if resumed {
                        keyboard.resumed();
                    } else {
                        keyboard.paused();
                    }
                }
                Control::PauseOnText => self.pause_on_text = true,
                Control::ResumeAll => self
                    .devices
                    .iter()
                    .chain(&self.keyboard)
                    .chain(&self.text)
                    .for_each(reis::request::Device::resumed),
                Control::Wedge(wedged) => self.wedged = wedged,
            }
            let _ = self.ctx.flush();
        }
    }

    fn send_keymap(device: &reis::request::Device) {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(KEYMAP.as_bytes()).unwrap();
        device
            .interface::<reis::eis::Keyboard>()
            .expect("the device has a keyboard")
            .keymap(
                reis::eis::keyboard::KeymapType::Xkb,
                u32::try_from(KEYMAP.len()).unwrap(),
                file.as_fd(),
            );
    }

    /// The real worker loop against a local EIS server, the same way `worker`
    /// runs it.
    pub(in crate::wayland::libei) struct LocalEis {
        pub(in crate::wayland::libei) tx: Sender<Request>,
        pub(in crate::wayland::libei) log: Log,
        controls: Sender<(Control, Sender<()>)>,
    }

    impl LocalEis {
        /// A compositor that reports `reports_on_key`, if any, at each key: KWin
        /// 6.8 reports only changes, and KWin before it never does.
        pub(in crate::wayland::libei) fn start(reports_on_key: Option<KeyboardState>) -> Self {
            use std::os::unix::net::UnixStream;
            let log = Log::default();
            let (tx, rx) = request_channel();
            let (client_end, server_end) = UnixStream::pair().unwrap();
            let client = reis::ei::Context::new(client_end).unwrap();
            let ctx = reis::eis::Context::new(server_end).unwrap();
            let handshaker = EisHandshaker::new(&ctx, 1);
            let mut server = Server {
                ctx,
                handshaker: Some(handshaker),
                converter: None,
                devices: Vec::new(),
                log: log.clone(),
                keyboard: None,
                text: None,
                pause_on_text: false,
                reports_on_key,
                wedged: false,
            };
            let (controls, requests) = bounded::<(Control, Sender<()>)>(1);
            thread::spawn(move || {
                let _ = client.handshake();
                let _ = client.flush();
                let _ = run_calloop(client, rx, None);
            });
            thread::spawn(move || loop {
                server.pump();
                match requests.try_recv() {
                    Ok((control, done)) => {
                        server.control(control);
                        let _ = done.send(());
                    }
                    Err(crossbeam_channel::TryRecvError::Empty) => {}
                    Err(crossbeam_channel::TryRecvError::Disconnected) => break,
                }
                thread::sleep(Duration::from_millis(1));
            });
            Self { tx, log, controls }
        }

        fn control(&self, control: Control) {
            let (done, finished) = bounded(1);
            self.controls.send((control, done)).unwrap();
            finished.recv().unwrap();
        }
    }

    pub(super) fn wait_for_press(button: u32) {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            if install()
                .local
                .log
                .lock()
                .unwrap()
                .contains(&Emitted::Button(button, true))
            {
                break;
            }
            assert!(Instant::now() < until, "server never saw a held button");
            thread::sleep(Duration::from_millis(1));
        }
    }

    struct Fixture {
        local: LocalEis,
        gate: Mutex<()>,
    }

    /// The worker every public function in this process talks to. Its compositor
    /// has reported the keyboard, as Mutter does, so tests see only their own keys.
    fn install() -> &'static Fixture {
        static FIXTURE: OnceLock<Fixture> = OnceLock::new();
        FIXTURE.get_or_init(|| {
            let local = LocalEis::start(None);
            SUPERVISOR.fixture(local.tx.clone());
            wait_keyboard_ready().unwrap();
            local.control(Control::Modifiers(KeyboardState::default()));
            Fixture {
                local,
                gate: Mutex::new(()),
            }
        })
    }

    pub(in crate::wayland::libei) fn control(control: Control) {
        install().local.control(control);
    }

    /// Run `f` against a local EIS server and return what the server received
    /// from it. A trailing barrier motion guarantees events from commands that
    /// failed early are not still in flight when the log is read.
    pub(in crate::wayland) fn record<R>(f: impl FnOnce() -> R) -> (R, Vec<Emitted>) {
        let fixture = install();
        let _gate = fixture.gate.lock().unwrap_or_else(|e| e.into_inner());
        fixture.local.log.lock().unwrap().clear();
        let result = f();
        move_absolute(crate::layout::space::Aimed::fixture((1, 1), None)).unwrap();
        let mut events = std::mem::take(&mut *fixture.local.log.lock().unwrap());
        assert!(matches!(events.pop(), Some(Emitted::Motion(_, x, y)) if x == 1.0 && y == 1.0));
        (result, events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_sequence_accepts_empty_and_maximum_length_requests() {
        assert!(validate_key_sequence(&[]).is_ok());

        let transitions = vec![KeyTransition::Press(29); MAX_KEY_SEQUENCE_TRANSITIONS];
        assert!(validate_key_sequence(&transitions).is_ok());
    }

    #[test]
    fn key_sequence_rejects_requests_over_the_worker_bound() {
        let transitions = vec![KeyTransition::Release(29); MAX_KEY_SEQUENCE_TRANSITIONS + 1];
        let error = validate_key_sequence(&transitions).unwrap_err();

        assert_eq!(
            error.to_string(),
            "libei key sequence has 65 transitions; maximum is 64"
        );
    }

    #[test]
    fn drag_duration_is_distributed_across_motion_frames() {
        let delay = drag_step_delay(500, 30);
        assert_eq!(delay, std::time::Duration::from_micros(16_666));
        assert!(delay.saturating_mul(30) <= std::time::Duration::from_millis(500));
        assert_eq!(drag_step_delay(0, 30), std::time::Duration::from_millis(0));
    }

    #[test]
    fn key_sequence_preserves_transition_order_and_assigns_frames() {
        let transitions = [
            KeyTransition::Press(29),
            KeyTransition::Press(46),
            KeyTransition::Release(46),
            KeyTransition::Release(29),
        ];
        let mut emitted = Vec::new();

        emit_key_transitions(&transitions, |transition, frame| {
            emitted.push((transition, frame));
        });

        assert_eq!(
            emitted,
            vec![
                (KeyTransition::Press(29), 0),
                (KeyTransition::Press(46), 1),
                (KeyTransition::Release(46), 2),
                (KeyTransition::Release(29), 3),
            ]
        );
    }

    use local_eis::{record, Emitted};

    fn motion(device: &str, x: f32, y: f32) -> Emitted {
        Emitted::Motion(device.into(), x, y)
    }

    const LEFT: u32 = 0x110;

    fn region(offset_x: f32) -> RegionRect {
        RegionRect {
            offset_x,
            offset_y: 0.0,
            width: 3840.0,
            height: 2160.0,
        }
    }

    #[test]
    fn unmatched_point_cannot_escape_through_an_empty_candidate() {
        let l = [region(0.0)];
        let none: [RegionRect; 0] = [];
        let mixed = [("empty", &none[..]), ("left", &l[..])];
        let err = route_absolute(mixed, 6237.0, 1014.0).unwrap_err();
        assert_eq!(
            err.to_string(),
            "libei: (6237, 1014) lies outside every announced pointer region"
        );
    }

    #[test]
    fn a_negative_layout_point_is_refused_even_inside_a_region() {
        let wrapped = RegionRect {
            offset_x: -1920.0,
            offset_y: 0.0,
            width: 1920.0,
            height: 1080.0,
        };
        let regions = [wrapped];
        let err = route_absolute([("left", &regions[..])], -100.0, 10.0).unwrap_err();
        assert_eq!(
            err.to_string(),
            "libei: (-100, 10) is left of or above the layout origin, which libei cannot address"
        );
    }

    #[test]
    fn no_announced_regions_falls_back() {
        let none: [RegionRect; 0] = [];
        assert_eq!(
            route_absolute([("abs", &none[..])], 6237.0, 1.0).unwrap(),
            None
        );
    }

    #[test]
    fn click_on_second_monitor_sends_layout_coordinate_unchanged() {
        let (result, events) = record(|| {
            click(
                crate::layout::space::Aimed::fixture((6237, 1014), None),
                Button::Left,
            )
        });
        result.unwrap();
        assert_eq!(
            events,
            vec![
                motion("wide", 6237.0, 1014.0),
                Emitted::Button(LEFT, true),
                Emitted::Button(LEFT, false),
            ]
        );
    }

    #[test]
    fn click_routes_to_the_device_owning_the_region() {
        let (result, events) = record(|| {
            click(
                crate::layout::space::Aimed::fixture((11_000, 50), None),
                Button::Left,
            )
        });
        result.unwrap();
        assert_eq!(events[0], motion("far", 11_000.0, 50.0));
    }

    #[test]
    fn move_sends_layout_coordinate_unchanged_and_origin_literally() {
        let (result, events) =
            record(|| move_absolute(crate::layout::space::Aimed::fixture((6237, 1014), None)));
        result.unwrap();
        assert_eq!(events, vec![motion("wide", 6237.0, 1014.0)]);

        let (result, events) =
            record(|| move_absolute(crate::layout::space::Aimed::fixture((0, 0), None)));
        result.unwrap();
        assert_eq!(events, vec![motion("wide", 0.0, 0.0)]);
    }

    #[test]
    fn drag_across_regions_of_one_device_holds_button_over_unchanged_endpoints() {
        let (result, events) = record(|| {
            drag(
                crate::layout::space::Aimed::fixture((0, 0), None),
                crate::layout::space::Aimed::fixture((6237, 1014), None),
                4,
                0,
                Button::Left,
            )
        });
        result.unwrap();
        assert_eq!(events.first(), Some(&motion("wide", 0.0, 0.0)));
        assert_eq!(events[1], Emitted::Button(LEFT, true));
        assert_eq!(events[events.len() - 2], motion("wide", 6237.0, 1014.0));
        assert_eq!(events.last(), Some(&Emitted::Button(LEFT, false)));
        assert_eq!(events.len(), 2 + 1 + 4 + 1 - 1);
    }

    #[test]
    fn cancelling_a_drag_admits_only_the_held_button_release() {
        let (result, events) = record(|| {
            let action = Action::new(Duration::from_secs(10));
            let dragging = thread::spawn({
                let action = action.clone();
                move || {
                    let _bound = crate::input::action::bind(action);
                    drag(
                        crate::layout::space::Aimed::fixture((0, 0), None),
                        crate::layout::space::Aimed::fixture((100, 100), None),
                        80,
                        4000,
                        Button::Left,
                    )
                }
            });
            local_eis::wait_for_press(LEFT);
            action.abandon();
            dragging.join().unwrap()
        });
        assert!(result.is_err());
        assert_eq!(events.first(), Some(&motion("wide", 0., 0.)));
        assert_eq!(events.get(1), Some(&Emitted::Button(LEFT, true)));
        assert_eq!(events.last(), Some(&Emitted::Button(LEFT, false)));
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Emitted::Button(_, false)))
                .count(),
            1
        );
        assert!(!events.contains(&motion("wide", 100., 100.)));
    }
    #[test]
    fn drag_endpoint_outside_selected_device_fails_before_any_event() {
        let (result, events) = record(|| {
            drag(
                crate::layout::space::Aimed::fixture((100, 100), None),
                crate::layout::space::Aimed::fixture((11_000, 100), None),
                4,
                0,
                Button::Left,
            )
        });
        assert_eq!(
            result.unwrap_err().to_string(),
            "libei: (11000, 100) lies outside every announced pointer region"
        );
        assert_eq!(events, vec![]);
    }

    #[test]
    fn pointer_commands_outside_every_region_fail_before_any_event() {
        let (result, events) = record(|| {
            (
                click(
                    crate::layout::space::Aimed::fixture((8000, 100), None),
                    Button::Left,
                ),
                move_absolute(crate::layout::space::Aimed::fixture((8000, 100), None)),
                drag(
                    crate::layout::space::Aimed::fixture((8000, 100), None),
                    crate::layout::space::Aimed::fixture((100, 100), None),
                    4,
                    0,
                    Button::Left,
                ),
            )
        });
        for r in [result.0, result.1, result.2] {
            assert_eq!(
                r.unwrap_err().to_string(),
                "libei: (8000, 100) lies outside every announced pointer region"
            );
        }
        assert_eq!(events, vec![]);
    }
}

#[cfg(test)]
mod typing_route_tests {
    use super::local_eis::{control, record, Control, Emitted, LocalEis};
    use super::*;

    const RIGHT_ALT: u32 = 100;
    const LEFT_SHIFT: u32 = 42;
    const Q: u32 = 16;
    const Y: u32 = 21;
    const Z: u32 = 44;
    const A: u32 = 30;
    const CAPS_LOCK_MASK: u32 = 1 << 1;
    const SHIFT_MASK: u32 = 1;
    const DE: u32 = 1;
    const WAIT: Duration = REPLY_WAIT;

    fn facts(x11_app_may_have_focus: bool) -> DesktopFacts {
        DesktopFacts {
            x11_app_may_have_focus,
            ..DesktopFacts::default()
        }
    }

    fn send(text: &str, x11_app_may_have_focus: bool) -> anyhow::Result<()> {
        send_text(&tx()?, text, facts(x11_app_may_have_focus), WAIT)
    }

    fn tap(code: u32) -> [Emitted; 2] {
        [Emitted::Key(code, true), Emitted::Key(code, false)]
    }

    fn held(modifier: u32, code: u32) -> [Emitted; 4] {
        [
            Emitted::Key(modifier, true),
            Emitted::Key(code, true),
            Emitted::Key(code, false),
            Emitted::Key(modifier, false),
        ]
    }

    /// Type with `state` on the keyboard, then put the keyboard back.
    fn typed_with(
        state: KeyboardState,
        text: &str,
        x11: bool,
    ) -> (anyhow::Result<()>, Vec<Emitted>) {
        record(|| {
            control(Control::Modifiers(state));
            let result = send(text, x11);
            control(Control::Modifiers(KeyboardState::default()));
            result
        })
    }

    fn typed(text: &str, x11: bool) -> (anyhow::Result<()>, Vec<Emitted>) {
        typed_with(KeyboardState::default(), text, x11)
    }

    #[test]
    fn keys_follow_the_active_layout() {
        // `de` swaps Y and Z. The same text is different keys in each layout.
        let (result, events) = typed("y\nz", true);
        result.unwrap();
        assert_eq!(events, [tap(Y), tap(28), tap(Z)].concat());

        let (result, events) = typed_with(
            KeyboardState {
                group: DE,
                ..KeyboardState::default()
            },
            "y\nz",
            true,
        );
        result.unwrap();
        assert_eq!(events, [tap(Z), tap(28), tap(Y)].concat());
    }

    #[test]
    fn a_modifier_is_pressed_around_its_key_and_released_after_it() {
        let (result, events) = typed("Ya", true);
        result.unwrap();
        assert_eq!(
            events,
            [held(LEFT_SHIFT, Y).to_vec(), tap(A).to_vec()].concat()
        );

        // `@` is AltGr+Q in `de`.
        let (result, events) = typed_with(
            KeyboardState {
                group: DE,
                ..KeyboardState::default()
            },
            "@",
            true,
        );
        result.unwrap();
        assert_eq!(events, held(RIGHT_ALT, Q));
    }

    #[test]
    fn caps_lock_on_gets_the_exact_case() {
        let caps = KeyboardState {
            locked: CAPS_LOCK_MASK,
            ..KeyboardState::default()
        };
        let (result, events) = typed_with(caps, "aA1", true);
        result.unwrap();
        assert_eq!(
            events,
            [
                held(LEFT_SHIFT, A).to_vec(),
                tap(A).to_vec(),
                tap(2).to_vec()
            ]
            .concat()
        );
    }

    #[test]
    fn a_held_modifier_refuses_before_any_key() {
        let (result, events) = typed_with(
            KeyboardState {
                depressed: SHIFT_MASK,
                ..KeyboardState::default()
            },
            "a",
            true,
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            "foreground_unavailable: a modifier key is held or latched, so keys would not type \
             what they say; nothing was typed"
        );
        assert_eq!(events, []);
    }

    #[test]
    fn text_the_layout_lacks_refuses_whole_before_any_key() {
        let (result, events) = typed("a🙂b🙂", true);
        assert_eq!(
            result.unwrap_err().to_string(),
            "foreground_unavailable: the active keyboard layout has no key for \"🙂\". Use \
             set_value on the element, or clipboard_write and then hotkey ctrl+v; nothing was typed"
        );
        assert_eq!(events, []);
    }

    #[test]
    fn a_control_character_refuses_on_both_routes() {
        for x11 in [true, false] {
            let (result, events) = typed("abc\u{8}", x11);
            assert_eq!(
                result.unwrap_err().to_string(),
                "foreground_unavailable: control character U+0008 cannot be typed; nothing was typed"
            );
            assert_eq!(events, []);
        }
    }

    #[test]
    fn a_line_goes_through_ei_text_unless_an_x11_app_may_have_focus() {
        let (result, events) = typed("añ🙂", false);
        result.unwrap();
        assert_eq!(events, [Emitted::Text("añ🙂".into())]);

        let (result, events) = typed("añ🙂", true);
        assert_eq!(
            result.unwrap_err().to_string(),
            "foreground_unavailable: the active keyboard layout has no key for \"ñ🙂\". Use \
             set_value on the element, or clipboard_write and then hotkey ctrl+v; nothing was typed"
        );
        assert_eq!(events, []);
    }

    #[test]
    fn text_bound_to_a_window_goes_as_keys_never_through_ei_text() {
        let bound = DesktopFacts {
            window_bound: true,
            ..DesktopFacts::default()
        };
        let send_bound = |text: &str| send_text(&tx()?, text, bound, WAIT);
        let (results, events) = record(|| (send_bound("ab"), send_bound("añ")));
        results.0.unwrap();
        assert_eq!(
            results.1.unwrap_err().to_string(),
            "foreground_unavailable: the active keyboard layout has no key for \"ñ\". Use \
             set_value on the element, or clipboard_write and then hotkey ctrl+v; nothing was typed"
        );
        const B: u32 = 48;
        assert_eq!(events, [tap(A), tap(B)].concat());
    }

    #[test]
    fn line_breaks_go_as_keys_when_the_layout_can_type_it_all() {
        let (result, events) = typed("a\r\nb\n", false);
        result.unwrap();
        assert_eq!(
            events,
            [tap(A), tap(28), tap(48), tap(28)].concat(),
            "a CRLF is one Return, and no part went through ei_text"
        );
    }

    #[test]
    fn text_with_line_breaks_the_keys_cant_type_goes_in_parts_with_return_between() {
        let (result, events) = typed("🙂\n\nb\r\nc", false);
        result.unwrap();
        assert_eq!(
            events,
            [
                vec![Emitted::Text("🙂".into())],
                tap(28).to_vec(),
                tap(28).to_vec(),
                vec![Emitted::Text("b".into())],
                tap(28).to_vec(),
                vec![Emitted::Text("c".into())],
            ]
            .concat()
        );
    }

    #[test]
    fn without_ei_text_a_line_goes_as_keys_and_the_rest_is_refused() {
        let (results, events) = record(|| {
            control(Control::TextDevice { resumed: false });
            // A paused device counts once the worker's device quiet period ends.
            wait_keyboard_ready().unwrap();
            let results = (send("ab", false), send("🙂", false));
            control(Control::TextDevice { resumed: true });
            wait_keyboard_ready().unwrap();
            results
        });
        results.0.unwrap();
        assert_eq!(
            results.1.unwrap_err().to_string(),
            "foreground_unavailable: the active keyboard layout has no key for \"🙂\". Use \
             set_value on the element, or clipboard_write and then hotkey ctrl+v; nothing was typed"
        );
        assert_eq!(events, [tap(A), tap(48)].concat());
    }

    #[test]
    fn a_held_modifier_refuses_a_line_break_on_the_ei_text_route() {
        let (result, events) = typed_with(
            KeyboardState {
                depressed: SHIFT_MASK,
                ..KeyboardState::default()
            },
            "🙂\nb",
            false,
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            format!("foreground_unavailable: {MODIFIER_HELD}; nothing was typed")
        );
        assert_eq!(events, []);
    }

    #[test]
    fn with_only_ei_text_a_line_goes_out_and_x11_or_line_breaks_are_refused() {
        let (results, events) = record(|| {
            control(Control::KeyboardDevice { resumed: false });
            wait_until_ready("ei_text").unwrap();
            let results = (send("ab", false), send("ab", true), send("a\nb", false));
            control(Control::KeyboardDevice { resumed: true });
            wait_keyboard_ready().unwrap();
            results
        });
        results.0.unwrap();
        assert_eq!(
            results.1.unwrap_err().to_string(),
            "foreground_unavailable: the compositor offers no keyboard, and an X11 app may have \
             focus and lose text it gets another way; nothing was typed"
        );
        assert_eq!(
            results.2.unwrap_err().to_string(),
            "foreground_unavailable: the compositor offers no keyboard to press Return for a \
             line break; nothing was typed"
        );
        assert_eq!(events, [Emitted::Text("ab".into())]);
    }

    #[test]
    fn a_long_text_arrives_whole_and_in_order() {
        let text = "ab".repeat(KEYS_PER_STEP * 3);
        let (result, events) = typed(&text, true);
        result.unwrap();
        let expected: Vec<_> = text
            .chars()
            .flat_map(|c| tap(if c == 'a' { A } else { 48 }))
            .collect();
        assert_eq!(events, expected);
    }

    #[test]
    fn the_worker_serves_eis_while_a_text_goes_out_and_stops_when_devices_pause() {
        let (result, events) = record(|| {
            control(Control::PauseOnText);
            let result = send("🙂\n🙂\n🙂\n🙂", false);
            resume_every_device();
            result
        });
        assert_eq!(
            result.unwrap_err().to_string(),
            "type_text stopped after 1 of 7 characters: the EIS keyboard device went away"
        );
        assert_eq!(events, [Emitted::Text("🙂".into())]);
    }

    /// Put the devices `PauseOnText` paused back, so later tests have them.
    fn resume_every_device() {
        control(Control::ResumeAll);
        wait_keyboard_ready().unwrap();
    }

    #[test]
    fn a_text_stops_when_its_tool_call_is_over() {
        let (result, events) = record(|| {
            let action = Action::new(Duration::from_secs(60));
            let _bound = crate::input::action::bind(action.clone());
            let typing = thread::spawn({
                let action = action.clone();
                move || {
                    let _bound = crate::input::action::bind(action);
                    send("🙂\n🙂\n🙂\n🙂\n🙂\n🙂", false)
                }
            });
            thread::sleep(PART_SETTLE);
            action.abandon();
            typing.join().unwrap()
        });
        // How far it got depends on timing; the rest of the message doesn't.
        let error: String = result
            .unwrap_err()
            .to_string()
            .chars()
            .filter(|c| !c.is_ascii_digit())
            .collect();
        let over = "foreground_timeout: the call ran out of time, so no further input was sent";
        assert!(
            [
                format!("type_text stopped after  of  characters: {over}"),
                format!(
                    "type_text stopped after  of  characters, and the next  may have gone out: \
                     {over}"
                ),
            ]
            .contains(&error),
            "{error}"
        );
        assert!(
            events.len() < [1, 2, 1, 2, 1, 2, 1, 2, 1, 2, 1].iter().sum::<usize>(),
            "{events:?}"
        );
    }

    #[test]
    fn a_one_line_call_returns_with_no_settle_after_it() {
        let fastest = (0..5)
            .map(|_| {
                let (result, took) = record(|| {
                    let start = Instant::now();
                    let result = send("ab", false);
                    (result, start.elapsed())
                })
                .0;
                result.unwrap();
                took
            })
            .min();
        assert!(fastest < Some(PART_SETTLE), "{fastest:?}");
    }

    #[test]
    fn a_stuck_eis_stops_the_text_and_says_how_far_it_got() {
        // A stuck EIS stops the text at its next step: nothing more is sent.
        let (result, _) = record(|| {
            control(Control::Wedge(true));
            let result = send("🙂\n🙂", false);
            control(Control::Wedge(false));
            result
        });
        assert_eq!(
            result.unwrap_err().to_string(),
            "type_text stopped after 0 of 3 characters, and the next 1 may have gone out: EIS did \
             not acknowledge input within 5s; delivery is unknown"
        );
    }

    #[test]
    fn paused_device_cannot_send_a_queued_key_after_its_deadline() {
        let (result, events) = record(|| {
            control(Control::KeyboardDevice { resumed: false });
            let (reply, result) = bounded(1);
            let ticket = Ticket::new(Duration::from_millis(90), REPLY_WAIT);
            ticket
                .enqueue(&tx().unwrap(), Cmd::PressKey { keycode: 30, reply })
                .unwrap();
            let outcome = ticket.wait(result);
            resume_every_device();
            outcome
        });
        assert!(result.is_err());
        assert!(events.is_empty(), "{events:?}");
    }

    #[test]
    fn a_text_its_caller_gave_up_on_is_not_typed() {
        let (reply, reply_rx) = bounded(1);
        let ticket = Arc::new(TextTicket::default());
        assert!(ticket.abandon(), "it never started");
        let (result, events) = record(|| {
            Ticket::new(REPLY_WAIT, REPLY_WAIT)
                .enqueue(
                    &tx().unwrap(),
                    Cmd::TypeText {
                        text: "a".into(),
                        desktop: facts(true),
                        ticket,
                        reply,
                    },
                )
                .unwrap();
            reply_rx.recv().unwrap()
        });
        assert_eq!(
            result.unwrap_err().to_string(),
            refused(NOT_READY).to_string()
        );
        assert_eq!(events, []);
    }

    #[test]
    fn a_text_its_caller_gave_up_on_stops_at_its_next_step() {
        let (result, events) = record(|| {
            control(Control::Wedge(true));
            let result = send_text(
                &tx().unwrap(),
                "🙂\n🙂",
                facts(false),
                Duration::from_millis(100),
            );
            control(Control::Wedge(false));
            // The worker takes a new text only once it is done with the old one.
            send("x", false).unwrap();
            result
        });
        assert_eq!(
            result.unwrap_err().to_string(),
            "type_text stopped: the libei worker stopped moving, so part of the text may have \
             gone out and no more of it will. Read the field before retrying"
        );
        assert_eq!(
            events,
            [Emitted::Text("🙂".into()), Emitted::Text("x".into())]
        );
    }

    #[test]
    fn a_caller_waits_as_long_as_the_text_moves_and_no_longer() {
        const STEP: Duration = Duration::from_millis(40);
        // Moving: three waits' worth of text comes back with its result.
        let (reply, rx) = bounded(1);
        let ticket = Arc::new(TextTicket::default());
        assert!(ticket.begin());
        let worker = thread::spawn({
            let ticket = ticket.clone();
            move || {
                for _ in 0..3 {
                    thread::sleep(STEP / 2);
                    ticket.advance();
                    thread::sleep(STEP / 2);
                }
                reply.send(Ok(())).unwrap();
            }
        });
        wait_for_text(&rx, &ticket, STEP * 2).unwrap();
        worker.join().unwrap();

        // Stuck after starting: the caller stops it, and says it may be partial.
        let (_reply, rx) = bounded(1);
        let ticket = TextTicket::default();
        assert!(ticket.begin());
        assert_eq!(
            wait_for_text(&rx, &ticket, STEP).unwrap_err().to_string(),
            "type_text stopped: the libei worker stopped moving, so part of the text may have \
             gone out and no more of it will. Read the field before retrying"
        );
        assert!(ticket.is_abandoned());

        // Never started: the caller stops it, and nothing was typed.
        let (_reply, rx) = bounded(1);
        let ticket = TextTicket::default();
        assert_eq!(
            wait_for_text(&rx, &ticket, STEP).unwrap_err().to_string(),
            format!("foreground_unavailable: {NOT_READY}; nothing was typed")
        );
        assert!(!ticket.begin(), "the worker must not start it now");
    }

    /// The keys a compositor that reports nothing gets for `text`.
    fn on_silent_compositor(
        local: &LocalEis,
        text: &str,
        desktop: DesktopFacts,
    ) -> (anyhow::Result<()>, Vec<Emitted>) {
        let result = send_text(&local.tx, text, desktop, WAIT);
        let events = std::mem::take(&mut *local.log.lock().unwrap());
        (result, events)
    }

    #[test]
    fn a_compositor_that_reports_nothing_is_asked_directly() {
        const SHIFT: u32 = 42;
        let local = LocalEis::start(None);
        let de = DesktopFacts {
            x11_app_may_have_focus: true,
            active_layout: Some(DE),
            lock_keys: Some(LockKeys::default()),
            window_bound: false,
        };

        // The first text taps Shift, once, to see if the compositor reports it.
        let (result, events) = on_silent_compositor(&local, "y", de);
        result.unwrap();
        assert_eq!(events, [tap(SHIFT), tap(Z)].concat());
        let (result, events) = on_silent_compositor(&local, "y", de);
        result.unwrap();
        assert_eq!(events, tap(Z));

        let caps = DesktopFacts {
            lock_keys: Some(LockKeys {
                caps: true,
                ..LockKeys::default()
            }),
            ..de
        };
        let (result, events) = on_silent_compositor(&local, "z", caps);
        result.unwrap();
        assert_eq!(events, held(SHIFT, Y));

        let (result, events) = on_silent_compositor(&local, "y", facts(true));
        assert_eq!(
            result.unwrap_err().to_string(),
            "foreground_unavailable: the keymap has 2 layouts and the compositor doesn't say \
             which is active; nothing was typed"
        );
        assert_eq!(events, []);
    }

    #[test]
    fn with_the_key_states_unknown_or_a_modifier_held_no_key_goes_out() {
        const SHIFT: u32 = 42;
        let local = LocalEis::start(None);
        let unknown = DesktopFacts {
            x11_app_may_have_focus: true,
            active_layout: Some(0),
            lock_keys: None,
            window_bound: false,
        };

        // A held Shift would turn digits into symbols too, so nothing goes out.
        for (text, probe) in [("a", tap(SHIFT).to_vec()), ("1 2\n", vec![])] {
            let (result, events) = on_silent_compositor(&local, text, unknown);
            assert_eq!(
                result.unwrap_err().to_string(),
                "foreground_unavailable: the compositor doesn't say which lock and modifier keys \
                 are on, so keys could type something else; on KDE Plasma 6.3 to 6.5, \
                 `cua-driver kwin-capture on` lets the driver read them; nothing was typed"
            );
            assert_eq!(events, probe);
        }

        let held = DesktopFacts {
            lock_keys: Some(LockKeys {
                modifier_held: true,
                ..LockKeys::default()
            }),
            ..unknown
        };
        let (result, events) = on_silent_compositor(&local, "1", held);
        assert_eq!(
            result.unwrap_err().to_string(),
            format!("foreground_unavailable: {MODIFIER_HELD}; nothing was typed")
        );
        assert_eq!(events, []);
    }

    #[test]
    fn a_compositor_that_reports_only_changes_reports_after_the_shift_tap() {
        const SHIFT: u32 = 42;
        let local = LocalEis::start(Some(KeyboardState {
            group: DE,
            ..KeyboardState::default()
        }));
        let (result, events) = on_silent_compositor(&local, "y", facts(true));
        result.unwrap();
        assert_eq!(events, [tap(SHIFT), tap(Z)].concat());
    }

    #[test]
    fn parts_budget_grows_with_line_breaks_only() {
        assert_eq!(text_pacing("one line"), PART_SETTLE * 2);
        assert_eq!(text_pacing("a\nb"), PART_SETTLE * 2 * 3);
    }
}

#[cfg(test)]
mod key_plan_tests {
    use super::*;

    // What real layouts do, with their real actions: a key type whose levels
    // aren't Shift and AltGr, modifier keys that only work in one order, a key
    // only on a media code, and a character on two keys.
    const KEYMAP: &str = r#"xkb_keymap {
      xkb_keycodes { minimum = 8; maximum = 500;
        <AC01> = 38; <AE01> = 10; <AE02> = 11; <AE03> = 12; <AD05> = 28;
        <LFSH> = 50; <LALT> = 64; <RALT> = 108; <CAPS> = 66;
        <KP1> = 87; <KPDV> = 106; <I443> = 443; };
      xkb_types {
        virtual_modifiers NumLock;
        type "ONE_LEVEL" { modifiers = none; level_name[Level1] = "1"; };
        type "TWO_LEVEL" { modifiers = Shift; map[Shift] = Level2;
          level_name[Level1] = "1"; level_name[Level2] = "2"; };
        type "ALPHABETIC" { modifiers = Shift+Lock; map[Shift] = Level2; map[Lock] = Level2;
          level_name[Level1] = "1"; level_name[Level2] = "2"; };
        type "FOUR_LEVEL" { modifiers = Shift+Mod5;
          map[Shift] = Level2; map[Mod5] = Level3; map[Shift+Mod5] = Level4;
          level_name[Level1] = "1"; level_name[Level2] = "2"; level_name[Level3] = "3"; level_name[Level4] = "4"; };
        type "KEYPAD" { modifiers = Shift+NumLock; map[None] = Level1; map[Shift] = Level2;
          map[NumLock] = Level2; level_name[Level1] = "1"; level_name[Level2] = "2"; };
        type "ALT_LEVEL" { modifiers = Mod1; map[Mod1] = Level2;
          level_name[Level1] = "1"; level_name[Level2] = "2"; };
        type "SHIFTED_ALTGR" { modifiers = Shift; map[Shift] = Level2;
          level_name[Level1] = "1"; level_name[Level2] = "2"; };
      };
      xkb_compatibility { };
      xkb_symbols {
        key <AC01> { type = "ALPHABETIC", [ a, A ] };
        key <AE01> { type = "FOUR_LEVEL", [ 1, exclam, onesuperior, exclamdown ] };
        key <AE02> { type = "FOUR_LEVEL", [ 2, at, twosuperior, b ] };
        key <AE03> { type = "ONE_LEVEL", [ b ] };
        key <AD05> { type = "TWO_LEVEL", [ t, T ] };
        key <LFSH> { type = "ONE_LEVEL", symbols[Group1] = [ Shift_L ], actions[Group1] = [ SetMods(modifiers = Shift) ] };
        key <LALT> { type = "ONE_LEVEL", symbols[Group1] = [ Alt_L ], actions[Group1] = [ SetMods(modifiers = Mod1) ] };
        key <RALT> { type = "SHIFTED_ALTGR", symbols[Group1] = [ ISO_Level3_Shift, Multi_key ], actions[Group1] = [ SetMods(modifiers = Mod5), NoAction() ] };
        key <CAPS> { type = "ONE_LEVEL", symbols[Group1] = [ Caps_Lock ], actions[Group1] = [ LockMods(modifiers = Lock) ] };
        key <KP1> { type = "KEYPAD", [ KP_End, 1 ] };
        key <KPDV> { type = "ALT_LEVEL", [ KP_Divide, division ] };
        key <I443> { type = "ONE_LEVEL", [ EuroSign ] };
        modifier_map Shift { <LFSH> };
        modifier_map Mod1 { <LALT> };
        modifier_map Mod5 { <RALT> };
        modifier_map Lock { <CAPS> };
      };
    };"#;

    fn keymap() -> xkb::Keymap {
        xkb::Keymap::new_from_string(
            &xkb::Context::new(
                xkb::CONTEXT_NO_DEFAULT_INCLUDES | xkb::CONTEXT_NO_ENVIRONMENT_NAMES,
            ),
            KEYMAP.to_string(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .expect("test keymap compiles")
    }

    fn plan(text: &str) -> anyhow::Result<Vec<TypedKey>> {
        plan_keys(xkb1().unwrap(), text, &keymap(), KeyboardState::default())
    }

    fn key(code: u32, modifiers: &[u32]) -> TypedKey {
        TypedKey {
            code,
            modifiers: modifiers.to_vec(),
        }
    }

    const LEFT_SHIFT: u32 = 42;
    const RIGHT_ALT: u32 = 100;

    #[test]
    fn levels_are_read_from_the_keymap_not_guessed() {
        assert_eq!(plan("A").unwrap(), [key(30, &[LEFT_SHIFT])]);
        assert_eq!(plan("T").unwrap(), [key(20, &[LEFT_SHIFT])]);
        assert_eq!(plan("¹").unwrap(), [key(2, &[RIGHT_ALT])]);
    }

    #[test]
    fn modifier_keys_go_in_the_order_that_types_the_character() {
        // Shift held first turns this AltGr key into Multi_key, so level 4 only
        // comes out with AltGr pressed first.
        assert_eq!(plan("¡").unwrap(), [key(2, &[RIGHT_ALT, LEFT_SHIFT])]);
    }

    #[test]
    fn fewest_modifiers_win_among_keys_of_the_same_rank() {
        // `b` is level 4 of one main key and level 1 of another.
        assert_eq!(plan("b").unwrap(), [key(4, &[])]);
    }

    #[test]
    fn a_character_only_on_a_keypad_level_is_not_its_keypad_symbol() {
        // Shift+KP1 gives KP_End here, as in `th`. This layout's real `1` is on
        // the main row, so the keypad key isn't used for it.
        assert_eq!(plan("1").unwrap(), [key(2, &[])]);
    }

    #[test]
    fn chords_hold_only_keys_that_just_set_a_typing_modifier() {
        // Left out: Alt, which apps read as a command, and Caps Lock, which sticks.
        assert_eq!(
            modifier_chords(&keymap(), 0),
            [
                vec![],
                vec![LEFT_SHIFT],
                vec![RIGHT_ALT],
                vec![LEFT_SHIFT, RIGHT_ALT]
            ]
        );
    }

    #[test]
    fn a_key_is_never_offered_behind_a_command_modifier() {
        let find = |c: char| {
            let xkb = xkb1().unwrap();
            find_key(xkb, &keymap(), 0, text_sym(xkb, c).unwrap(), |_, mask| {
                Some((mask.count_ones(), mask))
            })
        };
        assert_eq!(find('÷'), None);
        assert_eq!(find('a'), Some((30, 0)));
    }

    #[test]
    fn a_character_only_behind_a_command_modifier_is_refused() {
        assert_eq!(
            plan("÷").unwrap_err().to_string(),
            "foreground_unavailable: the active keyboard layout has no key for \"÷\". Use \
             set_value on the element, or clipboard_write and then hotkey ctrl+v; nothing was typed"
        );
    }

    #[test]
    fn a_character_only_on_a_key_apps_drop_is_refused() {
        assert_eq!(
            plan("€").unwrap_err().to_string(),
            "foreground_unavailable: the active keyboard layout has no key for \"€\". Use \
             set_value on the element, or clipboard_write and then hotkey ctrl+v; nothing was typed"
        );
    }

    #[test]
    fn a_layout_the_keymap_lacks_refuses() {
        let keyboard = KeyboardState {
            group: 3,
            ..KeyboardState::default()
        };
        assert_eq!(
            plan_keys(xkb1().unwrap(), "a", &keymap(), keyboard)
                .unwrap_err()
                .to_string(),
            "foreground_unavailable: the active keyboard layout has no key for \"a\". Use set_value \
             on the element, or clipboard_write and then hotkey ctrl+v; nothing was typed"
        );
    }
}
