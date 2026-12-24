// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Linux agent-cursor overlay — X11 RGBA override-redirect window.
//!
//! Architecture:
//! - Creates an override-redirect (non-reparented) X11 window with 32-bit ARGB visual
//!   from XComposite.  The window covers the full display area.
//! - A background thread renders cursor-local tiles at ~60 Hz while animation
//!   is active and uploads them with XPutImage + XShape clipping.
//! - XShape clips both input and visible pixels. On bare X11 the server never
//!   blends our alpha, so the tile is software-composited over a save-under
//!   copy of the real desktop backdrop and uploaded opaque; the visible shape
//!   stays the alpha≠0 runs, exactly as under a compositor. When the backdrop
//!   cannot be read the frame is deferred, and if that persists the shape falls
//!   back to quantizing the alpha mask for the session, which keeps the cursor
//!   visible at the cost of the translucent bloom.
//! - Software compositing reads the root under each tile. Our own painted
//!   pixels would come back with it, so every painted rect is recorded with
//!   both the desktop that was under it and the pixels we put on top; a later
//!   read of that rect is only treated as desktop once it stops matching what
//!   we uploaded. Whenever that record cannot be trusted — a RandR change, a
//!   compositing manager arriving or leaving — the overlay blanks itself for a
//!   short grace so the windows underneath repaint before it reads again.
//! - The window's visual follows the compositor: ARGB with one, the root
//!   visual without. A compositing manager arriving or leaving replaces the
//!   window, since under one the save-under reads above would see only our
//!   own redirected pixels.
//! - Known cost of compositing without a compositor: the alpha≠0 footprint is
//!   opaque on screen, so whatever ends up under a *resting* cursor cannot be
//!   observed (the server clips those pixels away from their owner) and stays
//!   as it was at the last paint until the cursor moves or fades. The cutoff
//!   path had the same limitation over the smaller alpha≥128 silhouette.
//! - Z-ordering: `XRaiseWindow` every 80ms to stay above normal windows.
//! - Wayland: when WAYLAND_DISPLAY is set but DISPLAY is also available (XWayland),
//!   the X11 path is used.  Pure Wayland support is a TODO.
//!
//! ## Cross-platform note (2026-05 dedup audit)
//!
//! Animation state + render pipeline live in `cursor_overlay::render_state`
//! (`RenderStateCore`, `tick_motion`, `apply_command_base`, `render_frame`).
//! What stays here is the X11 window plumbing: connection setup,
//! override-redirect visual, ShapeInput passthrough, and the XPutImage paint.

use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::time::Instant;

#[cfg(all(test, target_os = "linux"))]
use cursor_overlay::CursorAction;
#[cfg(target_os = "linux")]
const X11_EVENT_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How often the `_NET_WM_CM_S{n}` owner is re-sampled. A compositing manager
/// starting or stopping emits no event we subscribe to, and it decides whether
/// the server blends our alpha, so the sample cannot be startup-only.
#[cfg(target_os = "linux")]
const X11_COMPOSITOR_POLL_INTERVAL: Duration = Duration::from_secs(1);

use crate::desktop::Desktop;
use crate::routes::{LinuxOverlay as _, Outcome, OverlayRoute};
use cua_driver_core::agent_cursor::{
    overlay_unavailable_from_try_send, OverlayHostState, OverlayHostTracker,
    OverlayUnavailableReason, DEFAULT_OVERLAY_STARTUP_TIMEOUT,
};
#[cfg(target_os = "linux")]
use cursor_overlay::ZOrderEnforcer;
use cursor_overlay::{
    CursorConfig, CursorKey, KeyedOverlayCommand, MsgOutcome, OverlayCommand, OverlayMsg,
    RenderEntry, RenderStateCore, ScreenFrame,
};

// ── Global channel ────────────────────────────────────────────────────────

static CMD_TX: OnceLock<std::sync::mpsc::SyncSender<OverlayMsg>> = OnceLock::new();
static CMD_RX_CELL: Mutex<Option<std::sync::mpsc::Receiver<OverlayMsg>>> = Mutex::new(None);
static RENDER: Mutex<Option<RenderMap>> = Mutex::new(None);
static OVERLAY_HOST: OverlayHostTracker = OverlayHostTracker::new();
/// Wakes the X11 owner thread while it is parked in `poll(2)` on its X
/// socket: `std::sync::mpsc` has no descriptor, so every message queued on
/// [`CMD_TX`] also bumps this eventfd. Without it (eventfd unavailable) the
/// owner keeps its bounded maintenance waits.
#[cfg(target_os = "linux")]
static X11_WAKE_FD: OnceLock<std::os::fd::OwnedFd> = OnceLock::new();
static ARRIVAL_TX: Mutex<Option<HashMap<CursorKey, tokio::sync::oneshot::Sender<()>>>> =
    Mutex::new(None);
#[cfg(all(test, target_os = "linux"))]
static X11_RANDR_REPAIR_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
fn arrival_register(key: CursorKey, tx: tokio::sync::oneshot::Sender<()>) {
    let mut guard = ARRIVAL_TX.lock().unwrap();
    let map = guard.get_or_insert_with(HashMap::new);
    if let Some(old_tx) = map.insert(key, tx) {
        let _ = old_tx.send(());
    }
}

/// Arrival hook for the native Wayland renderer (`wayland::overlay`), which
/// fires once the frame at the glide target is committed.
pub(crate) fn arrival_fire(key: &CursorKey) {
    if let Ok(mut guard) = ARRIVAL_TX.lock() {
        if let Some(map) = guard.as_mut() {
            if let Some(tx) = map.remove(key) {
                let _ = tx.send(());
            }
        }
    }
}

fn arrival_cancel(key: &CursorKey) {
    if let Ok(mut guard) = ARRIVAL_TX.lock() {
        if let Some(map) = guard.as_mut() {
            map.remove(key);
        }
    }
}

/// Unblock every waiting pointer action; the renderer that would have fired
/// their arrivals is gone.
pub(crate) fn release_all_arrivals() {
    if let Ok(mut guard) = ARRIVAL_TX.lock() {
        clear_arrivals(&mut guard);
    }
}

fn clear_arrivals(arrivals: &mut Option<HashMap<CursorKey, tokio::sync::oneshot::Sender<()>>>) {
    if let Some(map) = arrivals.as_mut() {
        map.clear();
    }
}

fn try_send_x11_message(
    sender: Option<&std::sync::mpsc::SyncSender<OverlayMsg>>,
    msg: OverlayMsg,
) -> bool {
    let sent = sender.is_some_and(|tx| tx.try_send(msg).is_ok());
    if sent {
        notify_x11_owner();
    }
    sent
}

/// Create the owner's wake eventfd (once; best effort).
#[cfg(target_os = "linux")]
fn init_x11_wake_fd() {
    use std::os::fd::FromRawFd;
    if X11_WAKE_FD.get().is_some() {
        return;
    }
    // SAFETY: plain syscall; a non-negative result is a fresh descriptor we own.
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if fd < 0 {
        tracing::debug!(
            "X11 overlay: eventfd unavailable; idle owner keeps bounded waits: {}",
            std::io::Error::last_os_error()
        );
        return;
    }
    // SAFETY: `fd` was just returned by eventfd(2) and is owned by nobody else.
    let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    let _ = X11_WAKE_FD.set(owned);
}

/// Wake a parked X11 owner after queueing a message for it.
fn notify_x11_owner() {
    #[cfg(target_os = "linux")]
    if let Some(fd) = X11_WAKE_FD.get() {
        signal_eventfd(std::os::fd::AsRawFd::as_raw_fd(fd));
    }
}

#[cfg(target_os = "linux")]
fn signal_eventfd(fd: std::os::fd::RawFd) {
    let one: u64 = 1;
    // SAFETY: writes 8 bytes from a live u64 to an eventfd. EAGAIN only means
    // the counter is saturated, which still leaves it readable.
    let _ = unsafe { libc::write(fd, (&one as *const u64).cast(), 8) };
}

#[cfg(target_os = "linux")]
fn drain_eventfd(fd: std::os::fd::RawFd) {
    let mut count: u64 = 0;
    // SAFETY: reads at most 8 bytes into a live u64; the fd is non-blocking.
    let _ = unsafe { libc::read(fd, (&mut count as *mut u64).cast(), 8) };
}

fn should_start_x11_overlay(wayland_display_present: bool) -> bool {
    !wayland_display_present
}

/// Set while the X11 owner thread is running its render loop; only then can a
/// desktop capture ask it to hide a visible overlay.
static X11_OVERLAY_LIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The XID of the X11 agent-cursor overlay window, 0 before it exists. The
/// focus guard skips it: it is override-redirect but grabs nothing.
static X11_OVERLAY_WINDOW: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Whether `window` is this process's X11 agent-cursor overlay.
pub(crate) fn is_x11_overlay_window(window: u32) -> bool {
    window != 0 && X11_OVERLAY_WINDOW.load(std::sync::atomic::Ordering::Acquire) == window
}

/// Whether an X11 overlay window exists that a desktop capture must hide.
pub(crate) fn x11_overlay_live() -> bool {
    X11_OVERLAY_LIVE.load(std::sync::atomic::Ordering::Acquire)
}

/// Wake the X11 owner thread so it services a capture hold now instead of on
/// its next maintenance tick.
pub(crate) fn wake_x11_overlay() {
    let _ = try_send_x11_message(CMD_TX.get(), OverlayMsg::Wake);
}

/// The explicit limitation for Driver desktop captures on a Wayland session
/// whose agent cursor is drawn by the compositor (layer-shell surface or
/// GNOME Shell helper). `None` when no Wayland overlay is active.
pub(crate) fn wayland_capture_limitation() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        if !crate::wayland::is_wayland() {
            return None;
        }
        let backend = match WAYLAND_OVERLAY_BACKEND.get() {
            Some(WaylandOverlayBackend::LayerShell) => "layer-shell surface",
            Some(WaylandOverlayBackend::SemanticShellHelper)
            | Some(WaylandOverlayBackend::LegacyShellHelper) => "GNOME Shell helper",
            Some(WaylandOverlayBackend::None) | None => return None,
        };
        Some(format!(
            "on Wayland the agent cursor is drawn by the compositor ({backend}) into the same \
             output the desktop capture reads, and the Driver cannot leave it out"
        ))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WaylandOverlayBackend {
    SemanticShellHelper,
    LayerShell,
    LegacyShellHelper,
    None,
}

#[cfg(target_os = "linux")]
static WAYLAND_OVERLAY_BACKEND: OnceLock<WaylandOverlayBackend> = OnceLock::new();

fn select_wayland_overlay_backend(
    semantic_shell_helper: bool,
    layer_shell_available: bool,
    legacy_shell_helper: bool,
) -> WaylandOverlayBackend {
    if semantic_shell_helper {
        WaylandOverlayBackend::SemanticShellHelper
    } else if layer_shell_available {
        WaylandOverlayBackend::LayerShell
    } else if legacy_shell_helper {
        WaylandOverlayBackend::LegacyShellHelper
    } else {
        WaylandOverlayBackend::None
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn wayland_overlay_backend() -> WaylandOverlayBackend {
    *WAYLAND_OVERLAY_BACKEND.get_or_init(|| {
        select_wayland_overlay_backend(
            crate::wayland::shell_helper::semantic_cursor_available(),
            crate::wayland::overlay::available(),
            crate::wayland::shell_helper::available(),
        )
    })
}

#[cfg(target_os = "linux")]
struct X11OverlayThreadCleanup {
    receiver: Option<std::sync::mpsc::Receiver<OverlayMsg>>,
    disable_render_state: bool,
}

#[cfg(target_os = "linux")]
impl X11OverlayThreadCleanup {
    fn receiver(&self) -> &std::sync::mpsc::Receiver<OverlayMsg> {
        self.receiver
            .as_ref()
            .expect("X11 overlay receiver is available before teardown")
    }

    fn disconnect_receiver(&mut self) {
        drop(self.receiver.take());
    }

    fn finish_cleanup(&self) {
        if self.disable_render_state {
            if let Ok(mut guard) = RENDER.lock() {
                disable_render_map(&mut guard);
            }
            OVERLAY_HOST.mark_unavailable(OverlayUnavailableReason::RendererStopped);
        }
        release_all_arrivals();
    }

    /// Run a hook in the only teardown interval where registration can race:
    /// after channel disconnection but before renderer/waiter cleanup.
    fn teardown_with_after_disconnect(&mut self, after_disconnect: impl FnOnce()) {
        self.disconnect_receiver();
        after_disconnect();
        self.finish_cleanup();
    }
}

#[cfg(target_os = "linux")]
impl Drop for X11OverlayThreadCleanup {
    fn drop(&mut self) {
        // The XID is free for another client once this connection closes.
        X11_OVERLAY_WINDOW.store(0, std::sync::atomic::Ordering::Release);
        // Disconnect first so an animator racing teardown cannot enqueue after
        // the waiter sweep. Registrations before release are swept below;
        // registrations after release observe a disconnected channel and cancel
        // themselves. On X11, also make future calls observe the renderer as
        // unavailable. A Wayland session may still use its native forwarding
        // path even when the optional XWayland owner thread cannot start.
        self.teardown_with_after_disconnect(|| {});
    }
}

#[cfg(target_os = "linux")]
fn disable_render_map(render: &mut Option<RenderMap>) {
    *render = None;
}

/// X11 root geometry kept beside the shared keyed render map
/// ([`cursor_overlay::RenderMap`], which owns the per-session lifecycle and the
/// frame-tick predicate).
struct X11Screen {
    scr_w: u32,
    scr_h: u32,
}

type RenderMap = cursor_overlay::RenderMap<RenderState, X11Screen>;

/// Drain one message into the shared map, releasing a removed session's
/// arrival waiter. Returns the commanded key (also the map's `last_active`).
fn apply_msg(map: &mut RenderMap, msg: OverlayMsg) -> Option<CursorKey> {
    let outcome = map.apply_msg(msg);
    if let MsgOutcome::Removed { key, .. } = &outcome {
        arrival_cancel(key);
    }
    outcome.applied_key().cloned()
}

pub fn init(cfg: CursorConfig) {
    static INITIALIZED: OnceLock<()> = OnceLock::new();
    INITIALIZED.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel(4096);
        #[cfg(target_os = "linux")]
        init_x11_wake_fd();
        CMD_TX
            .set(tx)
            .expect("cursor overlay sender is initialized exactly once");
        *CMD_RX_CELL.lock().unwrap() = Some(rx);
        *ARRIVAL_TX.lock().unwrap() = Some(HashMap::new());
        *RENDER.lock().unwrap() = Some(RenderMap::new(
            cfg,
            X11Screen {
                scr_w: 1920,
                scr_h: 1080,
            },
        ));
    });
    cua_driver_core::cursor_events::install_cursor_event_sink(std::sync::Arc::new(
        |event: cua_driver_core::cursor_events::CursorEvent| {
            use cua_driver_core::cursor_events::{CursorEvent, CursorEventPhase};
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
            send_command_for(session, cmd);
        },
    ));
}

pub fn send_command(cmd: OverlayCommand) {
    send_command_for("default".to_owned(), cmd);
}

/// Whether commands for `key` reach a renderer: not the empty no-cursor key,
/// and not a human-origin session, whose client draws the human's own cursor
/// (see `cua_driver_core::agent_cursor`).
pub(crate) fn draws_cursor(key: &str) -> bool {
    !key.is_empty() && !cua_driver_core::agent_cursor::overlay_suppressed(key)
}

pub fn send_command_for(key: CursorKey, cmd: OverlayCommand) {
    let _ = try_send_command_for(key, cmd);
}

/// Classify the globals advertised by a Wayland compositor for the native
/// `zwlr_layer_shell_v1` overlay without creating any surface.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn classify_layer_shell_globals<'a>(
    interfaces: impl IntoIterator<Item = &'a str>,
) -> Result<(), OverlayUnavailableReason> {
    let mut has_compositor = false;
    let mut has_shm = false;
    let mut has_layer_shell = false;
    let mut has_output = false;
    for interface in interfaces {
        match interface {
            "wl_compositor" => has_compositor = true,
            "wl_shm" => has_shm = true,
            "zwlr_layer_shell_v1" => has_layer_shell = true,
            "wl_output" => has_output = true,
            _ => {}
        }
    }
    if has_compositor && has_shm && has_layer_shell {
        if has_output {
            Ok(())
        } else {
            Err(OverlayUnavailableReason::NoDisplay)
        }
    } else {
        Err(OverlayUnavailableReason::UnsupportedCompositor)
    }
}

/// Evaluate a lazily started Wayland overlay host tracker: `NotStarted` counts
/// as ready once configuration and globals passed (so explicit cursor tools do
/// not spawn or block the lazy thread), while `Starting` awaits settlement.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) async fn wait_lazy_overlay_host(
    config_enabled: bool,
    tracker: &'static OverlayHostTracker,
    timeout: Duration,
) -> Result<(), OverlayUnavailableReason> {
    if !config_enabled {
        return Err(OverlayUnavailableReason::NotEnabledByHost);
    }
    match tracker.state() {
        OverlayHostState::NotStarted | OverlayHostState::Running => Ok(()),
        OverlayHostState::Starting => tracker.wait_ready_async(timeout).await,
        OverlayHostState::Unavailable(reason) => Err(reason),
    }
}

#[cfg(target_os = "linux")]
fn shell_helper_is_live(backend: WaylandOverlayBackend) -> bool {
    match backend {
        WaylandOverlayBackend::SemanticShellHelper => {
            crate::wayland::shell_helper::semantic_cursor_available()
        }
        WaylandOverlayBackend::LegacyShellHelper => crate::wayland::shell_helper::available(),
        WaylandOverlayBackend::LayerShell | WaylandOverlayBackend::None => false,
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn classify_wayland_backend(
    backend: WaylandOverlayBackend,
    shell_helper_live: impl FnOnce() -> bool,
    layer_shell_ready: impl FnOnce() -> Result<(), OverlayUnavailableReason>,
) -> Result<(), OverlayUnavailableReason> {
    match backend {
        WaylandOverlayBackend::SemanticShellHelper | WaylandOverlayBackend::LegacyShellHelper => {
            if shell_helper_live() {
                Ok(())
            } else {
                Err(OverlayUnavailableReason::RendererStopped)
            }
        }
        WaylandOverlayBackend::LayerShell => layer_shell_ready(),
        WaylandOverlayBackend::None => Err(layer_shell_ready()
            .err()
            .unwrap_or(OverlayUnavailableReason::UnsupportedCompositor)),
    }
}

#[cfg(test)]
fn classify_linux_overlay_availability(
    desktop: Desktop,
    wayland_backend: impl FnOnce() -> WaylandOverlayBackend,
    shell_helper_live: impl FnOnce() -> bool,
    layer_shell_ready: impl FnOnce() -> Result<(), OverlayUnavailableReason>,
    x11_ready: impl FnOnce() -> Result<(), OverlayUnavailableReason>,
) -> Result<(), OverlayUnavailableReason> {
    match desktop {
        Desktop::X11 => x11_ready(),
        Desktop::XWayland(_) => Err(OverlayUnavailableReason::UnsupportedCompositor),
        Desktop::Wayland(_) => {
            classify_wayland_backend(wayland_backend(), shell_helper_live, layer_shell_ready)
        }
    }
}

#[cfg(target_os = "linux")]
async fn resolve_wayland_overlay_backend_async() -> WaylandOverlayBackend {
    if let Some(&backend) = WAYLAND_OVERLAY_BACKEND.get() {
        return backend;
    }
    tokio::task::spawn_blocking(wayland_overlay_backend)
        .await
        .unwrap_or(WaylandOverlayBackend::None)
}

/// Wait for any in-flight overlay startup to settle and verify that the active
/// Linux desktop has a live (or lazily startable) overlay backend.
pub async fn ensure_ready() -> Result<(), OverlayUnavailableReason> {
    match crate::desktop::desktop() {
        Desktop::X11 => {
            OVERLAY_HOST
                .wait_ready_async(DEFAULT_OVERLAY_STARTUP_TIMEOUT)
                .await?;
            #[cfg(target_os = "linux")]
            if !x11_overlay_live() {
                OVERLAY_HOST.mark_unavailable(OverlayUnavailableReason::RendererStopped);
                return Err(OverlayUnavailableReason::RendererStopped);
            }
            Ok(())
        }
        Desktop::XWayland(_) => Err(OverlayUnavailableReason::UnsupportedCompositor),
        Desktop::Wayland(_) => {
            #[cfg(target_os = "linux")]
            {
                let backend = resolve_wayland_overlay_backend_async().await;
                match backend {
                    WaylandOverlayBackend::SemanticShellHelper
                    | WaylandOverlayBackend::LegacyShellHelper => {
                        let live =
                            tokio::task::spawn_blocking(move || shell_helper_is_live(backend))
                                .await
                                .unwrap_or(false);
                        classify_wayland_backend(backend, || live, || Ok(()))
                    }
                    WaylandOverlayBackend::LayerShell => {
                        let status = crate::wayland::overlay::availability_async().await;
                        classify_wayland_backend(backend, || false, || status)
                    }
                    WaylandOverlayBackend::None => {
                        let probe = crate::wayland::overlay::probe();
                        classify_wayland_backend(backend, || false, || probe)
                    }
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                Err(OverlayUnavailableReason::UnsupportedCompositor)
            }
        }
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn apply_enabled_in_render(render: &Mutex<Option<RenderMap>>, key: CursorKey, enabled: bool) {
    if let Ok(mut guard) = render.lock() {
        if let Some(map) = guard.as_mut() {
            let _ = map.apply_command(key, OverlayCommand::SetEnabled(enabled));
        }
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn remove_in_render(render: &Mutex<Option<RenderMap>>, key: CursorKey) {
    if let Ok(mut guard) = render.lock() {
        if let Some(map) = guard.as_mut() {
            let _ = map.remove(key);
        }
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn revive_in_render(render: &Mutex<Option<RenderMap>>, key: CursorKey) {
    if let Ok(mut guard) = render.lock() {
        if let Some(map) = guard.as_mut() {
            let _ = map.revive(key);
        }
    }
}

fn set_x11_enabled_with(
    sender: Option<&std::sync::mpsc::SyncSender<OverlayMsg>>,
    render: &Mutex<Option<RenderMap>>,
    key: CursorKey,
    enabled: bool,
) -> Result<(), OverlayUnavailableReason> {
    let Some(tx) = sender else {
        return Err(OverlayUnavailableReason::NotEnabledByHost);
    };
    let mut guard = render.lock().unwrap_or_else(|e| e.into_inner());
    let Some(map) = guard.as_mut() else {
        return Err(OverlayUnavailableReason::RendererStopped);
    };
    overlay_unavailable_from_try_send(tx.try_send(OverlayMsg::Cmd(KeyedOverlayCommand {
        key: key.clone(),
        cmd: OverlayCommand::SetEnabled(enabled),
    })))?;
    let _ = map.apply_command(key, OverlayCommand::SetEnabled(enabled));
    Ok(())
}

/// Enable or disable `key`'s cursor only when a live Linux overlay renderer
/// accepts the command. Updates `RENDER` alongside delivery so an immediate
/// `get_agent_cursor_state` matches the reply on both X11 and Wayland.
pub async fn set_enabled_for(
    key: CursorKey,
    enabled: bool,
) -> Result<(), OverlayUnavailableReason> {
    if key.is_empty() {
        return Err(OverlayUnavailableReason::NotEnabledByHost);
    }
    if cua_driver_core::agent_cursor::overlay_suppressed(&key) {
        return Err(OverlayUnavailableReason::SuppressedForSession);
    }
    ensure_ready().await?;
    match crate::desktop::desktop() {
        Desktop::X11 => {
            let result = set_x11_enabled_with(CMD_TX.get(), &RENDER, key, enabled);
            match result {
                Ok(()) => {
                    notify_x11_owner();
                    Ok(())
                }
                Err(OverlayUnavailableReason::RendererStopped) => {
                    OVERLAY_HOST.mark_unavailable(OverlayUnavailableReason::RendererStopped);
                    Err(OverlayUnavailableReason::RendererStopped)
                }
                Err(reason) => Err(reason),
            }
        }
        Desktop::XWayland(_) => Err(OverlayUnavailableReason::UnsupportedCompositor),
        Desktop::Wayland(_) => {
            #[cfg(target_os = "linux")]
            {
                let backend = resolve_wayland_overlay_backend_async().await;
                let msg = OverlayMsg::Cmd(KeyedOverlayCommand {
                    key: key.clone(),
                    cmd: OverlayCommand::SetEnabled(enabled),
                });
                match backend {
                    WaylandOverlayBackend::LayerShell => {
                        crate::wayland::overlay::try_forward(&msg)?;
                        apply_enabled_in_render(&RENDER, key, enabled);
                        Ok(())
                    }
                    WaylandOverlayBackend::SemanticShellHelper
                    | WaylandOverlayBackend::LegacyShellHelper => {
                        let delivered = tokio::task::spawn_blocking(move || {
                            dispatch_shell_helper_message(backend, &msg).delivered
                        })
                        .await
                        .unwrap_or(false);
                        if !delivered {
                            return Err(OverlayUnavailableReason::RendererStopped);
                        }
                        apply_enabled_in_render(&RENDER, key, enabled);
                        Ok(())
                    }
                    WaylandOverlayBackend::None => Err(crate::wayland::overlay::probe()
                        .err()
                        .unwrap_or(OverlayUnavailableReason::UnsupportedCompositor)),
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (key, enabled);
                Err(OverlayUnavailableReason::UnsupportedCompositor)
            }
        }
    }
}

/// Dispatch to exactly one Linux overlay backend. The result reports whether
/// a renderer that fires `ARRIVAL_TX` accepted the command: the X11 owner or
/// the native layer-shell overlay. The shell-helper backends publish no
/// arrivals.
fn try_send_command_for(key: CursorKey, cmd: OverlayCommand) -> bool {
    if !draws_cursor(&key) {
        return false;
    }
    let msg = OverlayMsg::Cmd(KeyedOverlayCommand { key, cmd });
    crate::routes::routes().dispatch(&msg)
}

impl OverlayRoute {
    /// Hand `msg` to this route's renderer. `Done` says whether a renderer
    /// that fires `ARRIVAL_TX` accepted it.
    pub(crate) fn run(self, msg: &OverlayMsg) -> Outcome<bool> {
        match self {
            OverlayRoute::X11Owner => {
                let x11_queued = try_send_x11_message(CMD_TX.get(), msg.clone());
                if !x11_queued {
                    let key = match msg {
                        OverlayMsg::Cmd(command) => command.key.as_str(),
                        OverlayMsg::Remove(key) | OverlayMsg::Revive(key) => key.as_str(),
                        OverlayMsg::Wake => "",
                    };
                    tracing::warn!(
                        key = %key,
                        sender_missing = CMD_TX.get().is_none(),
                        "overlay: X11 channel rejected command (no sender or queue full)"
                    );
                }
                Outcome::Done(x11_queued)
            }
            #[cfg(target_os = "linux")]
            OverlayRoute::Wayland(backend) if wayland_overlay_backend() == backend => {
                Outcome::Done(dispatch_wayland_overlay_message(backend, msg))
            }
            OverlayRoute::Wayland(_) => Outcome::NotApplicable,
        }
    }
}

/// How long a pointer action waits for the native Wayland glide to arrive
/// before acting anyway. The layer-shell renderer connects lazily and paints
/// in software, so its first glide can lag the planned duration; a renderer
/// that failed mid-glide must not stall input.
#[cfg(all(test, target_os = "linux"))]
fn wayland_arrival_budget(glide_duration_ms: f64) -> Duration {
    let glide = if glide_duration_ms.is_finite() {
        glide_duration_ms.clamp(0.0, 5_000.0)
    } else {
        0.0
    };
    Duration::from_millis(glide as u64 + 3_000)
}

/// The GNOME Shell helper draws a single compositor cursor, so the shared
/// single-surface rules decide what reaches it: the session that drew last
/// owns it, only that session's end hides it, and it hides after the shared
/// agent idle timeout (the helper has no idle fade of its own).
#[cfg(target_os = "linux")]
static SHELL_HELPER_SURFACE: Mutex<Option<cua_driver_core::agent_cursor::SharedCursorSurface>> =
    Mutex::new(None);
#[cfg(target_os = "linux")]
static SHELL_HELPER_IDLE: std::sync::Condvar = std::sync::Condvar::new();

/// Apply one overlay message to the shell-helper surface. Returns whether it
/// reaches the helper: `true` draws a command, or hides for `Remove`.
#[cfg(target_os = "linux")]
fn shell_helper_surface_event(msg: &OverlayMsg, now: Instant) -> bool {
    use cua_driver_core::agent_cursor::{SharedCursorSurface, SharedSurfaceAction};
    let mut guard = SHELL_HELPER_SURFACE.lock().unwrap();
    let surface = guard.get_or_insert_with(SharedCursorSurface::new);
    let reach = match msg {
        OverlayMsg::Cmd(command) => matches!(
            surface.on_command(&command.key, now),
            SharedSurfaceAction::Draw { .. }
        ),
        OverlayMsg::Remove(key) => surface.on_session_end(key) == SharedSurfaceAction::Hide,
        OverlayMsg::Revive(key) => {
            surface.on_session_revive(key);
            false
        }
        OverlayMsg::Wake => false,
    };
    drop(guard);
    if reach && matches!(msg, OverlayMsg::Cmd(_)) {
        start_shell_helper_idle_watch();
        SHELL_HELPER_IDLE.notify_all();
    }
    reach
}

/// Hide the shell-helper cursor once its owner has been idle for the shared
/// agent idle timeout. One parked thread, started on the first draw.
#[cfg(target_os = "linux")]
fn start_shell_helper_idle_watch() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let spawned = std::thread::Builder::new()
            .name("cua-shell-cursor-idle".into())
            .spawn(|| {
                use cua_driver_core::agent_cursor::{
                    SharedSurfaceAction, AGENT_CURSOR_IDLE_TIMEOUT,
                };
                let mut guard = SHELL_HELPER_SURFACE.lock().unwrap();
                loop {
                    let deadline = guard
                        .as_ref()
                        .and_then(|surface| surface.idle_deadline(AGENT_CURSOR_IDLE_TIMEOUT));
                    guard = match deadline {
                        None => SHELL_HELPER_IDLE.wait(guard).unwrap(),
                        Some(deadline) => {
                            let wait = deadline.saturating_duration_since(Instant::now());
                            SHELL_HELPER_IDLE.wait_timeout(guard, wait).unwrap().0
                        }
                    };
                    let hide = guard.as_mut().is_some_and(|surface| {
                        surface.poll_idle(Instant::now(), AGENT_CURSOR_IDLE_TIMEOUT)
                            == SharedSurfaceAction::Hide
                    });
                    if hide {
                        drop(guard);
                        let _ = crate::wayland::shell_helper::hide_cursor();
                        guard = SHELL_HELPER_SURFACE.lock().unwrap();
                    }
                }
            });
        if let Err(error) = spawned {
            tracing::warn!("overlay: shell-helper idle watch did not start: {error}");
        }
    });
}

/// Per-session poses for the GNOME Shell helper cursor (helper API 11). The
/// helper draws its own cursor, so the shared planner, float, rotation and
/// halo reach it as pose tracks instead of painted frames.
#[cfg(target_os = "linux")]
struct ShellHelperPoses {
    model: cursor_overlay::pose_stream::PoseModel,
    /// The look last sent, so it is sent again only when it changes.
    look_sent: Option<String>,
}

#[cfg(target_os = "linux")]
static SHELL_HELPER_POSES: Mutex<Option<ShellHelperPoses>> = Mutex::new(None);

/// Each session's label and whether it may show, for the GNOME helper,
/// which paints its own badge outside the render map. Tracked for every
/// session, not only the one drawing, so a session keeps its setting when
/// it takes the helper's single cursor over.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct ShellHelperLabels {
    labels: HashMap<CursorKey, (Option<String>, bool)>,
    /// The session whose label the helper paints now.
    painted: Option<CursorKey>,
}

#[cfg(target_os = "linux")]
impl ShellHelperLabels {
    /// Record a label change carried by `msg`. Returns whether it changed
    /// the label or its visibility for the command's session.
    fn record(&mut self, msg: &OverlayMsg) -> bool {
        let (key, cmd) = match msg {
            OverlayMsg::Cmd(KeyedOverlayCommand { key, cmd }) => (key, cmd),
            OverlayMsg::Remove(key) => {
                self.labels.remove(key);
                if self.painted.as_ref() == Some(key) {
                    self.painted = None;
                }
                return false;
            }
            OverlayMsg::Revive(_) | OverlayMsg::Wake => return false,
        };
        match cmd {
            OverlayCommand::SetSessionLabel(label) => {
                self.labels.entry(key.clone()).or_insert((None, true)).0 =
                    cursor_overlay::sanitize_session_label(label);
                true
            }
            OverlayCommand::SetSessionLabelVisible(show) => {
                self.labels.entry(key.clone()).or_insert((None, true)).1 = *show;
                true
            }
            _ => false,
        }
    }

    /// The text the helper should paint once a command from `key` reaches
    /// it, or `None` when what it paints is already `key`'s. A session that
    /// takes the cursor over always gets its own label sent.
    fn paint(&mut self, key: &str, changed: bool, verbose: bool) -> Option<String> {
        if !changed && self.painted.as_deref() == Some(key) {
            return None;
        }
        self.painted = Some(key.to_owned());
        let (label, show) = self.labels.get(key).cloned().unwrap_or((None, true));
        Some(label.filter(|_| show && verbose).unwrap_or_default())
    }
}

#[cfg(target_os = "linux")]
static SHELL_HELPER_LABELS: Mutex<Option<ShellHelperLabels>> = Mutex::new(None);

/// Whether the helper plays pose tracks. Checked once, like the backend.
#[cfg(target_os = "linux")]
fn shell_helper_plays_poses() -> bool {
    static POSES: OnceLock<bool> = OnceLock::new();
    *POSES.get_or_init(crate::wayland::shell_helper::pose_cursor_available)
}

/// What one command sends the pose-playing helper, besides the command.
#[cfg(target_os = "linux")]
#[derive(Debug, Default, PartialEq)]
struct ShellHelperPoseUpdate {
    /// The look JSON, when it changed.
    look: Option<String>,
    /// The track JSON of a move or snap.
    track: Option<String>,
    /// For a move: when its hotspot arrives, and which move it is.
    arrival: Option<(Duration, u64)>,
}

/// Feed one message to the helper's pose model. `draws` says whether it
/// reaches the helper (from [`shell_helper_surface_event`]).
#[cfg(target_os = "linux")]
fn shell_helper_pose_update(
    poses: &mut ShellHelperPoses,
    msg: &OverlayMsg,
    draws: bool,
    now: Instant,
) -> ShellHelperPoseUpdate {
    let track = poses.model.apply(msg, draws, now);
    let mut update = ShellHelperPoseUpdate::default();
    let OverlayMsg::Cmd(command) = msg else {
        if draws {
            // The helper hides; send the look again with the next draw.
            poses.look_sent = None;
        }
        return update;
    };
    if !draws {
        return update;
    }
    if let Some(look) = poses.model.look(&command.key).map(|look| look.to_json()) {
        if poses.look_sent.as_deref() != Some(look.as_str()) {
            poses.look_sent = Some(look.clone());
            update.look = Some(look);
        }
    }
    if let Some(track) = track {
        if matches!(command.cmd, OverlayCommand::MoveTo { .. }) {
            if let Some(seq) = poses.model.move_seq(&command.key) {
                update.arrival = Some((Duration::from_secs_f64(track.release_secs()), seq));
            }
        }
        update.track = Some(track.to_json());
    }
    update
}

/// Release `key`'s arrival waiter once the helper's hotspot has arrived,
/// unless a later move replaced this one. Returns whether it is scheduled.
#[cfg(target_os = "linux")]
fn schedule_shell_helper_arrival(key: CursorKey, wait: Duration, seq: u64) -> bool {
    std::thread::Builder::new()
        .name("cua-shell-cursor-arrival".into())
        .spawn(move || {
            std::thread::sleep(wait);
            let current = SHELL_HELPER_POSES
                .lock()
                .ok()
                .and_then(|guard| guard.as_ref().and_then(|p| p.model.move_seq(&key)));
            if current == Some(seq) {
                arrival_fire(&key);
            }
        })
        .is_ok()
}

#[cfg(target_os = "linux")]
struct ShellHelperDispatch {
    arrival_scheduled: bool,
    delivered: bool,
}

#[cfg(target_os = "linux")]
fn dispatch_shell_helper_message(
    backend: WaylandOverlayBackend,
    msg: &OverlayMsg,
) -> ShellHelperDispatch {
    let semantic = backend == WaylandOverlayBackend::SemanticShellHelper;
    let now = Instant::now();
    let label_changed = SHELL_HELPER_LABELS
        .lock()
        .unwrap()
        .get_or_insert_with(Default::default)
        .record(msg);
    let reach = shell_helper_surface_event(msg, now);
    let poses = (semantic && shell_helper_plays_poses()).then(|| {
        // Read the launch template before taking the pose lock.
        let uninitialised = SHELL_HELPER_POSES.lock().unwrap().is_none();
        let template = uninitialised
            .then(|| read_render(|map| map.template.clone()))
            .flatten();
        let mut guard = SHELL_HELPER_POSES.lock().unwrap();
        let poses = guard.get_or_insert_with(|| ShellHelperPoses {
            model: cursor_overlay::pose_stream::PoseModel::new(template.unwrap_or_default()),
            look_sent: None,
        });
        shell_helper_pose_update(poses, msg, reach, now)
    });
    if !reach {
        return ShellHelperDispatch {
            arrival_scheduled: false,
            delivered: true,
        };
    }
    let OverlayMsg::Cmd(command) = msg else {
        let delivered = crate::wayland::shell_helper::hide_cursor();
        return ShellHelperDispatch {
            arrival_scheduled: false,
            delivered,
        };
    };
    let delivered =
        dispatch_shell_helper_command(&command.key, &command.cmd, semantic, poses.as_ref());
    if semantic && delivered {
        // The helper has no hover reveal and draws one cursor, so the
        // minimal badge never shows the name there.
        let verbose = cursor_overlay::badge_mode::active() == cursor_overlay::BadgeMode::Verbose;
        let label = SHELL_HELPER_LABELS
            .lock()
            .unwrap()
            .get_or_insert_with(Default::default)
            .paint(&command.key, label_changed, verbose);
        if let Some(label) = label {
            crate::wayland::shell_helper::set_session_label(&label);
        }
    }
    let arrival_scheduled = poses
        .and_then(|update| update.arrival)
        .is_some_and(|(wait, seq)| schedule_shell_helper_arrival(command.key.clone(), wait, seq));
    ShellHelperDispatch {
        arrival_scheduled,
        delivered,
    }
}

/// Dispatch one message to the Wayland `backend`. Returns whether a renderer
/// will fire this command's arrival: the native layer-shell overlay, or the
/// pose-playing shell helper for a move.
#[cfg(target_os = "linux")]
fn dispatch_wayland_overlay_message(backend: WaylandOverlayBackend, msg: &OverlayMsg) -> bool {
    match backend {
        WaylandOverlayBackend::SemanticShellHelper | WaylandOverlayBackend::LegacyShellHelper => {
            dispatch_shell_helper_message(backend, msg).arrival_scheduled
        }
        WaylandOverlayBackend::LayerShell => crate::wayland::overlay::forward(msg),
        WaylandOverlayBackend::None => false,
    }
}

#[cfg(target_os = "linux")]
fn dispatch_shell_helper_command(
    key: &str,
    cmd: &OverlayCommand,
    semantic: bool,
    poses: Option<&ShellHelperPoseUpdate>,
) -> bool {
    if semantic {
        crate::wayland::shell_helper::set_cursor_color(&cursor_overlay::session_fill_hex(key));
    }
    if let Some(look) = poses.and_then(|update| update.look.as_deref()) {
        crate::wayland::shell_helper::set_cursor_look(look);
    }
    let mut delivered = true;
    match cmd {
        OverlayCommand::ClickPulse { x, y } if semantic => {
            crate::wayland::shell_helper::click_pulse(*x as i32, *y as i32);
        }
        // The pose-playing helper follows the planned path itself.
        OverlayCommand::MoveTo { .. } | OverlayCommand::SnapTo { .. }
            if poses.is_some_and(|update| update.track.is_some()) =>
        {
            if let Some(track) = poses.and_then(|update| update.track.as_deref()) {
                crate::wayland::shell_helper::play_cursor_path(track);
            }
        }
        OverlayCommand::MoveTo { x, y, .. }
        | OverlayCommand::SnapTo { x, y, .. }
        | OverlayCommand::ClickPulse { x, y } => {
            crate::wayland::shell_helper::move_cursor(*x as i32, *y as i32);
        }
        OverlayCommand::BeginAction {
            action: _,
            delivery,
            target,
        } if semantic => {
            // The GNOME helper paints its own single-cursor badge. Only the
            // verbose badge shows delivery and target chips there.
            let (delivery, target) = match cursor_overlay::badge_mode::active() {
                cursor_overlay::BadgeMode::Verbose => (*delivery, *target),
                cursor_overlay::BadgeMode::Minimal | cursor_overlay::BadgeMode::Off => (None, None),
            };
            // The cursor draws no action marks: always the idle frame.
            let action = cursor_overlay::CursorAction::Idle;
            crate::wayland::shell_helper::set_cursor_state(
                action.as_str(),
                delivery.as_ref().map_or("", |value| value.as_str()),
                target.as_ref().map_or("", |value| value.as_str()),
                true,
            );
        }
        OverlayCommand::EndAction(action) if semantic => {
            crate::wayland::shell_helper::set_cursor_state(action.as_str(), "", "", false);
        }
        OverlayCommand::SetEnabled(false) => {
            delivered = crate::wayland::shell_helper::hide_cursor();
        }
        _ => {}
    }
    delivered
}

/// Read the render map, treating a poisoned or uninitialised map as absent.
fn read_render<T>(f: impl FnOnce(&RenderMap) -> T) -> Option<T> {
    RENDER.lock().ok()?.as_ref().map(f)
}

pub fn is_enabled_for(key: &str) -> bool {
    read_render(|map| map.is_enabled(key)).unwrap_or(false)
}

/// Truthful render acknowledgement for lifecycle inspection. This checks the
/// exact session key and never inherits the seeded default cursor.
pub fn is_visible_for_session(key: &str) -> bool {
    RENDER
        .lock()
        .ok()
        .and_then(|guard| {
            guard
                .as_ref()
                .and_then(|map| map.cursors.get(key))
                .map(|rs| rs.core.cfg.enabled && rs.core.is_revealed())
        })
        .unwrap_or(false)
}

pub fn current_position_for(key: &str) -> Option<(f64, f64)> {
    read_render(|map| map.placed_position(key)).flatten()
}

pub fn current_motion_for(key: &str) -> cursor_overlay::MotionConfig {
    read_render(|map| map.motion(key)).unwrap_or_default()
}

pub fn current_show_session_label_for(key: &str) -> bool {
    read_render(|map| map.show_session_label(key)).unwrap_or(true)
}

pub fn current_theme_state_for(key: &str) -> Option<cursor_overlay::CursorThemeState> {
    read_render(|map| map.theme_state(key)).flatten()
}

fn seed_start_if_unplaced(key: &CursorKey, target_x: f64, target_y: f64) -> bool {
    let mut guard = RENDER.lock().unwrap();
    let Some(map) = guard.as_mut() else {
        return false;
    };
    let frame = ScreenFrame::new(
        0.0,
        0.0,
        f64::from(map.platform.scr_w),
        f64::from(map.platform.scr_h),
    );
    map.seed_start_if_unplaced(key, target_x, target_y, Some(frame))
}

pub async fn animate_cursor_to_for(key: CursorKey, x: f64, y: f64) {
    animate_cursor_to_target_for(key, x, y, None).await;
}

/// Enqueue a cursor glide toward `(x, y)` without stalling the calling action.
///
/// The overlay renderer animates and smoothly retargets the cursor trajectory
/// concurrently on its own thread, adapting duration to rapid interaction
/// cadences so input dispatch is never held up waiting for arrival.
pub async fn animate_cursor_to_target_for(
    key: CursorKey,
    x: f64,
    y: f64,
    target: Option<[f64; 4]>,
) {
    if !draws_cursor(&key) {
        return;
    }
    seed_start_if_unplaced(&key, x, y);
    let should_animate = {
        let guard = RENDER.lock().unwrap();
        guard
            .as_ref()
            .and_then(|m| m.cursors.get(&key))
            .is_some_and(|rs| rs.core.animates())
    };
    if !should_animate {
        return;
    }

    let _ = try_send_command_for(
        key,
        OverlayCommand::MoveTo {
            x,
            y,
            end_heading_radians: std::f64::consts::FRAC_PI_4,
            target,
        },
    );
}

pub fn remove_cursor(key: CursorKey) {
    if key.is_empty() {
        return;
    }
    let msg = OverlayMsg::Remove(key.clone());
    let _ = try_send_x11_message(CMD_TX.get(), msg.clone());
    #[cfg(target_os = "linux")]
    if crate::wayland::is_wayland() {
        // The Wayland renderer drops the cursor without an arrival and never
        // drains `CMD_TX` into `RENDER`, so mirror the removal here to keep
        // `is_enabled_for` / `get_agent_cursor_state` in sync.
        arrival_cancel(&key);
        remove_in_render(&RENDER, key);
        crate::routes::routes().dispatch(&msg);
    }
}

/// Clear the render-side tombstone after a successful explicit session revival.
pub fn revive_cursor(key: CursorKey) {
    if key.is_empty() {
        return;
    }
    let msg = OverlayMsg::Revive(key.clone());
    let _ = try_send_x11_message(CMD_TX.get(), msg.clone());
    #[cfg(target_os = "linux")]
    if crate::wayland::is_wayland() {
        revive_in_render(&RENDER, key);
        crate::routes::routes().dispatch(&msg);
    }
}

/// Spawn the overlay on a dedicated thread.  Non-blocking.
pub fn run_on_thread() {
    let rx = match CMD_RX_CELL.lock().unwrap().take() {
        Some(r) => r,
        None => return,
    };

    let cfg = {
        let guard = RENDER.lock().unwrap();
        match &*guard {
            Some(map) => map.template.clone(),
            None => {
                OVERLAY_HOST.mark_unavailable(OverlayUnavailableReason::NotEnabledByHost);
                return;
            }
        }
    };

    if !cfg.enabled {
        OVERLAY_HOST.mark_unavailable(OverlayUnavailableReason::NotEnabledByHost);
        return;
    }

    // A Wayland session normally also exposes DISPLAY through XWayland, but
    // that does not make the legacy full-root X11 overlay safe. This decision
    // must be independent of the experimental native-Wayland feature opt-in:
    // without that opt-in there is no layer-shell fallback, but showing no
    // overlay is preferable to mapping an opaque black X11 root window over
    // the Wayland desktop. With the opt-in enabled, commands are forwarded to
    // the native layer-shell backend below.
    let desktop = crate::desktop::desktop();
    if !should_start_x11_overlay(desktop != crate::desktop::Desktop::X11) {
        if matches!(desktop, Desktop::XWayland(_)) {
            if let Ok(mut guard) = RENDER.lock() {
                *guard = None;
            }
        }
        return;
    }

    // Wayland layer-shell overlay is started LAZILY on the first
    // send_command_for() that targets a Wayland session (see the
    // wayland::overlay::forward() path). Starting it eagerly here added
    // ~100-300ms to cua-driver mcp startup — enough to push the CI
    // `cursor-click-gif` test (20s budget for the full launch_app →
    // click → type sequence) over its limit, intermittently. The
    // forward() path's own ensure_started() OnceLock guarantees the
    // thread spins up on demand without losing any commands (the
    // first send_command_for that triggers it spawns the thread,
    // future commands reuse it).

    OVERLAY_HOST.mark_starting();
    if let Err(error) = std::thread::Builder::new()
        .name("cua-overlay-x11".into())
        .spawn(move || {
            run_overlay_thread(cfg, rx);
            #[cfg(not(target_os = "linux"))]
            {
                if let Ok(mut guard) = RENDER.lock() {
                    *guard = None;
                }
                OVERLAY_HOST.mark_unavailable(OverlayUnavailableReason::InitializationFailed);
            }
        })
    {
        tracing::error!("X11 overlay: failed to spawn overlay thread: {error}");
        if let Ok(mut guard) = RENDER.lock() {
            *guard = None;
        }
        OVERLAY_HOST.mark_unavailable(OverlayUnavailableReason::SpawnFailed);
    }
}

// ── Animation state ───────────────────────────────────────────────────────
//
// The platform-agnostic fields + tick + apply_command + render pipeline live
// in `cursor_overlay::render_state` (2026-05 dedup audit). What stays here
// is the X11-specific screen dimensions.

struct RenderState {
    core: RenderStateCore,
}

impl RenderEntry for RenderState {
    fn from_config(cfg: CursorConfig) -> Self {
        RenderState {
            core: RenderStateCore::new(cfg),
        }
    }

    fn core(&self) -> &RenderStateCore {
        &self.core
    }

    fn core_mut(&mut self) -> &mut RenderStateCore {
        &mut self.core
    }

    fn apply_command(&mut self, cmd: OverlayCommand) -> bool {
        // Linux uses the non-sentinel-snap behaviour for both MoveTo and
        // ClickPulse: every command updates `self.pos` unconditionally.
        // Custom-shape / gradient / focus-rect commands are not rendered on
        // Linux at present; `apply_command_base` consumes SetShape +
        // SetGradient and returns false for ShowFocusRect — both cases drop
        // the visual update silently so callers don't see an error.
        self.core.apply_command_base(cmd, false, false)
    }

    // `tick` and `needs_frame_tick` use the shared defaults. A brand-new
    // sentinel cursor is quiescent, so an idle MCP server parks on bounded
    // maintenance waits instead of repainting X11 cursor tiles at 60 fps,
    // while a revealed cursor with resting motion keeps its float bob alive.
}

/// Trail and glow are wide translucent washes. Without a compositing manager
/// the server cannot blend them, and software-compositing them would mean a
/// root read of every effect rect each frame, so they are disabled there.
/// Capability follows the window's visual (`X11OverlayWindow`), which is
/// rebuilt when a compositing manager arrives or leaves.
#[cfg(target_os = "linux")]
fn set_x11_effects_capable(map: &mut RenderMap, capable: bool) {
    for rs in map.cursors.values_mut() {
        rs.core.effects_capable = capable;
    }
}

#[cfg(target_os = "linux")]
fn render_map_needs_z_order_tick(map: &RenderMap) -> bool {
    map.cursors.values().any(|rs| rs.core.is_revealed())
}

#[cfg(target_os = "linux")]
fn apply_messages_after_wake(
    map: &mut RenderMap,
    first_msg: Option<OverlayMsg>,
    rx: &std::sync::mpsc::Receiver<OverlayMsg>,
    parked_elapsed: Option<f64>,
) -> (Vec<CursorKey>, bool) {
    // For a parked wake, advance pre-existing quiescent state before commands
    // mutate it. This preserves each cursor's independent idle clock while
    // ensuring newly commanded animations render their initial frame at dt=0.
    let arrived = parked_elapsed
        .map(|dt| map.tick_all(dt))
        .unwrap_or_default();
    let mut had_msg = false;
    if let Some(msg) = first_msg {
        had_msg = true;
        apply_msg(map, msg);
    }
    while let Ok(msg) = rx.try_recv() {
        had_msg = true;
        apply_msg(map, msg);
    }
    (arrived, had_msg)
}

#[cfg(target_os = "linux")]
fn process_render_wake(
    map: &mut RenderMap,
    first_msg: Option<OverlayMsg>,
    rx: &std::sync::mpsc::Receiver<OverlayMsg>,
    elapsed_dt: f64,
    maintenance_timeout: bool,
    frame_tick_needed: bool,
) -> (Vec<CursorKey>, bool) {
    // Command receives and maintenance timeouts both wake a parked loop. Tick
    // the old state before draining the channel so even a command that arrives
    // just after recv_timeout reports Timeout starts at dt=0. Active-frame
    // wakes retain their existing apply-then-tick ordering; pre-ticking those
    // could fire an old path's arrival waiter after a replacement is registered.
    let parked_wake = first_msg.is_some() || maintenance_timeout;
    let (mut arrived, had_msg) =
        apply_messages_after_wake(map, first_msg, rx, parked_wake.then_some(elapsed_dt));
    if !parked_wake && (frame_tick_needed || had_msg) {
        arrived.extend(map.tick_all(elapsed_dt.min(0.05)));
    }
    (arrived, had_msg)
}

/// When the parked loop must wake on its own; `None` parks until a message or
/// an X11 event arrives.
///
/// `x11_events_wake` says the wait also watches the X socket, so RandR
/// changes and protocol errors wake it without polling. A revealed cursor
/// (`z_order_tick_needed`) keeps the poll cadence anyway: it samples the
/// pointer for session-badge hover and reasserts z-order. Hidden, with no
/// idle fade pending, nothing changes on a timer, so an idle overlay sleeps.
#[cfg(target_os = "linux")]
fn next_maintenance_deadline(
    last_tick: Instant,
    last_z_order_tick: Instant,
    z_order_interval: Duration,
    z_order_tick_needed: bool,
    idle_wait_interval: Option<Duration>,
    x11_event_poll_interval: Duration,
    x11_events_wake: bool,
) -> Option<Instant> {
    let mut deadline =
        (z_order_tick_needed || !x11_events_wake).then(|| last_tick + x11_event_poll_interval);
    let mut earliest = |at: Instant| {
        deadline = Some(deadline.map_or(at, |d| d.min(at)));
    };
    if z_order_tick_needed {
        earliest(last_z_order_tick + z_order_interval);
    }
    if let Some(interval) = idle_wait_interval {
        earliest(last_tick + interval);
    }
    deadline
}

#[cfg(target_os = "linux")]
fn z_order_reassertion_needed(
    had_msg: bool,
    screen_changed: bool,
    pin_changed: bool,
    periodic_tick_needed: bool,
    periodic_tick_due: bool,
) -> bool {
    had_msg || screen_changed || pin_changed || (periodic_tick_needed && periodic_tick_due)
}

#[cfg(target_os = "linux")]
enum OverlayWake {
    Frame,
    Message(OverlayMsg),
    /// The maintenance deadline passed, or the X socket became readable;
    /// either way the loop services X11 events and ticks parked state.
    MaintenanceTimeout,
    Disconnected,
}

/// The descriptors a parked owner blocks on besides its channel.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
struct OverlayWaitFds {
    /// The X11 connection socket (RandR notifications, async errors, EOF).
    x11: std::os::fd::RawFd,
    /// [`X11_WAKE_FD`]: signalled after every message queued for the owner.
    wake: std::os::fd::RawFd,
}

#[cfg(target_os = "linux")]
fn wait_for_overlay_work(
    rx: &std::sync::mpsc::Receiver<OverlayMsg>,
    frame_tick_needed: bool,
    maintenance_deadline: Option<Instant>,
    fds: Option<OverlayWaitFds>,
) -> OverlayWake {
    if frame_tick_needed {
        return OverlayWake::Frame;
    }

    let Some(fds) = fds else {
        let deadline =
            maintenance_deadline.unwrap_or_else(|| Instant::now() + X11_EVENT_POLL_INTERVAL);
        let timeout = deadline.saturating_duration_since(Instant::now());
        return match rx.recv_timeout(timeout) {
            Ok(msg) => OverlayWake::Message(msg),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => OverlayWake::MaintenanceTimeout,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => OverlayWake::Disconnected,
        };
    };

    loop {
        // The eventfd is drained before this receive, so a message queued
        // after it re-signals the fd and the poll below returns at once.
        match rx.try_recv() {
            Ok(msg) => return OverlayWake::Message(msg),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => return OverlayWake::Disconnected,
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
        let timeout_ms = match maintenance_deadline {
            None => -1,
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return OverlayWake::MaintenanceTimeout;
                }
                // Round up: waking a hair early would spin through an
                // immediate zero-length poll.
                i32::try_from(remaining.as_micros().div_ceil(1000)).unwrap_or(i32::MAX)
            }
        };
        let mut pollfds = [
            libc::pollfd {
                fd: fds.x11,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: fds.wake,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: `pollfds` is a live array of two initialized pollfd structs.
        let ready = unsafe { libc::poll(pollfds.as_mut_ptr(), 2, timeout_ms) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            tracing::warn!("X11 overlay: poll failed; treating it as a maintenance wake: {error}");
            return OverlayWake::MaintenanceTimeout;
        }
        if ready == 0 {
            return OverlayWake::MaintenanceTimeout;
        }
        if pollfds[1].revents != 0 {
            drain_eventfd(fds.wake);
        }
        let x11 = pollfds[0].revents;
        if x11 & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            tracing::warn!("X11 overlay: display connection closed");
            return OverlayWake::Disconnected;
        }
        if x11 & libc::POLLIN != 0 {
            return OverlayWake::MaintenanceTimeout;
        }
    }
}

#[cfg(target_os = "linux")]
fn recoverable_x11_z_order_error(error: &x11rb::x11_utils::X11Error, overlay_win: u32) -> bool {
    // BadWindow: the sibling died between the liveness probe and the server
    // processing the restack. BadMatch: the sibling is not a sibling — a
    // reparenting WM moved the target under a frame window (or reparented it
    // between our ancestor resolution and the restack), so it no longer
    // shares the overlay's parent. Both mean only "this z-order nudge did
    // not land"; the next eligible reassertion retries with fresh state.
    matches!(
        error.error_kind,
        x11rb::protocol::ErrorKind::Window | x11rb::protocol::ErrorKind::Match
    ) && error.major_opcode == x11rb::protocol::xproto::CONFIGURE_WINDOW_REQUEST
        && error.extension_name.is_none()
        && error.bad_value != overlay_win
}

#[cfg(target_os = "linux")]
/// Return `Ok(true)` for display changes, `Ok(false)` for unrelated or safely
/// recoverable events, and `Err` for protocol failures that disable the overlay.
fn classify_x11_overlay_event(
    event: &x11rb::protocol::Event,
    overlay_win: u32,
) -> anyhow::Result<bool> {
    match event {
        // The pinned target can disappear (BadWindow) or be reparented under a
        // WM frame (BadMatch) after the synchronous probe in
        // X11ZOrderEnforcer::reassert but before its unchecked ConfigureWindow
        // request reaches the server; x11rb then delivers the error here after
        // the VoidCookie is dropped. This owner connection's only other
        // ConfigureWindow path is checked synchronously, so a non-overlay bad
        // value is the stale sibling and is safe to retry with fresh state on
        // the next eligible z-order reassertion.
        x11rb::protocol::Event::Error(error)
            if recoverable_x11_z_order_error(error, overlay_win) =>
        {
            tracing::debug!(
                stale_target = error.bad_value,
                "X11 overlay z-order sibling went stale during reassertion"
            );
            Ok(false)
        }
        x11rb::protocol::Event::Error(error) => {
            anyhow::bail!("X11 server rejected an overlay request: {error:?}")
        }
        x11rb::protocol::Event::RandrScreenChangeNotify(_)
        | x11rb::protocol::Event::RandrNotify(_) => Ok(true),
        _ => Ok(false),
    }
}

#[cfg(target_os = "linux")]
fn update_render_map_geometry(map: &mut RenderMap, width: u16, height: u16) {
    map.platform.scr_w = u32::from(width);
    map.platform.scr_h = u32::from(height);
}

#[cfg(target_os = "linux")]
fn drain_x11_overlay_events(
    conn: &impl x11rb::connection::Connection,
    overlay_win: u32,
) -> anyhow::Result<bool> {
    let mut display_changed = false;
    while let Some(event) = conn.poll_for_event()? {
        display_changed |= classify_x11_overlay_event(&event, overlay_win)?;
    }
    Ok(display_changed)
}

#[cfg(target_os = "linux")]
fn subscribe_x11_display_changes(
    conn: &impl x11rb::connection::Connection,
    root: u32,
) -> anyhow::Result<()> {
    use x11rb::protocol::randr::{ConnectionExt as RandrConnectionExt, NotifyMask};

    let notify_mask =
        NotifyMask::SCREEN_CHANGE | NotifyMask::CRTC_CHANGE | NotifyMask::OUTPUT_CHANGE;
    conn.randr_select_input(root, notify_mask)?.check()?;
    conn.flush()?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn current_x11_root_geometry(
    conn: &impl x11rb::connection::Connection,
    root: u32,
) -> anyhow::Result<(u16, u16)> {
    use x11rb::protocol::xproto::ConnectionExt as XprotoConnectionExt;

    let geometry = conn.get_geometry(root)?.reply()?;
    anyhow::ensure!(
        geometry.width > 0 && geometry.height > 0,
        "X11 root reported invalid geometry {}x{}",
        geometry.width,
        geometry.height
    );
    Ok((geometry.width, geometry.height))
}

#[cfg(target_os = "linux")]
fn prepare_x11_overlay_geometry(
    conn: &impl x11rb::connection::Connection,
    win: u32,
    width: u16,
    height: u16,
) -> anyhow::Result<()> {
    use x11rb::protocol::shape::{ConnectionExt as ShapeConnectionExt, SK, SO};
    use x11rb::protocol::xproto::{
        ClipOrdering, ConfigureWindowAux, ConnectionExt as XprotoConnectionExt,
    };

    // Hide the backing window before resizing it. If the server reset or
    // invalidated an old bounding shape during RandR reconfiguration, this
    // prevents a zero-filled full-root frame from becoming visible between the
    // ConfigureWindow request and the next cursor-local paint.
    conn.shape_rectangles(
        SO::SET,
        SK::BOUNDING,
        ClipOrdering::UNSORTED,
        win,
        0,
        0,
        &[],
    )?
    .check()?;
    clear_x11_overlay_input_shape(conn, win)?;
    conn.configure_window(
        win,
        &ConfigureWindowAux::new()
            .x(0)
            .y(0)
            .width(u32::from(width))
            .height(u32::from(height)),
    )?
    .check()?;
    conn.flush()?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn clear_x11_overlay_input_shape(
    conn: &impl x11rb::connection::Connection,
    win: u32,
) -> anyhow::Result<()> {
    use x11rb::protocol::shape::{ConnectionExt as ShapeConnectionExt, SK, SO};
    use x11rb::protocol::xproto::ClipOrdering;

    conn.shape_rectangles(SO::SET, SK::INPUT, ClipOrdering::UNSORTED, win, 0, 0, &[])?
        .check()?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn prepare_x11_overlay_with_empty_input(
    conn: &impl x11rb::connection::Connection,
    win: u32,
) -> anyhow::Result<()> {
    use x11rb::protocol::shape::{ConnectionExt as ShapeConnectionExt, SK, SO};
    use x11rb::protocol::xproto::ClipOrdering;

    // Check both safety-critical shapes before mapping. If either request is
    // rejected, the full-root overlay must remain unmapped rather than falling
    // back to the server's default full-window input region.
    clear_x11_overlay_input_shape(conn, win)?;
    conn.shape_rectangles(
        SO::SET,
        SK::BOUNDING,
        ClipOrdering::UNSORTED,
        win,
        0,
        0,
        &[],
    )?
    .check()?;
    conn.flush()?;
    Ok(())
}

// ── X11 thread ────────────────────────────────────────────────────────────

#[cfg(target_os = "linux")]
fn run_overlay_thread(cfg: CursorConfig, rx: std::sync::mpsc::Receiver<OverlayMsg>) {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt as XprotoConnectionExt;

    let cleanup = X11OverlayThreadCleanup {
        receiver: Some(rx),
        disable_render_state: !crate::wayland::is_wayland(),
    };
    let rx = cleanup.receiver();

    // Connect to X11.
    let (conn, screen_num) = match x11rb::connect(None) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("X11 overlay: cannot connect to display: {e}");
            OVERLAY_HOST.mark_unavailable(OverlayUnavailableReason::NoDisplay);
            return;
        }
    };

    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;

    // RandR events are the authoritative signal that the root geometry and
    // output layout may have changed. Running the full-root overlay without a
    // repair signal is unsafe: a stale/reset bounding shape can expose the
    // zero-filled backing window. Fail closed if subscription is unavailable.
    if let Err(e) = subscribe_x11_display_changes(&conn, root) {
        tracing::warn!("X11 overlay: cannot subscribe to RandR display changes: {e}");
        OVERLAY_HOST.mark_unavailable(OverlayUnavailableReason::InitializationFailed);
        return;
    }
    // The setup screen is a connection-time snapshot. Query after subscribing
    // so a display change racing startup is either reflected here or queued as
    // a RandR event for the loop below.
    let (scr_w, scr_h) = match current_x11_root_geometry(&conn, root) {
        Ok((width, height)) => (u32::from(width), u32::from(height)),
        Err(e) => {
            tracing::warn!("X11 overlay: cannot query initial root geometry: {e}");
            OVERLAY_HOST.mark_unavailable(OverlayUnavailableReason::InitializationFailed);
            return;
        }
    };
    let mut compositor_present = x11_compositor_present(&conn, screen_num);
    tracing::debug!(compositor_present, "X11 overlay compositor state");

    // Update render state with screen size.
    {
        let mut guard = RENDER.lock().unwrap();
        if let Some(map) = guard.as_mut() {
            map.platform.scr_w = scr_w;
            map.platform.scr_h = scr_h;
        }
    }

    // Set window title (identifies our overlay, matches Windows convention).
    // `Cua.` namespace mirrors the Windows class-name + install-path
    // convention.
    let title = format!("Cua.AgentCursorOverlay.{}", cfg.cursor_id);
    let mut screen_size = (scr_w as u16, scr_h as u16);
    let mut overlay = match X11OverlayWindow::create(
        &conn,
        screen_num,
        &title,
        screen_size,
        compositor_present,
    ) {
        Ok(overlay) => overlay,
        Err(e) => {
            tracing::warn!("X11 overlay: cannot create the overlay window; overlay disabled: {e}");
            OVERLAY_HOST.mark_unavailable(OverlayUnavailableReason::InitializationFailed);
            return;
        }
    };

    // Render at ~60 Hz only while pixels can change. Quiescent cursors use
    // bounded channel waits so X11/RandR events are serviced without repainting;
    // the final frame remains intact between maintenance wakes.
    let frame_dur = Duration::from_millis(16);
    let z_order_interval = Duration::from_millis(80);
    let mut last_tick = Instant::now();
    let mut last_ztick = Instant::now();
    let mut frame_tick_needed = false;
    let mut maintenance_deadline = Some(last_tick + X11_EVENT_POLL_INTERVAL);
    // Block on the X socket plus the wake eventfd while parked, so a hidden
    // overlay needs no maintenance polling at all.
    let wait_fds = X11_WAKE_FD.get().map(|wake| OverlayWaitFds {
        x11: std::os::fd::AsRawFd::as_raw_fd(conn.stream()),
        wake: std::os::fd::AsRawFd::as_raw_fd(wake),
    });
    // A RandR change read off the socket while preparing to park; serviced
    // by the next pass instead of sitting unseen in x11rb's event queue.
    let mut pending_screen_change = false;
    let mut last_pinned: Option<u64> = None;
    let mut last_compositor_poll = last_tick;
    // Constructed after the geometry query and window setup, so the cache can
    // never be primed against a placeholder geometry. This window has painted
    // nothing yet and its bounding shape is still empty, so its first root read
    // sees no pixels of ours. (A previous overlay instance torn down moments
    // earlier can still be on screen; that resolves itself as soon as the
    // cursor vacates the rect and its owner repaints.)
    let mut backdrop = overlay.backdrop_cache();
    // Arrivals resolve callers waiting for the destination frame to be visible,
    // so they are held back across a deferred paint instead of firing early.
    let mut pending_arrivals: Vec<CursorKey> = Vec::new();
    // Whether the last paint left a non-empty bounding shape on screen, so a
    // desktop capture knows there is something to hide and wait for.
    let mut overlay_shaped = false;
    // A Driver desktop capture is reading the root: paint nothing.
    let mut capture_held = false;
    let mut repaint_after_capture = false;
    let _live = X11OverlayLiveGuard::start();

    loop {
        // Idle fast path: no Pixmap allocation, RGBA→BGRA copy, XShape update,
        // or XPutImage until pixels can change. The 50 ms maintenance bound
        // services X11/RandR events; a resting visible cursor also reasserts
        // z-order at most every 80 ms. Neither maintenance path authorizes paint.
        let (first_msg, maintenance_timeout) =
            match wait_for_overlay_work(rx, frame_tick_needed, maintenance_deadline, wait_fds) {
                OverlayWake::Frame => (None, false),
                OverlayWake::Message(msg) => (Some(msg), false),
                OverlayWake::MaintenanceTimeout => (None, true),
                OverlayWake::Disconnected => break,
            };

        // X11 events do not wake std::mpsc, so quiescent overlays use the
        // bounded maintenance timeout above to service this queue. Detect
        // RandR changes before touching render state; unrelated X events remain
        // cheap and do not authorize a repaint.
        let screen_changed = match drain_x11_overlay_events(&conn, overlay.target.win) {
            Ok(changed) => changed || std::mem::take(&mut pending_screen_change),
            Err(e) => {
                tracing::warn!("X11 overlay event drain failed; disabling overlay: {e}");
                break;
            }
        };
        let screen_geometry = if screen_changed {
            let geometry = match current_x11_root_geometry(&conn, root) {
                Ok(geometry) => geometry,
                Err(e) => {
                    tracing::warn!(
                        "X11 overlay root geometry refresh failed; disabling overlay: {e}"
                    );
                    break;
                }
            };
            if let Err(e) =
                prepare_x11_overlay_geometry(&conn, overlay.target.win, geometry.0, geometry.1)
            {
                tracing::warn!("X11 overlay geometry repair failed; disabling overlay: {e}");
                break;
            }
            // The repair emptied the bounding shape.
            overlay.target.full_shape.set(false);
            screen_size = geometry;
            // Every saved backdrop describes the pre-resize screen. The repair
            // above emptied our bounding shape, but that only queues Expose:
            // the framebuffer still holds our last frame until the windows
            // underneath repaint it, so stay blank for the resync grace instead
            // of reading our own pixels back as desktop.
            backdrop.resync(Instant::now());
            #[cfg(test)]
            X11_RANDR_REPAIR_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            compositor_present = x11_compositor_present(&conn, screen_num);
            last_compositor_poll = Instant::now();
            tracing::debug!(
                width = geometry.0,
                height = geometry.1,
                compositor_present,
                "X11 overlay repaired after RandR display change"
            );
            Some(geometry)
        } else {
            None
        };

        // A compositing manager can start or stop without any RandR event, and
        // it decides which pixel policy is correct: with one present the server
        // blends our alpha and a root read no longer sees the windows below us.
        // Poll the selection owner rather than let a stale sample pick the path.
        let compositor_changed = if last_compositor_poll.elapsed() >= X11_COMPOSITOR_POLL_INTERVAL {
            last_compositor_poll = Instant::now();
            let present = x11_compositor_present(&conn, screen_num);
            let changed = present != compositor_present;
            if changed {
                compositor_present = present;
                // Same reasoning as the RandR repair: what we already painted is
                // still on screen, so blank and let it be repainted before the
                // next root read (and repaint now that the policy changed).
                backdrop.resync(Instant::now());
                tracing::debug!(compositor_present, "X11 overlay compositor state changed");
            }
            changed
        } else {
            false
        };

        // The window's visual is fixed when it is created, and the right one
        // depends on the compositor (see `X11OverlayWindow::create`). A
        // compositing manager that starts after the overlay — xfwm4 claims
        // `_NET_WM_CM_S0` a few hundred ms after a container's display comes
        // up, often after cua-spacesd's overlay — would otherwise keep a 24-bit
        // window whose software save-unders it redirects off screen, so the
        // root reads that should refresh them return our own pixels and a
        // resting cursor keeps the old page under it (#6415). Replace the
        // window instead of painting the wrong policy into it.
        if overlay.built_for_compositor != compositor_present {
            match X11OverlayWindow::create(
                &conn,
                screen_num,
                &title,
                screen_size,
                compositor_present,
            ) {
                Ok(next) => {
                    std::mem::replace(&mut overlay, next).destroy(&conn);
                    backdrop = overlay.backdrop_cache();
                    backdrop.resync(Instant::now());
                    overlay_shaped = false;
                    tracing::debug!(
                        compositor_present,
                        depth = overlay.target.depth,
                        "X11 overlay window recreated for the compositor state"
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        "X11 overlay: cannot recreate the overlay window; overlay disabled: {e}"
                    );
                    break;
                }
            }
        }

        let now = Instant::now();
        let elapsed_dt = now.duration_since(last_tick).as_secs_f64();
        last_tick = now;
        let hardware_pointer = conn
            .query_pointer(root)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| (f64::from(reply.root_x), f64::from(reply.root_y)));

        // Drain commands and tick.
        let (
            arrived,
            pinned_wid,
            had_msg,
            hover_changed,
            next_frame_tick_needed,
            next_z_order_tick_needed,
            next_idle_wait_interval,
        ) = {
            let mut guard = RENDER.lock().unwrap();
            if let Some(map) = guard.as_mut() {
                if let Some((width, height)) = screen_geometry {
                    update_render_map_geometry(map, width, height);
                }
                let (arrived, had_msg) = process_render_wake(
                    map,
                    first_msg,
                    rx,
                    elapsed_dt,
                    maintenance_timeout,
                    frame_tick_needed,
                );
                set_x11_effects_capable(map, overlay.built_for_compositor);
                let mut hover_changed = false;
                for rs in map.cursors.values_mut() {
                    hover_changed |= rs.core.update_session_badge_hover(hardware_pointer);
                }
                let pinned_wid = map
                    .last_active
                    .as_ref()
                    .and_then(|key| map.cursors.get(key))
                    .and_then(|rs| rs.core.pinned_wid);
                let next_frame_tick_needed = map.needs_frame_tick();
                let next_z_order_tick_needed = render_map_needs_z_order_tick(map);
                let next_idle_wait_interval = map.idle_fade_wait();
                (
                    arrived,
                    pinned_wid,
                    had_msg,
                    hover_changed,
                    next_frame_tick_needed,
                    next_z_order_tick_needed,
                    next_idle_wait_interval,
                )
            } else {
                break;
            }
        };

        // Reassert immediately after a command or target change, then at most
        // every 80 ms while any cursor remains visible. Hidden event-service
        // heartbeats neither reassert z-order nor authorize a repaint.
        let pin_changed = pinned_wid != last_pinned;
        last_pinned = pinned_wid;
        if z_order_reassertion_needed(
            had_msg,
            screen_changed,
            pin_changed,
            next_z_order_tick_needed,
            last_ztick.elapsed() >= z_order_interval,
        ) {
            last_ztick = Instant::now();
            // Deliberately does not invalidate the backdrop cache. Restacking
            // *us* does not change what is beneath us, and invalidating here
            // would force a fresh read inside our own silhouette every 80 ms.
            // If a window did draw over us before we raised again, the next
            // root read no longer matches the pixels we uploaded there, so
            // `resolve_backdrop` drops the save-under for those pixels on its
            // own rather than serving a backdrop that is no longer under us.
            X11ZOrderEnforcer {
                conn: &conn,
                win: overlay.target.win,
                root,
            }
            .reassert(pinned_wid);
        }

        // A Driver desktop capture wants the overlay out of the root image:
        // empty the shape, confirm the server applied it, and report what the
        // capture needs to find pixels a slow window has not repainted yet.
        if let Some(generation) = crate::overlay_capture::CAPTURE_HOLD.unanswered_request() {
            use crate::overlay_capture::{HiddenOverlay, HoldAnswer};
            let answer = if overlay_shaped {
                match blank_x11_overlay_shape(&conn, &overlay.target, true) {
                    Ok(()) => {
                        overlay_shaped = false;
                        HoldAnswer::Hidden(HiddenOverlay {
                            was_shown: true,
                            composited: compositor_present,
                            residual: backdrop.residual_patches(Instant::now()),
                        })
                    }
                    Err(e) => HoldAnswer::Failed(format!("{e:#}")),
                }
            } else {
                HoldAnswer::Hidden(HiddenOverlay {
                    was_shown: false,
                    composited: compositor_present,
                    // A prior capture hold unmapped the overlay without
                    // painting the save-under backdrop back; retain its
                    // patches so a back-to-back capture still scrubs any
                    // unrepainted pixels.
                    residual: if capture_held {
                        backdrop.residual_patches(Instant::now())
                    } else {
                        Vec::new()
                    },
                })
            };
            capture_held = matches!(answer, HoldAnswer::Hidden(_));
            crate::overlay_capture::CAPTURE_HOLD.answer(generation, answer);
        }
        if capture_held && !crate::overlay_capture::CAPTURE_HOLD.is_requested() {
            capture_held = false;
            repaint_after_capture = true;
        }

        // Render after a command, during an active animation/fade, and once
        // more as the final active state settles. This leaves the X11 window in
        // its completed/cleared state before the next blocking receive.
        let mut paint_deferred = false;
        if capture_held {
            // Held for a capture: the frame is owed, so keep ticking and let
            // arrivals wait until it is actually on screen.
            paint_deferred = true;
        } else if had_msg
            || screen_changed
            || compositor_changed
            || hover_changed
            || frame_tick_needed
            || next_frame_tick_needed
            || repaint_after_capture
        {
            repaint_after_capture = false;
            let tiles = {
                let mut guard = RENDER.lock().unwrap();
                guard.as_mut().map(|map| {
                    // A cursor created since the tick above must not paint
                    // translucent effects for one frame on bare X11.
                    set_x11_effects_capable(map, overlay.built_for_compositor);
                    render_x11_tiles(map)
                })
            };

            if let Some(tiles) = tiles {
                match paint_x11_tiles(
                    &conn,
                    &overlay.target,
                    &tiles,
                    // The window was rebuilt above if the compositor changed,
                    // so its visual and this policy always agree.
                    overlay.built_for_compositor,
                    screen_changed,
                    &mut backdrop,
                ) {
                    Ok(outcome) => {
                        paint_deferred = outcome == X11PaintOutcome::Deferred;
                        if outcome == X11PaintOutcome::Painted {
                            overlay_shaped = !tiles.is_empty();
                        }
                    }
                    Err(e) => {
                        // A broken X11 connection cannot recover inside this
                        // owner thread. Exit instead of spinning at frame cadence
                        // and repeatedly allocating/rendering work nobody can see.
                        tracing::warn!("X11 overlay paint failed; disabling overlay: {e}");
                        break;
                    }
                }
            }
        }

        // Preserve the original ordering: callers waiting on arrival only
        // resume after the destination frame has reached the X11 window. A
        // deferred paint has not reached it yet, so they wait for the retry.
        pending_arrivals.extend(arrived);
        if !paint_deferred {
            for key in pending_arrivals.drain(..) {
                arrival_fire(&key);
            }
        }

        // A deferred frame is still owed to the window: keep ticking so it is
        // retried instead of leaving a stale cursor until the next command.
        frame_tick_needed = next_frame_tick_needed || paint_deferred;
        maintenance_deadline = next_maintenance_deadline(
            last_tick,
            last_ztick,
            z_order_interval,
            next_z_order_tick_needed,
            next_idle_wait_interval,
            X11_EVENT_POLL_INTERVAL,
            wait_fds.is_some(),
        );
        if !frame_tick_needed && maintenance_deadline.is_none() {
            // Parking without a deadline: only the X socket can wake us for
            // X11 events, and x11rb may already hold some it read while
            // waiting for a reply this pass. Queue them now, and send every
            // buffered request before sleeping.
            match drain_x11_overlay_events(&conn, overlay.target.win) {
                Ok(changed) => pending_screen_change |= changed,
                Err(e) => {
                    tracing::warn!("X11 overlay event drain failed; disabling overlay: {e}");
                    break;
                }
            }
            if pending_screen_change {
                maintenance_deadline = Some(Instant::now());
            }
            if let Err(e) = conn.flush() {
                tracing::warn!("X11 overlay flush failed; disabling overlay: {e}");
                break;
            }
        }
        if frame_tick_needed {
            let elapsed = Instant::now().duration_since(last_tick);
            if let Some(remaining) = frame_dur.checked_sub(elapsed) {
                std::thread::sleep(remaining);
            }
        }
    }

    overlay.destroy(&conn);
}

/// Publishes [`X11_OVERLAY_LIVE`] for the render loop's lifetime, however the
/// loop ends, and releases a capture waiting on a hold that will never be
/// answered.
#[cfg(target_os = "linux")]
pub(crate) struct X11OverlayLiveGuard;

#[cfg(target_os = "linux")]
impl X11OverlayLiveGuard {
    fn start() -> Self {
        X11_OVERLAY_LIVE.store(true, std::sync::atomic::Ordering::Release);
        OVERLAY_HOST.mark_running();
        Self
    }
}

#[cfg(target_os = "linux")]
impl Drop for X11OverlayLiveGuard {
    fn drop(&mut self) {
        X11_OVERLAY_LIVE.store(false, std::sync::atomic::Ordering::Release);
        OVERLAY_HOST.mark_unavailable(OverlayUnavailableReason::RendererStopped);
    }
}

/// Publish an in-memory, live X11 overlay host for an isolated unit-test
/// subprocess without opening an X11 display or spawning a render thread.
///
/// The caller must spawn a child process with `WAYLAND_DISPLAY` unset so
/// `desktop::desktop()` classifies as [`Desktop::X11`] and process-global
/// overlay state cannot leak into sibling tests.
#[cfg(all(test, target_os = "linux"))]
#[must_use]
pub(crate) fn install_test_live_x11_host() -> X11OverlayLiveGuard {
    assert_eq!(
        crate::desktop::desktop(),
        Desktop::X11,
        "install_test_live_x11_host requires Desktop::X11 (unset WAYLAND_DISPLAY in the child)"
    );
    assert_eq!(
        OVERLAY_HOST.state(),
        OverlayHostState::NotStarted,
        "install_test_live_x11_host must run in a fresh isolated subprocess"
    );
    init(CursorConfig::default());
    X11OverlayLiveGuard::start()
}

// ── Z-order enforcer (Linux impl of cursor_overlay::ZOrderEnforcer) ──────

/// X11 implementation of [`cursor_overlay::ZOrderEnforcer`].
///
/// Borrows the X11 connection and overlay window id; lives only inside
/// `run_overlay_thread` (the X11 connection is not `'static`). Reasserted after
/// commands, target/display changes, and at most every 80 ms while visible.
#[cfg(target_os = "linux")]
struct X11ZOrderEnforcer<'a, C: x11rb::connection::Connection> {
    conn: &'a C,
    win: u32,
    root: u32,
}

/// Resolve an arbitrary X11 window to its top-level ancestor — the member of
/// its parent chain that is a direct child of `root`.
///
/// `ConfigureWindow` with a `sibling` requires the sibling to share the
/// configured window's parent. The overlay is an override-redirect child of
/// the root, but under a reparenting WM (xfwm4, Mutter, KWin, …) the pinned
/// client window sits inside a WM frame window; restacking against the client
/// XID directly draws BadMatch. The frame — its root-child ancestor — is the
/// window that actually occupies a stacking slot, so it is the correct
/// sibling. Returns `None` for a dead window or a chain that never reaches
/// the root (also proving liveness, replacing a separate attribute probe).
#[cfg(target_os = "linux")]
fn resolve_x11_root_child(
    conn: &impl x11rb::connection::Connection,
    root: u32,
    xid: u32,
) -> Option<u32> {
    use x11rb::protocol::xproto::ConnectionExt as XprotoConnectionExt;
    let mut current = xid;
    // A parent chain deeper than this is not a plausible WM frame tree.
    for _ in 0..32 {
        let tree = conn.query_tree(current).ok()?.reply().ok()?;
        if tree.root != root {
            return None;
        }
        if tree.parent == root || tree.parent == x11rb::NONE {
            return Some(current);
        }
        current = tree.parent;
    }
    None
}

#[cfg(target_os = "linux")]
impl<'a, C: x11rb::connection::Connection> ZOrderEnforcer for X11ZOrderEnforcer<'a, C> {
    fn reassert(&self, target: Option<u64>) {
        use x11rb::protocol::xproto::{
            ConfigureWindowAux, ConnectionExt as XprotoConnectionExt, StackMode,
        };

        // A stale `target` (window gone) still falls back to the `None`
        // behavior — top of the normal stack, no sibling — which the
        // ZOrderEnforcer contract lists as an X11 limitation. Using a stale
        // XID as a `sibling` here triggers BadWindow on every tick of the
        // overlay-enforcer loop (~125 Hz), spamming the X server and silently
        // skipping the intended z-reassertion. Resolving the root-child ancestor both
        // probes liveness and yields the only sibling the server will
        // accept under a reparenting WM (see resolve_x11_root_child).
        let target_live =
            target.and_then(|xid| resolve_x11_root_child(self.conn, self.root, xid as u32));
        let aux = if let Some(target_xid) = target_live {
            // Place overlay just above the pinned window's top-level frame.
            ConfigureWindowAux::new()
                .sibling(target_xid)
                .stack_mode(StackMode::ABOVE)
        } else {
            // No pin (or stale target XID) → raise to the top of the
            // normal stack. (X11 has no OS-level "always-on-top" band like
            // Windows / NSStatusWindowLevel, so a plain ABOVE here cannot
            // accidentally float over a focused foreground app the way
            // HWND_TOPMOST would on Windows.)
            ConfigureWindowAux::new().stack_mode(StackMode::ABOVE)
        };
        self.conn.configure_window(self.win, &aux).ok();
        self.conn.flush().ok();
    }
}

#[cfg(target_os = "linux")]
fn find_argb_visual(
    _conn: &impl x11rb::connection::Connection,
    screen: &x11rb::protocol::xproto::Screen,
) -> Option<(u32, u8, u32)> {
    use x11rb::protocol::xproto::VisualClass;
    // Walk all depth entries looking for a 32-bit ARGB visual.
    for depth_entry in &screen.allowed_depths {
        if depth_entry.depth != 32 {
            continue;
        }
        for visual in &depth_entry.visuals {
            if visual.class == VisualClass::TRUE_COLOR {
                return Some((visual.visual_id, 32, screen.default_colormap));
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn x11_compositor_present(conn: &impl x11rb::connection::Connection, screen_num: usize) -> bool {
    use x11rb::protocol::xproto::ConnectionExt as XprotoConnectionExt;

    let selection = format!("_NET_WM_CM_S{screen_num}");
    let Ok(atom_cookie) = conn.intern_atom(false, selection.as_bytes()) else {
        return false;
    };
    let Ok(atom_reply) = atom_cookie.reply() else {
        return false;
    };
    let Ok(owner_cookie) = conn.get_selection_owner(atom_reply.atom) else {
        return false;
    };
    owner_cookie
        .reply()
        .map(|reply| reply.owner != x11rb::NONE)
        .unwrap_or(false)
}

/// Current Linux cursor visuals fit inside a 128×128 logical-pixel tile:
/// bloom/click effects peak below 40 px from the anchor and built-in/custom
/// silhouettes render at 26 px. Keep generous headroom so active work stays
/// independent of the root-window area without clipping antialiasing.
#[cfg(target_os = "linux")]
const X11_CURSOR_TILE_MARGIN: f64 = 64.0;
#[cfg(target_os = "linux")]
const X11_BADGED_CURSOR_HORIZONTAL_MARGIN: f64 =
    cursor_overlay::session_badge_extents().horizontal as f64 + 2.0;

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct X11TileBounds {
    x: i16,
    y: i16,
    width: u16,
    height: u16,
}

#[cfg(target_os = "linux")]
struct X11PaintTile {
    bounds: X11TileBounds,
    pixmap: tiny_skia::Pixmap,
}

/// Owner-thread X11 handles and mapping state. Bundled so the per-frame
/// paint entry point keeps a reviewable argument list as the compositing
/// inputs grow.
#[cfg(target_os = "linux")]
struct X11PaintTarget {
    win: u32,
    root: u32,
    depth: u8,
    gc_id: u32,
    mapped: std::cell::Cell<bool>,
    /// The bounding shape is the whole window: the compositing-manager path
    /// keeps it fixed and paints transparency instead of reshaping.
    full_shape: std::cell::Cell<bool>,
    /// Tile rects the compositing-manager path last drew, cleared by the next
    /// frame.
    drawn: std::cell::RefCell<Vec<X11TileBounds>>,
}

/// The overlay window and the pixel policy its visual was chosen for.
///
/// The visual cannot change after creation, so the window is built for one
/// compositor state and replaced when that state changes. Painting the other
/// policy into it is wrong either way: a 24-bit window cannot carry the
/// premultiplied translucent pixels a compositing manager blends, and under a
/// compositing manager the software path's root reads no longer see what is
/// beneath the window.
#[cfg(target_os = "linux")]
struct X11OverlayWindow {
    target: X11PaintTarget,
    /// The compositor state the visual was chosen for, and so the paint
    /// policy: `true` paints alpha for the compositing manager to blend,
    /// `false` software-composites against save-unders.
    built_for_compositor: bool,
    /// Colormap created for an ARGB visual, freed with the window.
    colormap: Option<u32>,
    /// Whether root reads inside this window's shape fail to return its pixels
    /// (see `x11_visual_readback_reliable`).
    readback_untrusted: bool,
}

#[cfg(target_os = "linux")]
impl X11OverlayWindow {
    /// Create the full-root override-redirect overlay, unmapped, with empty
    /// input and bounding shapes.
    ///
    /// An ARGB visual is only worth having when a compositing manager will
    /// blend it; the compositor-less path renders pre-blended opaque pixels
    /// behind a shape mask and needs no alpha channel. It is also actively
    /// hazardous on servers that accept an ARGB32 window but cannot show it:
    /// xorgxrdp repaints shaped ARGB regions as solid black whenever its
    /// refresh re-renders them, and answers root reads inside them with black,
    /// which both blanks the cursor on screen and poisons every save-under
    /// comparison into compositing the shadow over black. Those servers are
    /// exactly the compositor-less ones, so the rule is simple: no compositor,
    /// no ARGB.
    fn create(
        conn: &impl x11rb::connection::Connection,
        screen_num: usize,
        title: &str,
        (scr_w, scr_h): (u16, u16),
        compositor_present: bool,
    ) -> anyhow::Result<Self> {
        use x11rb::protocol::xproto::{
            AtomEnum, ColormapAlloc, ConnectionExt as XprotoConnectionExt, CreateGCAux,
            CreateWindowAux, EventMask, PropMode, WindowClass,
        };
        use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let (visual_id, depth, colormap) = match find_argb_visual(conn, screen) {
            Some((visual_id, depth, _)) if compositor_present => {
                let colormap = conn.generate_id()?;
                conn.create_colormap(ColormapAlloc::NONE, colormap, root, visual_id)?
                    .check()?;
                (visual_id, depth, Some(colormap))
            }
            _ => (screen.root_visual, screen.root_depth, None),
        };
        let colormap_id = colormap.unwrap_or(screen.default_colormap);

        // Belt and braces for servers whose root reads are unreliable even for
        // the visual chosen above: `resolve_backdrop` stops treating a
        // readback mismatch as proof of a repaint.
        let readback_untrusted =
            !x11_visual_readback_reliable(conn, root, visual_id, depth, colormap_id, scr_w, scr_h)
                .unwrap_or(false);
        if readback_untrusted {
            tracing::warn!(
                "X11 overlay: root reads cannot see this window's own pixels; \
                 save-unders will be served without readback confirmation"
            );
        }

        let win = conn.generate_id()?;
        conn.create_window(
            depth,
            win,
            root,
            0,
            0,
            scr_w,
            scr_h,
            0,
            WindowClass::INPUT_OUTPUT,
            visual_id,
            &CreateWindowAux::new()
                .background_pixel(0)
                .border_pixel(0)
                .colormap(colormap_id)
                // Override-redirect = no window manager decoration, no focus.
                .override_redirect(1u32)
                // Input passthrough: do not receive button/key events.
                .event_mask(EventMask::NO_EVENT),
        )?
        .check()?;
        X11_OVERLAY_WINDOW.store(win, std::sync::atomic::Ordering::Release);

        conn.change_property8(
            PropMode::REPLACE,
            win,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            title.as_bytes(),
        )
        .ok();

        // _NET_WM_BYPASS_COMPOSITOR = 2: never unredirect this window. The
        // compositing-manager path keeps a full-window bounding shape and
        // relies on alpha, so a manager that unredirected a full-screen window
        // would show its transparent pixels as black.
        if let Ok(atom) = conn
            .intern_atom(false, b"_NET_WM_BYPASS_COMPOSITOR")
            .map_err(anyhow::Error::from)
            .and_then(|cookie| cookie.reply().map_err(anyhow::Error::from))
        {
            conn.change_property32(PropMode::REPLACE, win, atom.atom, AtomEnum::CARDINAL, &[2])
                .ok();
        }

        // Start with empty input AND bounding regions while unmapped. The
        // empty input region makes the window click-through. The empty
        // bounding region prevents a zero-filled full-screen window from
        // appearing opaque black on bare/non-composited X servers before the
        // first cursor command paints a real visible shape. ShapeMask with a
        // None pixmap would reset either region to the full window; an empty
        // rectangle list expresses emptiness. An empty bounding shape alone
        // does not protect root captures while GNOME starts compositing; keep
        // the idle window unmapped until paint.
        //
        // One GC is sufficient for the lifetime of the window. Recreating and
        // freeing it every 16 ms adds two avoidable X11 requests to the hot
        // path and compounds server pressure during sustained cursor movement.
        let gc_id = (|| -> anyhow::Result<u32> {
            prepare_x11_overlay_with_empty_input(conn, win)?;
            let gc_id = conn.generate_id()?;
            conn.create_gc(gc_id, win, &CreateGCAux::new())?.check()?;
            Ok(gc_id)
        })();
        let gc_id = match gc_id {
            Ok(gc_id) => gc_id,
            Err(e) => {
                conn.destroy_window(win).ok();
                if let Some(colormap) = colormap {
                    conn.free_colormap(colormap).ok();
                }
                conn.flush().ok();
                return Err(e);
            }
        };

        Ok(Self {
            target: X11PaintTarget {
                win,
                root,
                depth,
                gc_id,
                mapped: std::cell::Cell::new(false),
                full_shape: std::cell::Cell::new(false),
                drawn: std::cell::RefCell::new(Vec::new()),
            },
            built_for_compositor: compositor_present,
            colormap,
            readback_untrusted,
        })
    }

    /// An empty save-under cache for this window. The window has painted
    /// nothing and its bounding shape is empty, so its first root read sees no
    /// pixels of its own.
    fn backdrop_cache(&self) -> X11BackdropCache {
        X11BackdropCache {
            readback_untrusted: self.readback_untrusted,
            ..X11BackdropCache::default()
        }
    }

    fn destroy(self, conn: &impl x11rb::connection::Connection) {
        use x11rb::protocol::xproto::ConnectionExt as XprotoConnectionExt;

        conn.free_gc(self.target.gc_id).ok();
        conn.destroy_window(self.target.win).ok();
        if let Some(colormap) = self.colormap {
            conn.free_colormap(colormap).ok();
        }
        conn.flush().ok();
    }
}

/// One rect of screen the overlay painted over: the desktop pixels that were
/// under it, and the pixels we actually put on top of them. Both are row-major
/// BGRX, `width * height * 4` bytes, exactly as XGetImage returns a ZPixmap
/// from the root.
///
/// The pair is what makes readback decidable. A later root read of the same
/// rect is still our own paint when it equals `uploaded`, in which case the
/// true backdrop is `under`; once it differs, the window that owns those pixels
/// has serviced its Expose and the live read is the truth again.
#[cfg(target_os = "linux")]
struct X11SavedBackdrop {
    bounds: X11TileBounds,
    under: Vec<u8>,
    uploaded: Vec<u8>,
}

/// One painted frame: the root-space rects the overlay actually made visible,
/// and the save-unders covering them.
#[cfg(target_os = "linux")]
struct X11BackdropFrame {
    /// When a later frame superseded this one. `None` while the frame is the
    /// one on screen, which can never be read back as backdrop.
    vacated_at: Option<Instant>,
    painted: Vec<x11rb::protocol::xproto::Rectangle>,
    saved: Vec<X11SavedBackdrop>,
}

#[cfg(target_os = "linux")]
impl X11BackdropFrame {
    /// A vacated frame is dropped once its save-unders are old enough that
    /// serving them would be worse than reading whatever is there now. Nothing
    /// about correctness rides on the exact value: while the frame is retained,
    /// `resolve_backdrop` still prefers the live read for every pixel its owner
    /// has repainted.
    fn expired(&self, now: Instant) -> bool {
        match self.vacated_at {
            None => self.painted.is_empty(),
            Some(vacated) => now.duration_since(vacated) > X11_BACKDROP_RETENTION,
        }
    }
}

/// Save-unders for compositor-less software blending. Without a compositing
/// manager the server never blends our alpha, so we blend against the real
/// backdrop ourselves. XGetImage on the root returns our own painted pixels
/// wherever the overlay is currently shaped in, so those pixels are served from
/// here instead and everything else keeps the live read.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct X11BackdropCache {
    /// Newest frame at the front.
    frames: VecDeque<X11BackdropFrame>,
    /// Set while the overlay must stay blank so the windows it uncovered can
    /// service their Expose before the next root read.
    resync_until: Option<Instant>,
    /// Whether the blanking shape for the current resync has been sent.
    resync_blanked: bool,
    slow_reads: u8,
    unbacked_frames: u8,
    disabled: bool,
    /// Set when the startup probe found that a root `GetImage` inside the
    /// overlay's own shaped-in footprint does not return the pixels we
    /// uploaded (xorgxrdp answers black there for a 32-bit ARGB child on a
    /// 24-bit root). On such a server the readback comparison in
    /// `resolve_backdrop` can never confirm our paint survived, so mismatches
    /// inside a save-under serve the saved backdrop instead of adopting the
    /// unreadable live pixels — compositing each frame over those drives a
    /// translucent shadow geometrically to black.
    readback_untrusted: bool,
}

/// After the cache is dropped wholesale — a display change, a compositing
/// manager appearing or leaving — nothing is left to tell our own pixels apart
/// from the desktop, so the overlay blanks itself for this long and lets the
/// windows underneath repaint before it reads the root again. Emptying the
/// bounding shape only queues Expose; the framebuffer still physically holds
/// our last frame until the owning clients answer it.
#[cfg(target_os = "linux")]
const X11_BACKDROP_RESYNC_GRACE: Duration = Duration::from_millis(200);
/// How long a vacated frame's save-under stays available. Long is safe:
/// `resolve_backdrop` only uses it for pixels that still hold our own paint.
#[cfg(target_os = "linux")]
const X11_BACKDROP_RETENTION: Duration = Duration::from_secs(2);
/// Memory ceiling on retained frames, ~2.3 MB per cursor at the largest badged
/// tile. This is what actually bounds the history during continuous motion:
/// 32 frames is roughly half a second at the 60 Hz frame budget.
#[cfg(target_os = "linux")]
const X11_BACKDROP_MAX_FRAMES: usize = 32;
/// A frame's whole root read (one round trip, all tiles) must fit well inside
/// the 16 ms frame budget.
#[cfg(target_os = "linux")]
const X11_BACKDROP_READ_BUDGET: Duration = Duration::from_millis(8);
/// Consecutive over-budget frames that latch software compositing off.
#[cfg(target_os = "linux")]
const X11_BACKDROP_SLOW_READ_LIMIT: u8 = 3;
/// Consecutive frames the overlay may hold still waiting for a usable backdrop
/// before compositing is latched off for the session. Three frames is ~50 ms of
/// frozen cursor, which is cheaper than either painting a tile we cannot
/// account for or losing translucency to a single transient X11 error.
#[cfg(target_os = "linux")]
const X11_BACKDROP_UNBACKED_FRAME_LIMIT: u8 = 3;

/// Software compositing is compositor-less only, and only until a slow server
/// latches it off. Split out so the hard constraint — a compositing manager
/// changes nothing about this path — is locked by a test.
#[cfg(target_os = "linux")]
fn backdrop_compositing_enabled(compositor_present: bool, cache: &X11BackdropCache) -> bool {
    !compositor_present && cache.enabled()
}

/// Intersect a root-space rect with a tile, returning tile-local
/// `(x0, y0, x1, y1)` half-open bounds, or `None` when they do not overlap.
#[cfg(target_os = "linux")]
fn clip_to_tile(
    bounds: X11TileBounds,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> Option<(usize, usize, usize, usize)> {
    let bx = i32::from(bounds.x);
    let by = i32::from(bounds.y);
    let x0 = x.max(bx);
    let y0 = y.max(by);
    let x1 = (x + width).min(bx + i32::from(bounds.width));
    let y1 = (y + height).min(by + i32::from(bounds.height));
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some((
        (x0 - bx) as usize,
        (y0 - by) as usize,
        (x1 - bx) as usize,
        (y1 - by) as usize,
    ))
}

/// Tile-local half-open bounding box of a shape, or `None` when it is empty.
#[cfg(target_os = "linux")]
fn shape_bounding_box(
    shape: &[x11rb::protocol::xproto::Rectangle],
) -> Option<(usize, usize, usize, usize)> {
    let mut bbox: Option<(usize, usize, usize, usize)> = None;
    for rect in shape {
        if rect.width == 0 || rect.height == 0 {
            continue;
        }
        let x0 = rect.x.max(0) as usize;
        let y0 = rect.y.max(0) as usize;
        let x1 = x0 + usize::from(rect.width);
        let y1 = y0 + usize::from(rect.height);
        bbox = Some(match bbox {
            None => (x0, y0, x1, y1),
            Some((bx0, by0, bx1, by1)) => (bx0.min(x0), by0.min(y0), bx1.max(x1), by1.max(y1)),
        });
    }
    bbox
}

/// Copy the `(x0, y0, x1, y1)` sub-rect out of a tile-sized BGRX buffer. Only
/// the painted bounding box is ever consulted later, so save-unders store that
/// instead of the whole tile.
#[cfg(target_os = "linux")]
fn crop_tile_pixels(
    pixels: &[u8],
    tile_width: usize,
    (x0, y0, x1, y1): (usize, usize, usize, usize),
) -> Vec<u8> {
    let mut out = Vec::with_capacity((x1 - x0) * (y1 - y0) * 4);
    for row in y0..y1 {
        let start = (row * tile_width + x0) * 4;
        out.extend_from_slice(&pixels[start..start + (x1 - x0) * 4]);
    }
    out
}

#[cfg(target_os = "linux")]
impl X11BackdropCache {
    fn enabled(&self) -> bool {
        !self.disabled
    }

    fn disable(&mut self, reason: &'static str) {
        if self.disabled {
            return;
        }
        self.disabled = true;
        self.frames.clear();
        self.resync_until = None;
        tracing::warn!(
            reason,
            "X11 overlay: falling back to the alpha-cutoff cursor shape for this session"
        );
    }

    /// Latch compositing off after repeated over-budget root reads. A loaded VM
    /// must not pay an unbounded XGetImage round trip every frame forever; the
    /// overlay falls back to the alpha-cutoff path for the rest of the session.
    fn note_read_duration(&mut self, elapsed: Duration) {
        if self.disabled {
            return;
        }
        if elapsed <= X11_BACKDROP_READ_BUDGET {
            self.slow_reads = 0;
            return;
        }
        self.slow_reads = self.slow_reads.saturating_add(1);
        if self.slow_reads >= X11_BACKDROP_SLOW_READ_LIMIT {
            self.disable("root backdrop reads exceed the frame budget");
        }
    }

    /// Record a frame the overlay could not composite. The frame is not painted
    /// at all — painting the cutoff tile instead would make pixels visible that
    /// no save-under can explain, and every later frame overlapping them would
    /// fail for the same reason, latching the cutoff look in silently. Returns
    /// `true` once the failures have persisted long enough that compositing is
    /// latched off and the caller should paint the cutoff tile after all.
    fn note_unbacked_frame(&mut self) -> bool {
        if self.disabled {
            // Already latched off — most likely by the slow-read budget during
            // this very frame. Nothing is owed to the cache; paint the cutoff
            // tile now instead of holding a frame back for nothing.
            return true;
        }
        self.unbacked_frames = self.unbacked_frames.saturating_add(1);
        if self.unbacked_frames < X11_BACKDROP_UNBACKED_FRAME_LIMIT {
            return false;
        }
        self.disable("the root backdrop could not be read for several frames");
        true
    }

    fn note_composited_frame(&mut self) {
        self.unbacked_frames = 0;
    }

    /// Drop every save-under without blanking. Only correct where nothing of
    /// ours is on screen to be read back — the compositing-manager path, which
    /// never paints an opaque tile in the first place.
    fn invalidate(&mut self) {
        self.frames.clear();
    }

    /// Drop every save-under and blank the overlay for the resync grace. Used
    /// when the screen the save-unders describe stops being the screen we are
    /// painting on: a RandR geometry change, or a compositing manager arriving
    /// or leaving.
    fn resync(&mut self, now: Instant) {
        self.frames.clear();
        self.resync_until = Some(now + X11_BACKDROP_RESYNC_GRACE);
        self.resync_blanked = false;
    }

    /// Whether painting is still suppressed. Clears the state once the grace
    /// has elapsed so the next frame reads a root nobody has our pixels on.
    fn resyncing(&mut self, now: Instant) -> bool {
        match self.resync_until {
            Some(deadline) if now < deadline => true,
            Some(_) => {
                self.resync_until = None;
                self.resync_blanked = false;
                false
            }
            None => false,
        }
    }

    /// Whether the caller still has to blank the bounding shape for this
    /// resync. Answering `true` once per resync keeps the wait from re-sending
    /// a shape the server already has.
    fn take_resync_blanking(&mut self) -> bool {
        if self.resync_blanked {
            return false;
        }
        self.resync_blanked = true;
        true
    }

    /// Retire frames that are too old to be worth keeping and cap memory. The
    /// on-screen frame is pinned while it has painted rects: those pixels are
    /// what the server is displaying right now.
    fn prune(&mut self, now: Instant) {
        while self.frames.len() > X11_BACKDROP_MAX_FRAMES {
            self.frames.pop_back();
        }
        while let Some(frame) = self.frames.back() {
            if !frame.expired(now) {
                break;
            }
            self.frames.pop_back();
        }
    }

    /// Every retained painted rect, newest first, for a desktop capture to
    /// find pixels a window has not repainted since the overlay hid.
    fn residual_patches(&self, now: Instant) -> Vec<crate::overlay_capture::ResidualPatch> {
        self.frames
            .iter()
            .filter(|frame| !frame.expired(now))
            .flat_map(|frame| frame.saved.iter())
            .map(|saved| crate::overlay_capture::ResidualPatch {
                x: i32::from(saved.bounds.x),
                y: i32::from(saved.bounds.y),
                width: usize::from(saved.bounds.width),
                height: usize::from(saved.bounds.height),
                under: saved.under.clone(),
                uploaded: saved.uploaded.clone(),
            })
            .collect()
    }

    /// The frame on screen now, if the last paint recorded one.
    fn on_screen_frame(&self) -> Option<&X11BackdropFrame> {
        self.frames
            .front()
            .filter(|frame| frame.vacated_at.is_none())
    }

    fn record_frame(
        &mut self,
        at: Instant,
        painted: Vec<x11rb::protocol::xproto::Rectangle>,
        saved: Vec<X11SavedBackdrop>,
    ) {
        // The frame that was on screen is only vacated now, not when it was
        // painted: a cursor that rested for a minute still leaves its pixels
        // behind for the owning client to repaint after it finally moves.
        if let Some(previous) = self.frames.front_mut() {
            previous.vacated_at.get_or_insert(at);
        }
        self.frames.push_front(X11BackdropFrame {
            vacated_at: None,
            painted,
            saved,
        });
        self.prune(at);
    }

    /// Build the true backdrop for `bounds` out of a live root read plus the
    /// save-unders.
    ///
    /// A pixel the overlay painted is only served from a save-under while the
    /// live read still matches the pixels we uploaded there; as soon as the
    /// owning window repaints, the live read wins again. That check is what
    /// keeps a cursor ghost from being blended in and re-saved frame after
    /// frame, and it needs no assumption about how fast a client answers
    /// Expose.
    ///
    /// Returns `None` when a painted pixel has no save-under at all, so callers
    /// fail closed instead of compositing against pixels that may be our own.
    fn resolve_backdrop(
        &self,
        now: Instant,
        bounds: X11TileBounds,
        fresh: &[u8],
    ) -> Option<Vec<u8>> {
        if self.disabled {
            return None;
        }
        let width = usize::from(bounds.width);
        let height = usize::from(bounds.height);
        let pixels = width.checked_mul(height)?;
        if pixels == 0 || fresh.len() != pixels * 4 {
            return None;
        }

        let mut out = fresh.to_vec();
        // `decided` is the running answer for the whole tile; `pending` is the
        // mask of pixels the frame in hand painted and still owes an answer
        // for. Newest frame first, so the most recent paint over a pixel is the
        // one its live value is compared against.
        let mut decided = vec![false; pixels];
        let mut pending = vec![false; pixels];
        for frame in &self.frames {
            if frame.expired(now) {
                continue;
            }
            let mut painted: Option<(usize, usize, usize, usize)> = None;
            for rect in &frame.painted {
                let Some(clip) = clip_to_tile(
                    bounds,
                    i32::from(rect.x),
                    i32::from(rect.y),
                    i32::from(rect.width),
                    i32::from(rect.height),
                ) else {
                    continue;
                };
                let (x0, y0, x1, y1) = clip;
                for row in y0..y1 {
                    pending[row * width + x0..row * width + x1].fill(true);
                }
                painted = Some(match painted {
                    None => clip,
                    Some((px0, py0, px1, py1)) => {
                        (px0.min(x0), py0.min(y0), px1.max(x1), py1.max(y1))
                    }
                });
            }
            let Some((bx0, by0, bx1, by1)) = painted else {
                continue;
            };

            for saved in &frame.saved {
                let Some((x0, y0, x1, y1)) = clip_to_tile(
                    bounds,
                    i32::from(saved.bounds.x),
                    i32::from(saved.bounds.y),
                    i32::from(saved.bounds.width),
                    i32::from(saved.bounds.height),
                ) else {
                    continue;
                };
                let saved_width = usize::from(saved.bounds.width);
                let expected = saved_width * usize::from(saved.bounds.height) * 4;
                if saved.under.len() != expected || saved.uploaded.len() != expected {
                    continue;
                }
                let dx = i32::from(bounds.x) - i32::from(saved.bounds.x);
                let dy = i32::from(bounds.y) - i32::from(saved.bounds.y);
                for row in y0..y1 {
                    let saved_row = (row as i32 + dy) as usize;
                    for col in x0..x1 {
                        let index = row * width + col;
                        if decided[index] || !pending[index] {
                            continue;
                        }
                        let saved_col = (col as i32 + dx) as usize;
                        let src = (saved_row * saved_width + saved_col) * 4;
                        let dst = index * 4;
                        // Compare colour only: the fourth byte is an unused pad
                        // in the root read and a forced 255 in what we upload.
                        // On a server whose root reads cannot see our own
                        // window (`readback_untrusted`) the comparison carries
                        // no information — the live pixel is unreadable, not
                        // repainted — so the save-under is served regardless.
                        // The cost is that a genuine repaint under the cursor
                        // goes unnoticed until the save-under expires.
                        if self.readback_untrusted
                            || fresh[dst..dst + 3] == saved.uploaded[src..src + 3]
                        {
                            out[dst..dst + 4].copy_from_slice(&saved.under[src..src + 4]);
                        }
                        decided[index] = true;
                    }
                }
            }

            // Clear this frame's mask, and fail closed on any pixel it painted
            // that no save-under covers: trusting the live read there would
            // blend our own cursor in as if it were desktop. Every painted rect
            // of a composited frame lies inside one of its save-unders, so this
            // only trips on a frame recorded without one.
            let mut unbacked = false;
            for row in by0..by1 {
                for col in bx0..bx1 {
                    let index = row * width + col;
                    if pending[index] {
                        unbacked |= !decided[index];
                        pending[index] = false;
                    }
                }
            }
            if unbacked {
                return None;
            }
        }
        Some(out)
    }
}

#[cfg(target_os = "linux")]
fn cursor_tile_bounds(
    core: &RenderStateCore,
    screen_width: u32,
    screen_height: u32,
) -> Option<X11TileBounds> {
    cursor_tile_bounds_with_effects(core, screen_width, screen_height, core.effect_bounds())
}

/// The cursor tile grown to cover this frame's motion effects (trail, glow,
/// magnet target glow, click ripple), which `paint_cursor` draws into the same
/// pixmap and which can reach far past the 128 px cursor tile. Stale effect
/// pixels need no explicit clear: every paint SETs the bounding shape to the
/// current frame's visible runs, so whatever an effect covered last frame is
/// clipped away as soon as it shrinks or ends.
#[cfg(target_os = "linux")]
fn cursor_tile_bounds_with_effects(
    core: &RenderStateCore,
    screen_width: u32,
    screen_height: u32,
    effect: Option<[f64; 4]>,
) -> Option<X11TileBounds> {
    if !core.is_revealed() {
        return None;
    }

    let screen_width = i32::try_from(screen_width).ok()?;
    let screen_height = i32::try_from(screen_height).ok()?;
    let horizontal_margin = if core.session_badge_is_visible() {
        X11_BADGED_CURSOR_HORIZONTAL_MARGIN
    } else {
        X11_CURSOR_TILE_MARGIN
    };
    let left = (core.pos.0 - horizontal_margin).floor() as i32;
    let top = (core.pos.1 - X11_CURSOR_TILE_MARGIN).floor() as i32;
    let right = (core.pos.0 + horizontal_margin).ceil() as i32;
    let bottom = (core.pos.1 + X11_CURSOR_TILE_MARGIN).ceil() as i32;
    let (left, top, right, bottom) = match effect {
        Some([x, y, w, h])
            if x.is_finite()
                && y.is_finite()
                && w.is_finite()
                && h.is_finite()
                && w > 0.0
                && h > 0.0 =>
        {
            // Clamp before the cast so an off-screen effect cannot saturate
            // into a bogus union.
            let clamp_x = |v: f64| v.clamp(0.0, f64::from(screen_width));
            let clamp_y = |v: f64| v.clamp(0.0, f64::from(screen_height));
            (
                left.min(clamp_x(x.floor()) as i32),
                top.min(clamp_y(y.floor()) as i32),
                right.max(clamp_x((x + w).ceil()) as i32),
                bottom.max(clamp_y((y + h).ceil()) as i32),
            )
        }
        _ => (left, top, right, bottom),
    };

    let left = left.clamp(0, screen_width);
    let top = top.clamp(0, screen_height);
    let right = right.clamp(0, screen_width);
    let bottom = bottom.clamp(0, screen_height);
    if right <= left || bottom <= top {
        return None;
    }

    Some(X11TileBounds {
        x: i16::try_from(left).ok()?,
        y: i16::try_from(top).ok()?,
        width: u16::try_from(right - left).ok()?,
        height: u16::try_from(bottom - top).ok()?,
    })
}

#[cfg(target_os = "linux")]
fn render_x11_tiles(map: &RenderMap) -> Vec<X11PaintTile> {
    let mut bounds = Vec::new();
    for rs in map.cursors.values() {
        if let Some(tile) = cursor_tile_bounds(&rs.core, map.platform.scr_w, map.platform.scr_h) {
            if !bounds.contains(&tile) {
                bounds.push(tile);
            }
        }
    }

    bounds
        .into_iter()
        .filter_map(|bounds| {
            let mut pixmap = tiny_skia::Pixmap::new(bounds.width.into(), bounds.height.into())?;
            // Paint every cursor into every intersecting tile. tiny-skia clips
            // automatically, so overlapping cursor tiles carry the same
            // composite pixels regardless of upload order — and identical
            // backdrops, because every root read for a frame is issued before
            // any upload.
            for rs in map.cursors.values() {
                cursor_overlay::paint_cursor(
                    &mut pixmap,
                    &rs.core,
                    f64::from(bounds.x),
                    f64::from(bounds.y),
                    None,
                    1.0,
                );
            }
            Some(X11PaintTile { bounds, pixmap })
        })
        .collect()
}

/// Blit cursor-local tiny-skia tiles to the full-root X11 overlay using
/// XPutImage (ZPixmap). The pixmaps are premultiplied RGBA; X11 ARGB is
/// premultiplied BGRA. XShape hides pixels from previous tile positions, so
/// no full-root clear/upload is required when a cursor moves.
#[cfg(target_os = "linux")]
const NONCOMPOSITED_ALPHA_CUTOFF: u8 = 128;

/// Read the true desktop pixels under every tile of one frame.
///
/// All cookies are issued before any reply is collected, so the whole frame
/// costs one round trip regardless of tile count. Callers must invoke this
/// before the first `put_image` of the frame: that ordering is what lets
/// overlapping tiles read the same pre-frame screen instead of each other's
/// freshly uploaded pixels.
///
/// A failed or unexpected read fails the whole frame. Compositing some tiles
/// and not others would upload two different pixel policies into one bounding
/// shape, so the frame is deferred (or, eventually, compositing is latched off)
/// as a unit.
#[cfg(target_os = "linux")]
fn read_root_backdrops(
    conn: &impl x11rb::connection::Connection,
    root: u32,
    tiles: &[X11PaintTile],
    backdrop: &mut X11BackdropCache,
) -> Option<Vec<Vec<u8>>> {
    use x11rb::protocol::xproto::{ConnectionExt as XprotoConnectionExt, ImageFormat};

    // Tiles are pre-clamped to the screen by `cursor_tile_bounds`, so the rect
    // is in bounds by construction; a stale-geometry race after RandR simply
    // errors out into the deferral below.
    let cookies: Vec<_> = tiles
        .iter()
        .map(|tile| {
            let bounds = tile.bounds;
            conn.get_image(
                ImageFormat::Z_PIXMAP,
                root,
                bounds.x,
                bounds.y,
                bounds.width,
                bounds.height,
                !0u32,
            )
            .ok()
        })
        .collect();

    let started = Instant::now();
    let reads: Option<Vec<Vec<u8>>> = cookies
        .into_iter()
        .zip(tiles)
        .map(|(cookie, tile)| {
            let reply = cookie?.reply().ok()?;
            let expected = usize::from(tile.bounds.width) * usize::from(tile.bounds.height) * 4;
            // Same BGRX/4-byte assumption the screen capture path decodes with;
            // anything else is a read failure, not a format to guess at. It is
            // also what makes the readback comparison in `resolve_backdrop`
            // meaningful: an 8-bit-per-channel root returns exactly the bytes
            // we uploaded.
            if !matches!(reply.depth, 24 | 32) || reply.data.len() != expected {
                return None;
            }
            Some(reply.data)
        })
        .collect();
    backdrop.note_read_duration(started.elapsed());
    reads
}

/// Whether this server can genuinely display a window of the given visual and
/// fold it into root `GetImage` reads. Both halves of the compositor-less
/// overlay ride on that: PutImage must reach the screen and *stay* there
/// (xorgxrdp repaints a 32-bit ARGB child as solid black on its 24-bit root
/// whenever the region is refreshed), and `resolve_backdrop` decides "still
/// our paint" versus "someone repainted over us" by comparing a later root
/// read against the uploaded bytes — a comparison that misfires on every
/// pixel when the read returns black instead.
///
/// Probed once per candidate visual at startup with a throwaway window that
/// mirrors the real overlay as closely as possible — full-screen,
/// override-redirect, bounding-shaped down to a 4×1 strip at the origin —
/// because the failure is not visible to a simpler probe: xorgxrdp serves a
/// small unshaped ARGB window's pixels back faithfully and only blacks out
/// shaped regions of a large one when its refresh re-renders them. Map,
/// shape, upload the strip, read it back off the root twice (immediately,
/// and again after the server has had time to reprocess the damage),
/// destroy. The round trip through `get_image` orders the reply after the
/// map and upload on this connection, so no separate sync is needed. Errors
/// report as unreliable: a server that cannot service this exchange cannot
/// service the per-frame paint either.
#[cfg(target_os = "linux")]
fn x11_visual_readback_reliable(
    conn: &impl x11rb::connection::Connection,
    root: u32,
    visual_id: u32,
    depth: u8,
    colormap: u32,
    scr_w: u16,
    scr_h: u16,
) -> anyhow::Result<bool> {
    use x11rb::protocol::shape::{ConnectionExt as ShapeConnectionExt, SK, SO};
    use x11rb::protocol::xproto::{
        ClipOrdering, ConnectionExt as XprotoConnectionExt, CreateGCAux, CreateWindowAux,
        EventMask, ImageFormat, Rectangle, WindowClass,
    };

    const PROBE_WIDTH: u16 = 4;
    // Distinctive opaque colours a desktop corner is unlikely to hold.
    let uploaded: Vec<u8> = (0..u32::from(PROBE_WIDTH))
        .flat_map(|i| {
            let i = i as u8;
            [
                0x35_u8.wrapping_add(i.wrapping_mul(7)),
                0x8C_u8.wrapping_sub(i.wrapping_mul(11)),
                0x5A_u8.wrapping_add(i.wrapping_mul(23)),
                0xFF,
            ]
        })
        .collect();

    let win = conn.generate_id()?;
    conn.create_window(
        depth,
        win,
        root,
        0,
        0,
        scr_w.max(PROBE_WIDTH),
        scr_h.max(1),
        0,
        WindowClass::INPUT_OUTPUT,
        visual_id,
        &CreateWindowAux::new()
            .background_pixel(0)
            .border_pixel(0)
            .colormap(colormap)
            .override_redirect(1u32)
            .event_mask(EventMask::NO_EVENT),
    )?;
    let probe = (|| -> anyhow::Result<bool> {
        let gc = conn.generate_id()?;
        conn.create_gc(gc, win, &CreateGCAux::new())?;
        // Shape before mapping so only the probe strip ever shows, exactly as
        // the real overlay exposes only its painted runs.
        conn.shape_rectangles(
            SO::SET,
            SK::BOUNDING,
            ClipOrdering::UNSORTED,
            win,
            0,
            0,
            &[Rectangle {
                x: 0,
                y: 0,
                width: PROBE_WIDTH,
                height: 1,
            }],
        )?;
        conn.shape_rectangles(SO::SET, SK::INPUT, ClipOrdering::UNSORTED, win, 0, 0, &[])?;
        conn.map_window(win)?;
        conn.put_image(
            ImageFormat::Z_PIXMAP,
            win,
            gc,
            PROBE_WIDTH,
            1,
            0,
            0,
            0,
            depth,
            &uploaded,
        )?;
        // Two reads: the first is ordered right behind the upload on this
        // connection and catches servers that never see the pixels at all;
        // the second runs after a pause long enough for a deferred-refresh
        // server to reprocess the damage. xorgxrdp passes the first read —
        // the bytes are still in its shadow framebuffer — and only blacks
        // the region out when its update timer re-renders it from the window
        // tree, so an immediate-only probe would wrongly bless the visual.
        let matches_upload = |reply: &x11rb::protocol::xproto::GetImageReply| {
            // Colour only: the fourth byte is an unused pad in the root read.
            matches!(reply.depth, 24 | 32)
                && reply.data.len() == uploaded.len()
                && uploaded
                    .chunks_exact(4)
                    .zip(reply.data.chunks_exact(4))
                    .all(|(ours, live)| ours[..3] == live[..3])
        };
        for pause in [None, Some(Duration::from_millis(80))] {
            if let Some(pause) = pause {
                std::thread::sleep(pause);
            }
            let reply = conn
                .get_image(ImageFormat::Z_PIXMAP, root, 0, 0, PROBE_WIDTH, 1, !0u32)?
                .reply()?;
            if !matches_upload(&reply) {
                conn.free_gc(gc)?;
                return Ok(false);
            }
        }
        conn.free_gc(gc)?;
        Ok(true)
    })();
    // Destroy on every exit so a failed probe cannot leave a stray mapped
    // window at the origin.
    conn.destroy_window(win).ok();
    conn.flush().ok();
    probe
}

/// A composited tile: its bounds, the opaque pixels to upload, the tile-local
/// visible shape, and the backdrop they were blended over.
#[cfg(target_os = "linux")]
type X11CompositedTile = (
    X11TileBounds,
    Vec<u8>,
    Vec<x11rb::protocol::xproto::Rectangle>,
    Vec<u8>,
);

/// Compose every tile of a frame, or none of it.
#[cfg(target_os = "linux")]
fn composite_x11_tiles(
    now: Instant,
    tiles: &[X11PaintTile],
    fresh: &[Vec<u8>],
    backdrop: &X11BackdropCache,
) -> Option<Vec<X11CompositedTile>> {
    tiles
        .iter()
        .zip(fresh)
        .map(|(tile, fresh)| {
            let under = backdrop.resolve_backdrop(now, tile.bounds, fresh)?;
            let (bgra, shape) = composited_bgra_and_visible_shape(&tile.pixmap, &under)?;
            Some((tile.bounds, bgra, shape, under))
        })
        .collect()
}

/// Hide every overlay pixel. Used while a resync waits for the windows we
/// uncovered to repaint: the wait is only useful if we are not painting.
#[cfg(target_os = "linux")]
fn blank_x11_overlay_shape(
    conn: &impl x11rb::connection::Connection,
    target: &X11PaintTarget,
    checked_requests: bool,
) -> anyhow::Result<()> {
    use x11rb::protocol::shape::{ConnectionExt as ShapeConnectionExt, SK, SO};
    use x11rb::protocol::xproto::{ClipOrdering, ConnectionExt as XprotoConnectionExt};

    conn.unmap_window(target.win)?.check()?;
    target.mapped.set(false);
    target.full_shape.set(false);
    target.drawn.borrow_mut().clear();

    let cookie = conn.shape_rectangles(
        SO::SET,
        SK::BOUNDING,
        ClipOrdering::UNSORTED,
        target.win,
        0,
        0,
        &[],
    )?;
    if checked_requests {
        cookie.check()?;
    }
    conn.flush()?;
    Ok(())
}

/// Whether the rendered frame reached the X11 window. `Deferred` means the
/// overlay deliberately left the previous frame on screen because it could not
/// account for the pixels this one would cover; the caller must retry on the
/// next frame tick rather than treating the state as settled.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum X11PaintOutcome {
    Painted,
    Deferred,
}

#[cfg(target_os = "linux")]
fn paint_x11_tiles<C: x11rb::connection::Connection>(
    conn: &C,
    target: &X11PaintTarget,
    tiles: &[X11PaintTile],
    compositor_present: bool,
    checked_requests: bool,
    backdrop: &mut X11BackdropCache,
) -> anyhow::Result<X11PaintOutcome> {
    use x11rb::protocol::xproto::{ConnectionExt as XprotoConnectionExt, ImageFormat};

    // Phase A — decide, then read every root rect before any pixel is uploaded.
    // Under a compositing manager no root read is issued, no record is written
    // and the cache stays empty: that path is exactly what it was before.
    let now = Instant::now();
    let compositing_available = backdrop_compositing_enabled(compositor_present, backdrop);
    if compositing_available {
        // Retire stale save-unders before they can be consumed, not after.
        backdrop.prune(now);
    } else {
        backdrop.invalidate();
    }

    let mut payloads = Vec::with_capacity(tiles.len());
    let mut visible_shape = Vec::new();
    let mut saved = Vec::new();
    let mut composited = false;

    // Phase B — assemble the true backdrop per tile and blend, or hold the
    // previous frame until we can.
    if compositing_available && !tiles.is_empty() {
        if backdrop.resyncing(now) {
            // Nothing left describes what is under us. Stay invisible until the
            // windows we uncovered have answered their Expose; painting now
            // would recontaminate the region we are waiting on and bake our own
            // cursor into the first save-under.
            if backdrop.take_resync_blanking() {
                blank_x11_overlay_shape(conn, target, checked_requests)?;
            }
            return Ok(X11PaintOutcome::Deferred);
        }

        match read_root_backdrops(conn, target.root, tiles, backdrop)
            .and_then(|fresh| composite_x11_tiles(now, tiles, &fresh, backdrop))
        {
            Some(frame) => {
                composited = true;
                backdrop.note_composited_frame();
                for (bounds, bgra, mut tile_shape, under) in frame {
                    // Only the painted bounding box is ever consulted again, so
                    // that is all the frame keeps.
                    if let Some(bbox) = shape_bounding_box(&tile_shape) {
                        let width = usize::from(bounds.width);
                        saved.push(X11SavedBackdrop {
                            bounds: X11TileBounds {
                                x: bounds.x.saturating_add(bbox.0 as i16),
                                y: bounds.y.saturating_add(bbox.1 as i16),
                                width: (bbox.2 - bbox.0) as u16,
                                height: (bbox.3 - bbox.1) as u16,
                            },
                            under: crop_tile_pixels(&under, width, bbox),
                            uploaded: crop_tile_pixels(&bgra, width, bbox),
                        });
                    }
                    for rect in &mut tile_shape {
                        rect.x = rect.x.saturating_add(bounds.x);
                        rect.y = rect.y.saturating_add(bounds.y);
                    }
                    visible_shape.extend(tile_shape);
                    payloads.push((bounds, bgra));
                }
            }
            // Hold the previous frame rather than paint pixels no save-under
            // can explain: doing that once guarantees the next frame fails the
            // same way, which is how a single transient X11 error would
            // otherwise latch the cutoff look in for the session. Once the
            // failures persist, compositing is latched off deliberately and
            // this frame paints the cutoff tile after all.
            None if !backdrop.note_unbacked_frame() => {
                return Ok(X11PaintOutcome::Deferred);
            }
            None => {}
        }
    }

    if !composited {
        for tile in tiles {
            let (bgra, mut tile_shape) = bgra_and_visible_shape(&tile.pixmap, compositor_present);
            for rect in &mut tile_shape {
                rect.x = rect.x.saturating_add(tile.bounds.x);
                rect.y = rect.y.saturating_add(tile.bounds.y);
            }
            visible_shape.extend(tile_shape);
            payloads.push((tile.bounds, bgra));
        }
    }

    // Only an ARGB window can rely on alpha alone: without one, a fixed
    // full-window shape would show its opaque background everywhere.
    if compositor_present && !composited && target.depth == 32 {
        present_composited_x11_frame(conn, target, &payloads, checked_requests)?;
        return Ok(X11PaintOutcome::Painted);
    }

    // Without a compositing manager, pixels the cursor leaves keep our paint
    // until the window under them answers its Expose: the arrow a frame ago
    // stays on screen beside the new one, which is the moving arrow splitting
    // in two (CUA-3120). The frame on screen saved the desktop it covered, so
    // this frame paints that back over whatever it vacates before giving the
    // pixels up. The window underneath then repaints pixels that already look
    // right. Only the software-composited path has save-unders; a compositing
    // manager repaints vacated pixels from the windows' own buffers.
    let erase = if compositing_available && backdrop.enabled() && (composited || tiles.is_empty()) {
        backdrop.on_screen_frame()
    } else {
        None
    };
    let (erase_shape, erase_payloads): (&[x11rb::protocol::xproto::Rectangle], Vec<_>) = match erase
    {
        Some(frame) => (
            &frame.painted,
            frame
                .saved
                .iter()
                .map(|saved| (saved.bounds, opaque_bgrx(&saved.under, target.depth)))
                .collect(),
        ),
        None => (&[], Vec::new()),
    };

    // Phase C — upload into offscreen pixmaps. Nothing here is visible, so
    // the bulk of the frame's bytes can arrive in as many pieces as the
    // socket likes without any client seeing a partial frame.
    let mut erase_buffers = Vec::with_capacity(erase_payloads.len());
    let mut back_buffers = Vec::with_capacity(payloads.len());
    let presented = (|| -> anyhow::Result<()> {
        for (buffers, uploads) in [
            (&mut erase_buffers, &erase_payloads),
            (&mut back_buffers, &payloads),
        ] {
            for (bounds, bgra) in uploads {
                if bounds.width == 0 || bounds.height == 0 {
                    continue;
                }
                let pixmap = conn.generate_id()?;
                conn.create_pixmap(
                    target.depth,
                    pixmap,
                    target.win,
                    bounds.width,
                    bounds.height,
                )?;
                buffers.push((pixmap, *bounds));
                conn.put_image(
                    ImageFormat::Z_PIXMAP,
                    pixmap,
                    target.gc_id,
                    bounds.width,
                    bounds.height,
                    0,
                    0,
                    0,
                    target.depth,
                    bgra,
                )?;
            }
        }
        // Phase D — present it all at once.
        present_x11_frame(
            conn,
            target,
            X11Frame {
                erase_shape,
                erase: &erase_buffers,
                shape: &visible_shape,
                tiles: &back_buffers,
            },
            checked_requests,
        )
    })();
    for (pixmap, _) in erase_buffers.iter().chain(&back_buffers) {
        conn.free_pixmap(*pixmap).ok();
    }
    presented?;

    // Phase E — record what actually landed, after the flush succeeded. The
    // rects are exactly what we SET, so the contamination record is truthful. A
    // clearing paint (no tiles) records an empty frame, which vacates the frame
    // that was on screen without discarding its save-unders: the trail it left
    // is still there until its owners repaint it.
    if compositing_available && backdrop.enabled() && (composited || tiles.is_empty()) {
        backdrop.record_frame(Instant::now(), visible_shape, saved);
    }
    Ok(X11PaintOutcome::Painted)
}

/// Present one frame to a compositing manager (CUA-3120).
///
/// A compositing manager learns about a window's bounding shape and its
/// pixels through separate events, and some (picom among them) fetch the new
/// shape asynchronously. Reshaping the overlay every frame therefore lets a
/// composited frame pair one frame's shape with another frame's pixels, which
/// on screen is the moving arrow split into two pieces. With a compositing
/// manager the window's alpha already hides everything that is not cursor, so
/// the shape here stays fixed at the whole window and only pixels change: the
/// rects the last frame drew are cleared to transparent and the new tiles are
/// copied in, in one server grab, so the manager sees one damage event set
/// for one finished frame. The upload itself happens before the grab.
#[cfg(target_os = "linux")]
fn present_composited_x11_frame<C: x11rb::connection::Connection>(
    conn: &C,
    target: &X11PaintTarget,
    payloads: &[(X11TileBounds, Vec<u8>)],
    checked_requests: bool,
) -> anyhow::Result<()> {
    use x11rb::protocol::shape::{ConnectionExt as ShapeConnectionExt, SK, SO};
    use x11rb::protocol::xproto::{
        ClipOrdering, ConnectionExt as XprotoConnectionExt, ImageFormat, Rectangle,
    };

    let mut tiles = Vec::with_capacity(payloads.len());
    let result = (|| -> anyhow::Result<()> {
        for (bounds, bgra) in payloads {
            if bounds.width == 0 || bounds.height == 0 {
                continue;
            }
            let pixmap = conn.generate_id()?;
            conn.create_pixmap(
                target.depth,
                pixmap,
                target.win,
                bounds.width,
                bounds.height,
            )?;
            tiles.push((pixmap, *bounds));
            conn.put_image(
                ImageFormat::Z_PIXMAP,
                pixmap,
                target.gc_id,
                bounds.width,
                bounds.height,
                0,
                0,
                0,
                target.depth,
                bgra,
            )?;
        }

        let previous = std::mem::take(&mut *target.drawn.borrow_mut());
        let mut cookies = Vec::with_capacity(previous.len() + tiles.len() + 3);
        conn.grab_server()?;
        let queued = (|| -> anyhow::Result<()> {
            if !tiles.is_empty() && !target.full_shape.get() {
                // Covers any root size; the server clips it to the window.
                cookies.push(conn.shape_rectangles(
                    SO::SET,
                    SK::BOUNDING,
                    ClipOrdering::UNSORTED,
                    target.win,
                    0,
                    0,
                    &[Rectangle {
                        x: 0,
                        y: 0,
                        width: i16::MAX as u16,
                        height: i16::MAX as u16,
                    }],
                )?);
                target.full_shape.set(true);
            }
            if tiles.is_empty() {
                // Nothing to show: unmapped, an idle overlay costs the
                // manager nothing. A later map starts fully transparent.
                if target.mapped.get() {
                    cookies.push(conn.unmap_window(target.win)?);
                    target.mapped.set(false);
                }
                return Ok(());
            }
            if !target.mapped.get() {
                cookies.push(conn.map_window(target.win)?);
                target.mapped.set(true);
            }
            // The window background is pixel 0, fully transparent.
            for rect in &previous {
                cookies.push(conn.clear_area(
                    false,
                    target.win,
                    rect.x,
                    rect.y,
                    rect.width,
                    rect.height,
                )?);
            }
            for (pixmap, bounds) in &tiles {
                cookies.push(conn.copy_area(
                    *pixmap,
                    target.win,
                    target.gc_id,
                    0,
                    0,
                    bounds.x,
                    bounds.y,
                    bounds.width,
                    bounds.height,
                )?);
            }
            Ok(())
        })();
        conn.ungrab_server()?;
        conn.flush()?;
        queued?;
        *target.drawn.borrow_mut() = tiles.iter().map(|(_, bounds)| *bounds).collect();
        if checked_requests {
            for cookie in cookies {
                cookie.check()?;
            }
        }
        Ok(())
    })();
    for (pixmap, _) in &tiles {
        conn.free_pixmap(*pixmap).ok();
    }
    result
}

/// One frame for [`present_x11_frame`]: the pixmaps are uploaded already.
#[cfg(target_os = "linux")]
struct X11Frame<'a> {
    /// The visible shape of the frame on screen, and its save-unders, to paint
    /// back over the pixels this frame vacates. Empty to erase nothing.
    erase_shape: &'a [x11rb::protocol::xproto::Rectangle],
    erase: &'a [(u32, X11TileBounds)],
    /// This frame's visible shape and its tiles.
    shape: &'a [x11rb::protocol::xproto::Rectangle],
    tiles: &'a [(u32, X11TileBounds)],
}

/// Present one frame: erase what the last frame vacates, the new bounding
/// shape, the map state and every tile's pixels, as one unit no other client
/// can see part of.
///
/// The X server runs one client's requests at a time but switches clients
/// between them, so a compositor repainting, or a screen grab, could land
/// between the shape and the pixels and see the new outline filled with the
/// last frame. Everything here happens inside one server grab. The grab holds
/// only small requests (the pixels are already in pixmaps), all sent in the
/// same flush as the ungrab, so it lasts microseconds of server time and
/// never waits on us.
#[cfg(target_os = "linux")]
fn present_x11_frame<C: x11rb::connection::Connection>(
    conn: &C,
    target: &X11PaintTarget,
    frame: X11Frame<'_>,
    checked_requests: bool,
) -> anyhow::Result<()> {
    use x11rb::protocol::shape::{ConnectionExt as ShapeConnectionExt, SK, SO};
    use x11rb::protocol::xproto::{ClipOrdering, ConnectionExt as XprotoConnectionExt};

    let set_shape = |rects: &[x11rb::protocol::xproto::Rectangle]| {
        conn.shape_rectangles(
            SO::SET,
            SK::BOUNDING,
            ClipOrdering::UNSORTED,
            target.win,
            0,
            0,
            rects,
        )
    };
    let copy = |(pixmap, bounds): &(u32, X11TileBounds)| {
        conn.copy_area(
            *pixmap,
            target.win,
            target.gc_id,
            0,
            0,
            bounds.x,
            bounds.y,
            bounds.width,
            bounds.height,
        )
    };
    // This path reshapes every frame.
    target.full_shape.set(false);
    target.drawn.borrow_mut().clear();
    let erasing = !frame.erase.is_empty() && !frame.erase_shape.is_empty();
    let should_map = !frame.shape.is_empty();
    let mut cookies = Vec::with_capacity(frame.erase.len() + frame.tiles.len() + 4);
    conn.grab_server()?;
    let queued = (|| -> anyhow::Result<()> {
        // Output to a window is clipped to its bounding shape, so each shape
        // comes before the pixels it lets through: copying first would drop
        // the frontier a larger shape adds, and expose the window's zero
        // backing there instead.
        if erasing {
            // Old and new together: the save-unders cover the old frame, the
            // tiles cover the new one (and, outside its shape, carry the
            // resolved desktop too).
            let both: Vec<_> = frame
                .erase_shape
                .iter()
                .chain(frame.shape)
                .copied()
                .collect();
            cookies.push(set_shape(&both)?);
        } else {
            cookies.push(set_shape(frame.shape)?);
        }
        // Keep empty frames unmapped: some compositors capture a newly mapped
        // full-root window as black even when its bounding shape is empty.
        // Map before the copies, since an unmapped window need not retain
        // pixels, and unmap only after the erase painted the desktop back.
        if should_map && !target.mapped.get() {
            cookies.push(conn.map_window(target.win)?);
            target.mapped.set(true);
        }
        for buffer in frame.erase.iter().chain(frame.tiles) {
            cookies.push(copy(buffer)?);
        }
        if erasing {
            cookies.push(set_shape(frame.shape)?);
        }
        if !should_map && target.mapped.get() {
            cookies.push(conn.unmap_window(target.win)?);
            target.mapped.set(false);
        }
        Ok(())
    })();
    // Always release the grab, even when a request above failed to queue.
    conn.ungrab_server()?;
    conn.flush()?;
    queued?;
    // Checked only after the ungrab: a check is a round trip, and nothing may
    // wait on a reply while the server is grabbed.
    if checked_requests {
        for cookie in cookies {
            cookie.check()?;
        }
    }
    Ok(())
}

/// A save-under as pixels for this window: a root read pads the fourth byte
/// with zero, which a 32-bit window would take as fully transparent.
#[cfg(target_os = "linux")]
fn opaque_bgrx(pixels: &[u8], depth: u8) -> Vec<u8> {
    let mut out = pixels.to_vec();
    if depth == 32 {
        for pixel in out.chunks_exact_mut(4) {
            pixel[3] = 255;
        }
    }
    out
}

/// Software-composite a premultiplied cursor tile over the real backdrop under
/// it. Without a compositing manager the server never blends our alpha, so we
/// blend here and upload opaque pixels: translucent bloom and antialiased edges
/// survive instead of being quantized to XShape's one bit of visibility. The
/// visible region is still the α≠0 runs, exactly as on the compositing path —
/// at the shape boundary α≈0, so the blended pixel is the backdrop and the
/// 1-bit edge is invisible.
///
/// `backdrop` is a tile-sized row-major BGRX buffer as XGetImage returns it for
/// the root. Returns `None` when it does not match the tile so callers fail
/// closed onto the alpha-cutoff path rather than uploading a guess.
#[cfg(target_os = "linux")]
fn composited_bgra_and_visible_shape(
    pm: &tiny_skia::Pixmap,
    backdrop: &[u8],
) -> Option<(Vec<u8>, Vec<x11rb::protocol::xproto::Rectangle>)> {
    use x11rb::protocol::xproto::Rectangle;

    let width = pm.width() as usize;
    let height = pm.height() as usize;
    let src = pm.data();
    if backdrop.len() != src.len() || backdrop.len() != width * height * 4 {
        return None;
    }

    let mut bgra = Vec::with_capacity(src.len());
    let mut rectangles = Vec::new();

    for y in 0..height {
        let mut run_start = None;
        for x in 0..width {
            let offset = (y * width + x) * 4;
            let pixel = &src[offset..offset + 4];
            let under = &backdrop[offset..offset + 4];
            let alpha = pixel[3];
            let inverse = 255 - u32::from(alpha);
            // Premultiplied source over an opaque backdrop; the result is
            // opaque, so alpha carries no information the server has to blend.
            let over = |source: u8, back: u8| {
                source.saturating_add(((u32::from(back) * inverse + 127) / 255) as u8)
            };
            bgra.extend_from_slice(&[
                over(pixel[2], under[0]),
                over(pixel[1], under[1]),
                over(pixel[0], under[2]),
                255,
            ]);

            if alpha != 0 {
                run_start.get_or_insert(x);
            } else if let Some(start) = run_start.take() {
                rectangles.push(Rectangle {
                    x: start as i16,
                    y: y as i16,
                    width: (x - start) as u16,
                    height: 1,
                });
            }
        }
        if let Some(start) = run_start {
            rectangles.push(Rectangle {
                x: start as i16,
                y: y as i16,
                width: (width - start) as u16,
                height: 1,
            });
        }
    }

    Some((bgra, rectangles))
}

#[cfg(target_os = "linux")]
fn bgra_and_visible_shape(
    pm: &tiny_skia::Pixmap,
    compositor_present: bool,
) -> (Vec<u8>, Vec<x11rb::protocol::xproto::Rectangle>) {
    use x11rb::protocol::xproto::Rectangle;

    let width = pm.width() as usize;
    let height = pm.height() as usize;
    let src = pm.data();
    let mut bgra = Vec::with_capacity(src.len());
    let mut rectangles = Vec::new();

    for y in 0..height {
        let mut run_start = None;
        for x in 0..width {
            let offset = (y * width + x) * 4;
            let pixel = &src[offset..offset + 4];
            let alpha = pixel[3];
            let visible = if compositor_present {
                alpha != 0
            } else {
                // XShape has binary visibility and cannot reproduce the
                // translucent bloom without a compositor. Drop low-alpha
                // bloom pixels, then make retained premultiplied pixels opaque
                // so they do not appear as a dark disk on bare X11.
                alpha >= NONCOMPOSITED_ALPHA_CUTOFF
            };

            if compositor_present || !visible {
                bgra.extend_from_slice(&[pixel[2], pixel[1], pixel[0], alpha]);
            } else {
                let unpremultiply = |channel: u8| {
                    (((channel as u32 * 255) + (alpha as u32 / 2)) / alpha as u32).min(255) as u8
                };
                bgra.extend_from_slice(&[
                    unpremultiply(pixel[2]),
                    unpremultiply(pixel[1]),
                    unpremultiply(pixel[0]),
                    255,
                ]);
            }

            if visible {
                run_start.get_or_insert(x);
            } else if let Some(start) = run_start.take() {
                rectangles.push(Rectangle {
                    x: start as i16,
                    y: y as i16,
                    width: (x - start) as u16,
                    height: 1,
                });
            }
        }
        if let Some(start) = run_start {
            rectangles.push(Rectangle {
                x: start as i16,
                y: y as i16,
                width: (width - start) as u16,
                height: 1,
            });
        }
    }

    (bgra, rectangles)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// A human-origin session (a Cua Spaces viewer's relayed input) never
    /// reaches the X11, layer-shell or shell-helper renderers, including the
    /// Wayland glide; an agent's session does. The rule itself lives in
    /// `cua_driver_core::agent_cursor`.
    #[test]
    fn human_origin_sessions_draw_no_agent_cursor() {
        use cua_driver_core::agent_cursor::{set_input_origin, InputOrigin};
        let human = "overlay-test-human-origin-session";
        assert!(draws_cursor(human));
        set_input_origin(human, InputOrigin::Human);
        assert!(!draws_cursor(human));
        assert!(!try_send_command_for(
            human.to_owned(),
            OverlayCommand::SetEnabled(true)
        ));
        assert!(draws_cursor("overlay-test-agent-session"));
        assert!(!draws_cursor(""));
        set_input_origin(human, InputOrigin::Agent);
        assert!(draws_cursor(human));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wayland_arrival_wait_is_bounded_above_the_glide() {
        use super::wayland_arrival_budget;
        assert_eq!(wayland_arrival_budget(0.0), Duration::from_secs(3));
        assert_eq!(wayland_arrival_budget(400.0), Duration::from_millis(3_400));
        // Hostile motion settings cannot turn the wait into a stall.
        assert_eq!(
            wayland_arrival_budget(f64::INFINITY),
            Duration::from_secs(3)
        );
        assert_eq!(wayland_arrival_budget(1.0e12), Duration::from_secs(8));
        assert_eq!(wayland_arrival_budget(-5.0), Duration::from_secs(3));
    }

    fn drain_x11_test_events(conn: &impl x11rb::connection::Connection) -> anyhow::Result<()> {
        while conn.poll_for_event()?.is_some() {}
        Ok(())
    }

    fn assert_x11_button_press_target(
        conn: &impl x11rb::connection::Connection,
        root: u32,
        expected_window: u32,
    ) -> anyhow::Result<()> {
        use x11rb::protocol::xproto::{
            BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, MOTION_NOTIFY_EVENT,
        };
        use x11rb::protocol::xtest::ConnectionExt as XtestConnectionExt;

        drain_x11_test_events(conn)?;
        conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, x11rb::CURRENT_TIME, root, 50, 50, 0)?
            .check()?;
        conn.xtest_fake_input(BUTTON_PRESS_EVENT, 1, x11rb::CURRENT_TIME, root, 0, 0, 0)?
            .check()?;
        conn.xtest_fake_input(BUTTON_RELEASE_EVENT, 1, x11rb::CURRENT_TIME, root, 0, 0, 0)?
            .check()?;
        conn.flush()?;

        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            if let Some(event) = conn.poll_for_event()? {
                if let x11rb::protocol::Event::ButtonPress(button) = event {
                    anyhow::ensure!(
                        button.event == expected_window,
                        "button press reached window {} instead of expected window {}",
                        button.event,
                        expected_window
                    );
                    return Ok(());
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        anyhow::bail!("timed out waiting for an X11 button press")
    }

    #[test]
    #[ignore = "requires a live X11 server with XTEST, Shape, and RandR (run under xvfb-run or XWayland)"]
    fn x11_overlay_owner_stays_click_through_across_cursor_lifecycle_and_randr(
    ) -> anyhow::Result<()> {
        use x11rb::connection::Connection;
        use x11rb::protocol::randr::ConnectionExt as RandrConnectionExt;
        use x11rb::protocol::shape::{ConnectionExt as ShapeConnectionExt, SK};
        use x11rb::protocol::xproto::{
            AtomEnum, ConnectionExt as XprotoConnectionExt, CreateWindowAux, EventMask,
            ImageFormat, MapState, Window, WindowClass,
        };

        fn find_named_window(
            conn: &impl Connection,
            root: Window,
            expected_name: &[u8],
        ) -> anyhow::Result<Window> {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                for window in conn.query_tree(root)?.reply()?.children {
                    // A child can be destroyed between the tree query and this
                    // read (the overlay's startup readback probe is one), so a
                    // failed read is skipped, not fatal.
                    let Ok(name) = conn
                        .get_property(
                            false,
                            window,
                            AtomEnum::WM_NAME,
                            AtomEnum::STRING,
                            0,
                            u32::MAX,
                        )?
                        .reply()
                    else {
                        continue;
                    };
                    if name.value == expected_name {
                        return Ok(window);
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            anyhow::bail!(
                "timed out waiting for X11 window {}",
                String::from_utf8_lossy(expected_name)
            )
        }

        fn wait_for_bounding_shape(
            conn: &impl Connection,
            overlay: Window,
            should_be_empty: bool,
            phase: &str,
        ) -> anyhow::Result<()> {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                let shape = conn.shape_get_rectangles(overlay, SK::BOUNDING)?.reply()?;
                let attributes = conn.get_window_attributes(overlay)?.reply()?;
                let expected_map_state = if should_be_empty {
                    MapState::UNMAPPED
                } else {
                    MapState::VIEWABLE
                };
                if shape.rectangles.is_empty() == should_be_empty
                    && attributes.map_state == expected_map_state
                {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            anyhow::bail!("overlay bounding shape did not settle during {phase}")
        }

        fn assert_click_through(
            conn: &impl Connection,
            root: Window,
            overlay: Window,
            target: Window,
            phase: &str,
            expected_map_state: MapState,
        ) -> anyhow::Result<()> {
            let attributes = conn.get_window_attributes(overlay)?.reply()?;
            anyhow::ensure!(
                attributes.map_state == expected_map_state,
                "unexpected overlay map state during {phase}: {:?}",
                attributes.map_state
            );
            let input = conn.shape_get_rectangles(overlay, SK::INPUT)?.reply()?;
            anyhow::ensure!(
                input.rectangles.is_empty(),
                "overlay exposed {} ShapeInput rectangles during {phase}",
                input.rectangles.len()
            );
            assert_x11_button_press_target(conn, root, target).map_err(|error| {
                anyhow::anyhow!("click delivery failed during {phase}: {error}")
            })?;
            eprintln!(
                "{phase}: ShapeInput rectangles={}, click_target={target}",
                input.rectangles.len()
            );
            Ok(())
        }

        fn wait_for_cursor_move_from(x: f64, y: f64, phase: &str) -> anyhow::Result<()> {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                let position = current_position_for("default").expect("placed cursor");
                if (position.0 - x).hypot(position.1 - y) > 32.0 {
                    eprintln!(
                        "{phase}: cursor moved from ({x}, {y}) to ({}, {})",
                        position.0, position.1
                    );
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let position = current_position_for("default").expect("placed cursor");
            anyhow::bail!(
                "cursor position remained ({}, {}) near ({x}, {y}) during {phase}",
                position.0,
                position.1
            )
        }

        let (conn, screen_num) = x11rb::connect(None)?;
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let root_depth = screen.root_depth;
        let root_visual = screen.root_visual;
        let initial_width = screen.width_in_pixels;
        let initial_height = screen.height_in_pixels;
        let initial_mm_width = screen.width_in_millimeters;
        let initial_mm_height = screen.height_in_millimeters;

        let target = conn.generate_id()?;
        conn.create_window(
            root_depth,
            target,
            root,
            0,
            0,
            400,
            400,
            0,
            WindowClass::INPUT_OUTPUT,
            root_visual,
            &CreateWindowAux::new()
                .background_pixel(0x33cc66)
                .event_mask(EventMask::BUTTON_PRESS),
        )?
        .check()?;
        conn.map_window(target)?.check()?;
        conn.flush()?;

        let desktop_before = conn
            .get_image(ImageFormat::Z_PIXMAP, root, 0, 0, 32, 32, u32::MAX)?
            .reply()?
            .data;
        anyhow::ensure!(
            desktop_before.iter().any(|byte| *byte != 0),
            "fixture desktop must not be black"
        );

        let cursor_id = "issue-1819-live-shape-probe";
        let cfg = CursorConfig {
            cursor_id: cursor_id.to_owned(),
            ..CursorConfig::default()
        };
        init(cfg);
        run_on_thread();

        let title = format!("Cua.AgentCursorOverlay.{cursor_id}");
        let overlay = find_named_window(&conn, root, title.as_bytes())?;
        wait_for_bounding_shape(&conn, overlay, true, "daemon startup")?;
        let desktop_after = conn
            .get_image(ImageFormat::Z_PIXMAP, root, 0, 0, 32, 32, u32::MAX)?
            .reply()?
            .data;
        assert_eq!(
            desktop_after, desktop_before,
            "idle overlay changed root capture pixels"
        );
        assert_click_through(
            &conn,
            root,
            overlay,
            target,
            "daemon startup",
            MapState::UNMAPPED,
        )?;

        send_command(OverlayCommand::SetEnabled(true));
        send_command(OverlayCommand::SnapTo {
            x: 160.0,
            y: 160.0,
            heading_radians: None,
        });
        wait_for_bounding_shape(&conn, overlay, false, "cursor show")?;
        assert_click_through(
            &conn,
            root,
            overlay,
            target,
            "cursor show",
            MapState::VIEWABLE,
        )?;

        send_command(OverlayCommand::MoveTo {
            x: 240.0,
            y: 240.0,
            end_heading_radians: std::f64::consts::FRAC_PI_4,
            target: None,
        });
        wait_for_cursor_move_from(160.0, 160.0, "cursor move")?;
        wait_for_bounding_shape(&conn, overlay, false, "cursor move")?;
        assert_click_through(
            &conn,
            root,
            overlay,
            target,
            "cursor move",
            MapState::VIEWABLE,
        )?;

        send_command(OverlayCommand::SetEnabled(false));
        wait_for_bounding_shape(&conn, overlay, true, "cursor hide")?;
        assert_click_through(
            &conn,
            root,
            overlay,
            target,
            "cursor hide",
            MapState::UNMAPPED,
        )?;

        send_command(OverlayCommand::SetEnabled(true));
        send_command(OverlayCommand::SnapTo {
            x: 160.0,
            y: 160.0,
            heading_radians: None,
        });
        wait_for_bounding_shape(&conn, overlay, false, "cursor reshow")?;

        let repairs_before = X11_RANDR_REPAIR_COUNT.load(std::sync::atomic::Ordering::SeqCst);
        conn.randr_set_screen_size(
            root,
            initial_width,
            initial_height,
            u32::from(initial_mm_width).saturating_add(1),
            u32::from(initial_mm_height).saturating_add(1),
        )?
        .check()?;
        conn.flush()?;

        let deadline = Instant::now() + Duration::from_secs(3);
        let repairs_after = loop {
            let repairs = X11_RANDR_REPAIR_COUNT.load(std::sync::atomic::Ordering::SeqCst);
            if repairs > repairs_before {
                break repairs;
            }
            if Instant::now() >= deadline {
                anyhow::bail!("overlay owner did not repair after the RandR configuration event");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let geometry = conn.get_geometry(overlay)?.reply()?;
        anyhow::ensure!(
            geometry.width == initial_width && geometry.height == initial_height,
            "overlay geometry became {}x{} after same-size RandR repair",
            geometry.width,
            geometry.height
        );
        eprintln!(
            "RandR repair: count={repairs_after}, overlay_geometry={}x{}",
            geometry.width, geometry.height
        );
        wait_for_bounding_shape(&conn, overlay, false, "RandR repair")?;
        assert_click_through(
            &conn,
            root,
            overlay,
            target,
            "RandR repair",
            MapState::VIEWABLE,
        )?;

        // Hidden, the owner parks with no maintenance deadline; the RandR
        // event on its X socket alone must wake it for the repair.
        send_command(OverlayCommand::SetEnabled(false));
        wait_for_bounding_shape(&conn, overlay, true, "parked hide")?;
        std::thread::sleep(Duration::from_millis(200));
        let repairs_before = X11_RANDR_REPAIR_COUNT.load(std::sync::atomic::Ordering::SeqCst);
        conn.randr_set_screen_size(
            root,
            initial_width,
            initial_height,
            u32::from(initial_mm_width).saturating_add(2),
            u32::from(initial_mm_height).saturating_add(2),
        )?
        .check()?;
        conn.flush()?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while X11_RANDR_REPAIR_COUNT.load(std::sync::atomic::Ordering::SeqCst) <= repairs_before {
            anyhow::ensure!(
                Instant::now() < deadline,
                "a parked overlay owner did not repair after the RandR configuration event"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_click_through(
            &conn,
            root,
            overlay,
            target,
            "parked RandR repair",
            MapState::UNMAPPED,
        )?;
        Ok(())
    }

    /// D-WL5: a desktop capture taken while the cursor and its session pill
    /// rest over a control must not contain them, while the screen (and any
    /// external capture) keeps showing them before and after.
    #[test]
    #[ignore = "requires a live X11 server (run under xvfb-run)"]
    fn x11_desktop_capture_hides_the_resting_overlay_and_restores_it() -> anyhow::Result<()> {
        assert_x11_capture_excludes_resting_overlay(
            "d-wl5-capture-exclusion-probe",
            (0, 0),
            &[("desktop", |_, _| {
                let (png, report) = cursor_overlay::capture_exclusion::capture_excluding_overlays(
                    &crate::overlay_capture::OverlayExcluder,
                    |hidden| {
                        let png = crate::capture::screenshot_display_bytes()?;
                        Ok::<_, anyhow::Error>(crate::overlay_capture::verify_hidden_capture(
                            png, hidden,
                        ))
                    },
                )?;
                Ok((png, report))
            })],
        )
    }

    /// #5945: X11 window and root-region captures at a non-zero origin exclude
    /// the resting agent cursor overlay, report `excluded`, and restore it.
    #[test]
    #[ignore = "requires a live X11 server (run under xvfb-run)"]
    fn x11_window_capture_hides_the_resting_overlay_and_restores_it() -> anyhow::Result<()> {
        assert_x11_capture_excludes_resting_overlay(
            "window-capture-exclusion-probe",
            (40, 30),
            &[
                ("window", |target, _| {
                    let (image, report) =
                        crate::capture::screenshot_window_image_with_overlay_report(u64::from(
                            target,
                        ))?;
                    Ok((image.into_png()?, report))
                }),
                ("root_region", |_, (ox, oy)| {
                    crate::capture::screenshot_root_region_png_with_overlay_report(
                        i32::from(ox),
                        i32::from(oy),
                        480,
                        360,
                    )
                }),
            ],
        )
    }

    type X11CaptureProbe = fn(
        u32,
        (i16, i16),
    ) -> anyhow::Result<(
        Vec<u8>,
        cursor_overlay::capture_exclusion::AgentOverlayCapture,
    )>;

    fn assert_x11_capture_excludes_resting_overlay(
        cursor_id: &str,
        target_origin: (i16, i16),
        captures: &[(&str, X11CaptureProbe)],
    ) -> anyhow::Result<()> {
        use cursor_overlay::capture_exclusion::AgentOverlayCaptureStatus;
        use x11rb::connection::Connection;
        use x11rb::protocol::shape::{ConnectionExt as ShapeConnectionExt, SK};
        use x11rb::protocol::xproto::{
            AtomEnum, ConnectionExt as XprotoConnectionExt, CreateWindowAux, ImageFormat, Window,
            WindowClass,
        };

        const BACKGROUND: u32 = 0x00c8_c8c8;
        const PROBE: (i16, i16, u16, u16) = (120, 120, 240, 120);

        fn find_named_window(
            conn: &impl Connection,
            root: Window,
            expected_name: &[u8],
        ) -> anyhow::Result<Window> {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                for window in conn.query_tree(root)?.reply()?.children {
                    // A child can be destroyed between the tree query and this
                    // read (the overlay's startup readback probe is one), so a
                    // failed read is skipped, not fatal.
                    let Ok(name) = conn
                        .get_property(
                            false,
                            window,
                            AtomEnum::WM_NAME,
                            AtomEnum::STRING,
                            0,
                            u32::MAX,
                        )?
                        .reply()
                    else {
                        continue;
                    };
                    if name.value == expected_name {
                        return Ok(window);
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            anyhow::bail!("timed out waiting for the overlay window")
        }

        fn wait_for_shape(
            conn: &impl Connection,
            overlay: Window,
            phase: &str,
        ) -> anyhow::Result<()> {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if !conn
                    .shape_get_rectangles(overlay, SK::BOUNDING)?
                    .reply()?
                    .rectangles
                    .is_empty()
                {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            anyhow::bail!("overlay bounding shape stayed empty during {phase}")
        }

        /// Pixels in the probe rect of a root-sized BGRX/RGBA buffer that are
        /// not the target window's background.
        fn foreign_pixels(pixel: impl Fn(usize, usize) -> [u8; 3]) -> usize {
            let (x0, y0, w, h) = PROBE;
            let mut count = 0;
            for y in y0 as usize..y0 as usize + h as usize {
                for x in x0 as usize..x0 as usize + w as usize {
                    if pixel(x, y) != [0xc8, 0xc8, 0xc8] {
                        count += 1;
                    }
                }
            }
            count
        }

        fn live_foreign_pixels(conn: &impl Connection, root: Window) -> anyhow::Result<usize> {
            let (x0, y0, w, h) = PROBE;
            let image = conn
                .get_image(ImageFormat::Z_PIXMAP, root, x0, y0, w, h, !0u32)?
                .reply()?;
            let stride = usize::from(w) * 4;
            Ok(foreign_pixels(|x, y| {
                let offset = (y - y0 as usize) * stride + (x - x0 as usize) * 4;
                let bgrx = &image.data[offset..offset + 3];
                [bgrx[2], bgrx[1], bgrx[0]]
            }))
        }

        let (conn, screen_num) = x11rb::connect(None)?;
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let target = conn.generate_id()?;
        conn.create_window(
            screen.root_depth,
            target,
            root,
            target_origin.0,
            target_origin.1,
            480,
            360,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new()
                .background_pixel(BACKGROUND)
                .override_redirect(1u32),
        )?
        .check()?;
        conn.map_window(target)?.check()?;
        conn.flush()?;
        anyhow::ensure!(
            live_foreign_pixels(&conn, root)? == 0,
            "the probe rect is not a solid target background before the cursor shows"
        );

        init(CursorConfig {
            cursor_id: cursor_id.to_owned(),
            ..CursorConfig::default()
        });
        run_on_thread();
        let overlay = find_named_window(
            &conn,
            root,
            format!("Cua.AgentCursorOverlay.{cursor_id}").as_bytes(),
        )?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while !crate::overlay::x11_overlay_live() {
            anyhow::ensure!(Instant::now() < deadline, "overlay loop never went live");
            std::thread::sleep(Duration::from_millis(10));
        }

        send_command(OverlayCommand::SetEnabled(true));
        send_command(OverlayCommand::SetSessionLabel(
            "ga-r5-window-772012bf".into(),
        ));
        send_command(OverlayCommand::SnapTo {
            x: 200.0,
            y: 160.0,
            heading_radians: None,
        });
        wait_for_shape(&conn, overlay, "cursor show")?;
        // Let the arrival and the pill settle into their resting frame.
        std::thread::sleep(Duration::from_millis(400));
        let (ox, oy) = (
            usize::try_from(target_origin.0)?,
            usize::try_from(target_origin.1)?,
        );
        for &(label, capture) in captures {
            conn.configure_window(
                overlay,
                &x11rb::protocol::xproto::ConfigureWindowAux::new()
                    .stack_mode(x11rb::protocol::xproto::StackMode::ABOVE),
            )?;
            conn.flush()?;
            let visible_before = live_foreign_pixels(&conn, root)?;
            anyhow::ensure!(
                visible_before >= 50,
                "the resting cursor and pill are not visible on screen before {label} ({visible_before} pixels)"
            );

            let (png, report) = capture(target, target_origin)?;
            anyhow::ensure!(
                report.status == AgentOverlayCaptureStatus::Excluded,
                "{label} capture did not exclude the overlay: {report:?}"
            );
            let image = image::load_from_memory(&png)?.to_rgba8();
            let in_capture = foreign_pixels(|x, y| {
                let [r, g, b, _] = image.get_pixel((x - ox) as u32, (y - oy) as u32).0;
                [r, g, b]
            });
            eprintln!(
                "label={label} visible_before={visible_before} in_capture={in_capture} report={report:?}"
            );
            anyhow::ensure!(
                in_capture == 0,
                "{label} capture still contains {in_capture} overlay pixels over the target"
            );

            wait_for_shape(&conn, overlay, "restore after capture")?;
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let visible_after = live_foreign_pixels(&conn, root)?;
                if visible_after >= 50 {
                    eprintln!("label={label} visible_after={visible_after}");
                    break;
                }
                anyhow::ensure!(
                    Instant::now() < deadline,
                    "the cursor did not come back after {label} capture ({visible_after} pixels)"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        Ok(())
    }

    /// CUA-3120: with no compositing manager, what another client reads off
    /// the screen (a screen grab, a recording) must always be one whole frame.
    /// The window under the overlay here never answers Expose, the worst case
    /// of a busy app, so any pixel the cursor leaves shows our old paint unless
    /// the overlay erases it itself; and a read landing between a frame's
    /// shape and its pixels would see the new outline holding the last frame.
    /// Either one is the moving arrow splitting in two. Each frame is one
    /// solid square in a colour that alternates per frame, so every read must
    /// show exactly one whole square in exactly one of the two colours.
    #[test]
    #[ignore = "requires a live X11 server (run under xvfb-run)"]
    fn x11_overlay_frames_are_never_seen_half_presented() -> anyhow::Result<()> {
        assert_x11_frames_are_never_seen_half_presented(false)
    }

    /// The same under a compositing manager (CI runs it under picom). A
    /// manager tracks the window's shape and pixels through separate events,
    /// so reshaping every frame let a composited frame pair one frame's shape
    /// with another's pixels: the split arrow recorded on XFCE with picom.
    #[test]
    #[ignore = "requires a live X11 server with a compositing manager (run under xvfb-run with picom)"]
    fn x11_overlay_frames_are_never_composited_half_presented() -> anyhow::Result<()> {
        let (conn, screen_num) = x11rb::connect(None)?;
        if !x11_compositor_present(&conn, screen_num) {
            anyhow::bail!("no compositing manager owns _NET_WM_CM_S{screen_num}");
        }
        drop(conn);
        assert_x11_frames_are_never_seen_half_presented(true)
    }

    /// #6415: a compositing manager that starts after the overlay (xfwm4 in
    /// the Linux image claims `_NET_WM_CM_S0` a few hundred ms after
    /// cua-spacesd's overlay is up) must not leave a resting cursor holding
    /// the pixels that were under it. The desktop under the cursor turns from
    /// red to blue once the manager is running; nothing red may remain around
    /// the cursor on screen.
    #[test]
    #[ignore = "requires a live X11 server without a compositing manager and picom on PATH (run under xvfb-run)"]
    fn x11_overlay_follows_a_compositor_that_starts_after_it() -> anyhow::Result<()> {
        use x11rb::connection::Connection;
        use x11rb::protocol::shape::{ConnectionExt as ShapeConnectionExt, SK};
        use x11rb::protocol::xproto::{
            AtomEnum, ConnectionExt as XprotoConnectionExt, CreateGCAux, CreateWindowAux,
            ImageFormat, Rectangle, WindowClass,
        };

        const AREA: u16 = 480;
        const CURSOR: (i16, i16) = (200, 200);
        const PROBE_HALF: i16 = 40;
        const RED: u32 = 0x00ff_0000;
        const BLUE: u32 = 0x0000_00ff;

        struct Picom(std::process::Child);
        impl Drop for Picom {
            fn drop(&mut self) {
                self.0.kill().ok();
                self.0.wait().ok();
            }
        }

        let (conn, screen_num) = x11rb::connect(None)?;
        anyhow::ensure!(
            !x11_compositor_present(&conn, screen_num),
            "this test needs a display with no compositing manager yet"
        );
        let screen = conn.setup().roots[screen_num].clone();
        let root = screen.root;

        // A desktop window with no background, so the server never repaints
        // it on its own: only the fills below change its pixels.
        let desktop = conn.generate_id()?;
        conn.create_window(
            screen.root_depth,
            desktop,
            root,
            0,
            0,
            AREA,
            AREA,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new()
                .background_pixmap(x11rb::NONE)
                .override_redirect(1),
        )?
        .check()?;
        conn.map_window(desktop)?.check()?;
        let fill = |pixel: u32| -> anyhow::Result<()> {
            let gc = conn.generate_id()?;
            conn.create_gc(gc, desktop, &CreateGCAux::new().foreground(pixel))?
                .check()?;
            conn.poly_fill_rectangle(
                desktop,
                gc,
                &[Rectangle {
                    x: 0,
                    y: 0,
                    width: AREA,
                    height: AREA,
                }],
            )?
            .check()?;
            conn.free_gc(gc)?;
            conn.flush()?;
            Ok(())
        };
        // Reddish/bluish pixel counts in the probe box around the cursor. A
        // stale save-under is the old red blended under the cursor's bloom,
        // so it is reddish rather than exactly red.
        let probe = || -> anyhow::Result<(usize, usize, usize)> {
            let image = conn
                .get_image(
                    ImageFormat::Z_PIXMAP,
                    root,
                    CURSOR.0 - PROBE_HALF,
                    CURSOR.1 - PROBE_HALF,
                    (2 * PROBE_HALF) as u16,
                    (2 * PROBE_HALF) as u16,
                    !0,
                )?
                .reply()?;
            let (mut red, mut blue, mut other) = (0, 0, 0);
            for px in image.data.chunks_exact(4) {
                let (r, g, b) = (px[2], px[1], px[0]);
                if r > 180 && g < 80 && b < 80 {
                    red += 1;
                } else if b > 180 && r < 80 && g < 80 {
                    blue += 1;
                } else {
                    other += 1;
                }
            }
            Ok((red, blue, other))
        };
        fill(RED)?;

        let cursor_id = "cua-6415-late-compositor-probe";
        init(CursorConfig {
            cursor_id: cursor_id.to_owned(),
            ..CursorConfig::default()
        });
        run_on_thread();
        let title = format!("Cua.AgentCursorOverlay.{cursor_id}");
        let find_overlay = || -> anyhow::Result<Option<u32>> {
            for window in conn.query_tree(root)?.reply()?.children {
                let Ok(cookie) = conn.get_property(
                    false,
                    window,
                    AtomEnum::WM_NAME,
                    AtomEnum::STRING,
                    0,
                    u32::MAX,
                ) else {
                    continue;
                };
                // Windows can vanish between the tree query and this read.
                if cookie
                    .reply()
                    .is_ok_and(|name| name.value == title.as_bytes())
                {
                    return Ok(Some(window));
                }
            }
            Ok(None)
        };
        let wait_for_painted_overlay = |phase: &str| -> anyhow::Result<()> {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(overlay) = find_overlay()? {
                    if conn
                        .shape_get_rectangles(overlay, SK::BOUNDING)
                        .ok()
                        .and_then(|cookie| cookie.reply().ok())
                        .is_some_and(|shape| !shape.rectangles.is_empty())
                    {
                        return Ok(());
                    }
                }
                anyhow::ensure!(
                    Instant::now() < deadline,
                    "the overlay never painted during {phase}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        };

        send_command(OverlayCommand::SetEnabled(true));
        send_command(OverlayCommand::SnapTo {
            x: f64::from(CURSOR.0),
            y: f64::from(CURSOR.1),
            heading_radians: None,
        });
        wait_for_painted_overlay("the bare-X11 show")?;
        std::thread::sleep(Duration::from_millis(400));

        let _picom = Picom(
            std::process::Command::new("picom")
                .args(["--backend", "xrender"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map_err(|e| anyhow::anyhow!("cannot start picom: {e}"))?,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !x11_compositor_present(&conn, screen_num) {
            anyhow::ensure!(
                Instant::now() < deadline,
                "picom never claimed _NET_WM_CM_S{screen_num}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        // The overlay samples the compositor once a second, then blanks for
        // its resync grace before painting again.
        std::thread::sleep(X11_COMPOSITOR_POLL_INTERVAL + Duration::from_millis(500));
        wait_for_painted_overlay("the compositor's arrival")?;
        std::thread::sleep(Duration::from_millis(300));

        // The page under the resting cursor changes, as a navigation does.
        fill(BLUE)?;
        std::thread::sleep(Duration::from_millis(1500));
        let (red, blue, other) = probe()?;
        eprintln!("around the cursor: red={red} blue={blue} other={other}");
        anyhow::ensure!(
            other > 0,
            "the cursor is not on screen around {CURSOR:?} after the compositor started"
        );
        anyhow::ensure!(blue > 0, "the new desktop never reached the screen");
        anyhow::ensure!(
            red == 0,
            "{red} pixels around the resting cursor still show the old desktop"
        );
        Ok(())
    }

    fn assert_x11_frames_are_never_seen_half_presented(
        with_compositor: bool,
    ) -> anyhow::Result<()> {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::{
            ConnectionExt as XprotoConnectionExt, CreateGCAux, CreateWindowAux, ImageFormat,
            WindowClass,
        };
        use x11rb::wrapper::ConnectionExt as _;

        const AREA: u16 = 480;
        const SIDE: u16 = 160;
        // A compositing manager presents far faster than the software path
        // (no root reads), so it runs longer to be read as often.
        let frames: usize = if with_compositor { 6000 } else { 600 };
        let (conn, screen_num) = x11rb::connect(None)?;
        let screen = conn.setup().roots[screen_num].clone();
        let root = screen.root;

        // A white window under the overlay that never repaints: with no
        // background the server leaves whatever was on screen when an area
        // is exposed, and nothing here answers the Expose.
        let desktop = conn.generate_id()?;
        conn.create_window(
            screen.root_depth,
            desktop,
            root,
            0,
            0,
            AREA,
            AREA,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new()
                .background_pixmap(x11rb::NONE)
                .override_redirect(1),
        )?
        .check()?;
        conn.map_window(desktop)?.check()?;
        let white = conn.generate_id()?;
        conn.create_gc(
            white,
            desktop,
            &CreateGCAux::new().foreground(screen.white_pixel),
        )?
        .check()?;
        conn.poly_fill_rectangle(
            desktop,
            white,
            &[x11rb::protocol::xproto::Rectangle {
                x: 0,
                y: 0,
                width: AREA,
                height: AREA,
            }],
        )?
        .check()?;
        // The overlay exactly as `run_overlay_thread` makes it: ARGB under a
        // compositing manager, the root visual without one.
        let (visual, depth, colormap) = if with_compositor {
            let (visual, depth, _) =
                find_argb_visual(&conn, &screen).expect("a 32-bit TrueColor visual");
            let colormap = conn.generate_id()?;
            conn.create_colormap(
                x11rb::protocol::xproto::ColormapAlloc::NONE,
                colormap,
                root,
                visual,
            )?
            .check()?;
            (visual, depth, colormap)
        } else {
            (
                screen.root_visual,
                screen.root_depth,
                screen.default_colormap,
            )
        };
        let win = conn.generate_id()?;
        conn.create_window(
            depth,
            win,
            root,
            0,
            0,
            AREA,
            AREA,
            0,
            WindowClass::INPUT_OUTPUT,
            visual,
            &CreateWindowAux::new()
                .background_pixel(0)
                .border_pixel(0)
                .colormap(colormap)
                .override_redirect(1),
        )?
        .check()?;
        prepare_x11_overlay_with_empty_input(&conn, win)?;
        let gc_id = conn.generate_id()?;
        conn.create_gc(gc_id, win, &CreateGCAux::new())?.check()?;
        let target = X11PaintTarget {
            win,
            root,
            depth,
            gc_id,
            mapped: std::cell::Cell::new(false),
            full_shape: std::cell::Cell::new(false),
            drawn: std::cell::RefCell::new(Vec::new()),
        };
        conn.sync()?;
        // A compositing manager shows a newly mapped window only once it has
        // painted it. Until then the root shows through, and picom 12.5 paints
        // a root with no wallpaper black, so the first read can be all black
        // before the overlay has drawn anything. Start reading once the white
        // desktop is on screen, so every read is of the overlay's frames.
        let deadline = Instant::now() + Duration::from_secs(3);
        while conn
            .get_image(ImageFormat::Z_PIXMAP, root, 0, 0, AREA, AREA, !0)?
            .reply()?
            .data
            .chunks_exact(4)
            .any(|px| px[..3] != [255, 255, 255])
        {
            anyhow::ensure!(
                Instant::now() < deadline,
                "the white desktop never came on screen"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        let done = Arc::new(AtomicBool::new(false));
        let reads = Arc::new(AtomicUsize::new(0));
        let observer = {
            let done = Arc::clone(&done);
            let reads = Arc::clone(&reads);
            std::thread::spawn(move || -> anyhow::Result<Vec<String>> {
                let (conn, _) = x11rb::connect(None)?;
                let mut torn = Vec::new();
                while !done.load(Ordering::SeqCst) {
                    let image = conn
                        .get_image(ImageFormat::Z_PIXMAP, root, 0, 0, AREA, AREA, !0)?
                        .reply()?;
                    let (mut red, mut blue, mut other) = (0usize, 0usize, 0usize);
                    let (mut left, mut top, mut right, mut bottom) = (usize::MAX, usize::MAX, 0, 0);
                    for (i, px) in image.data.chunks_exact(4).enumerate() {
                        match (px[0], px[1], px[2]) {
                            (255, 255, 255) => continue,
                            (0, 0, 255) => red += 1,
                            (255, 0, 0) => blue += 1,
                            _ => other += 1,
                        }
                        let (x, y) = (i % usize::from(AREA), i / usize::from(AREA));
                        (left, top) = (left.min(x), top.min(y));
                        (right, bottom) = (right.max(x + 1), bottom.max(y + 1));
                    }
                    // picom fetches a window's damage, then paints that
                    // region from the window's live contents. A frame
                    // presented in between shows clipped to an earlier
                    // frame's damage until the next repaint: lag, not a
                    // tear. The square moves down and right every frame, so
                    // that read is one solid rectangle at the newest frame's
                    // origin in the newest frame's colour. An earlier
                    // frame's pixels inside the newest frame's shape fill the
                    // same rectangle in the other colour: half presented.
                    let solid = || {
                        (red == 0 || blue == 0)
                            && right - left <= usize::from(SIDE)
                            && bottom - top <= usize::from(SIDE)
                            && (right - left) * (bottom - top) == red + blue
                    };
                    // Frame n is at (8 + 3s, 8 + s), s = n % 100, red when n
                    // is even.
                    let newest_frame = || {
                        top.checked_sub(8).is_some_and(|step| {
                            step < 100 && left == 8 + step * 3 && (step % 2 == 0) == (red > 0)
                        })
                    };
                    let whole = red + blue == usize::from(SIDE) * usize::from(SIDE);
                    let frame_ok = other == 0
                        && (red + blue == 0
                            || solid() && newest_frame() && (with_compositor || whole));
                    if !frame_ok {
                        torn.push(format!("red {red}, blue {blue}, other {other}"));
                    }
                    reads.fetch_add(1, Ordering::SeqCst);
                }
                Ok(torn)
            })
        };

        let mut backdrop = X11BackdropCache::default();
        for frame in 0..frames {
            let mut pixmap = tiny_skia::Pixmap::new(u32::from(SIDE), u32::from(SIDE)).unwrap();
            pixmap.fill(if frame % 2 == 0 {
                tiny_skia::Color::from_rgba8(255, 0, 0, 255)
            } else {
                tiny_skia::Color::from_rgba8(0, 0, 255, 255)
            });
            let step = (frame % 100) as i16;
            let tiles = [X11PaintTile {
                bounds: X11TileBounds {
                    x: 8 + step * 3,
                    y: 8 + step,
                    width: SIDE,
                    height: SIDE,
                },
                pixmap,
            }];
            // Without a compositing manager this is the software-composited
            // path, which blends over the desktop it reads back. The squares
            // are opaque, so their colours stay exact either way.
            let outcome = paint_x11_tiles(
                &conn,
                &target,
                &tiles,
                with_compositor,
                false,
                &mut backdrop,
            )?;
            assert_eq!(outcome, X11PaintOutcome::Painted, "frame {frame}");
        }
        conn.sync()?;
        // Let the observer read the final frame at least once.
        let settled = reads.load(Ordering::SeqCst) + 2;
        while reads.load(Ordering::SeqCst) < settled && !observer.is_finished() {
            std::thread::yield_now();
        }
        done.store(true, Ordering::SeqCst);
        let torn = observer.join().expect("observer thread")?;
        let total = reads.load(Ordering::SeqCst);
        conn.destroy_window(win)?;
        conn.destroy_window(desktop)?;
        conn.free_gc(gc_id)?;
        conn.free_gc(white)?;
        if with_compositor {
            conn.free_colormap(colormap)?;
        }
        conn.sync()?;
        assert!(total >= 20, "the observer read only {total} frames");
        assert!(
            torn.is_empty(),
            "{} of {total} reads saw a half-presented frame, first: {:?}",
            torn.len(),
            &torn[..torn.len().min(5)]
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires a live X11 server (run under xvfb-run)"]
    fn x11_overlay_input_shape_stays_empty_and_clicks_pass_through_after_resize(
    ) -> anyhow::Result<()> {
        use x11rb::connection::Connection;
        use x11rb::protocol::shape::{ConnectionExt as ShapeConnectionExt, SK, SO};
        use x11rb::protocol::xproto::{
            ClipOrdering, ConnectionExt as XprotoConnectionExt, CreateWindowAux, EventMask,
            Rectangle, WindowClass,
        };

        let (conn, screen_num) = x11rb::connect(None)?;
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let target = conn.generate_id()?;
        let overlay = conn.generate_id()?;

        conn.create_window(
            screen.root_depth,
            target,
            root,
            0,
            0,
            200,
            200,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new().event_mask(EventMask::BUTTON_PRESS),
        )?
        .check()?;
        conn.create_window(
            screen.root_depth,
            overlay,
            root,
            0,
            0,
            200,
            200,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new()
                .override_redirect(1)
                .event_mask(EventMask::BUTTON_PRESS),
        )?
        .check()?;
        conn.map_window(target)?.check()?;
        conn.map_window(overlay)?.check()?;
        conn.flush()?;

        let initial_input = conn.shape_get_rectangles(overlay, SK::INPUT)?.reply()?;
        assert!(
            !initial_input.rectangles.is_empty(),
            "fixture must begin with a full input region"
        );
        assert_x11_button_press_target(&conn, root, overlay)?;

        conn.unmap_window(overlay)?.check()?;
        prepare_x11_overlay_with_empty_input(&conn, overlay)?;
        conn.map_window(overlay)?.check()?;
        let click_through_input = conn.shape_get_rectangles(overlay, SK::INPUT)?.reply()?;
        assert!(
            click_through_input.rectangles.is_empty(),
            "click-through overlay must expose an empty X11 input shape"
        );
        let initial_visible_bounds = [Rectangle {
            x: 0,
            y: 0,
            width: 200,
            height: 200,
        }];
        conn.shape_rectangles(
            SO::SET,
            SK::BOUNDING,
            ClipOrdering::UNSORTED,
            overlay,
            0,
            0,
            &initial_visible_bounds,
        )?
        .check()?;
        conn.flush()?;
        assert_x11_button_press_target(&conn, root, target)?;

        prepare_x11_overlay_geometry(
            &conn,
            overlay,
            screen.width_in_pixels,
            screen.height_in_pixels,
        )?;
        let full_root = [Rectangle {
            x: 0,
            y: 0,
            width: screen.width_in_pixels,
            height: screen.height_in_pixels,
        }];
        conn.shape_rectangles(
            SO::SET,
            SK::BOUNDING,
            ClipOrdering::UNSORTED,
            overlay,
            0,
            0,
            &full_root,
        )?
        .check()?;
        conn.flush()?;

        let repaired_input = conn.shape_get_rectangles(overlay, SK::INPUT)?.reply()?;
        assert!(
            repaired_input.rectangles.is_empty(),
            "resize repair must not restore a stale full-root input region"
        );
        assert_x11_button_press_target(&conn, root, target)?;

        let missing_window = conn.generate_id()?;
        assert!(
            prepare_x11_overlay_with_empty_input(&conn, missing_window).is_err(),
            "a rejected input-shape request must abort before mapping"
        );
        assert!(
            conn.poll_for_event()?.is_none(),
            "mapping must not be attempted after the checked input-shape request fails"
        );
        Ok(())
    }

    // The keyed lifecycle (ownership, tombstones, revival, default guard,
    // z-order), the sentinel seed, and the shared frame-tick predicate are
    // covered once in `cursor_overlay::render_map`. The tests below cover the
    // X11 adapter: its scheduler, z-order heartbeat, errors, and tiles.
    fn default_render_map() -> RenderMap {
        RenderMap::new(
            CursorConfig::default(),
            X11Screen {
                scr_w: 100,
                scr_h: 100,
            },
        )
    }

    fn test_message() -> OverlayMsg {
        OverlayMsg::Cmd(KeyedOverlayCommand {
            key: "default".to_owned(),
            cmd: OverlayCommand::SetEnabled(true),
        })
    }

    #[test]
    fn session_removal_releases_that_arrival_waiter() {
        let (arrival_tx, mut arrival_rx) = tokio::sync::oneshot::channel();
        arrival_register("session-removal-waiter".to_owned(), arrival_tx);
        let mut map = default_render_map();
        apply_msg(
            &mut map,
            OverlayMsg::Cmd(KeyedOverlayCommand {
                key: "session-removal-waiter".to_owned(),
                cmd: OverlayCommand::ClickPulse { x: 12.0, y: 34.0 },
            }),
        );
        assert!(apply_msg(
            &mut map,
            OverlayMsg::Remove("session-removal-waiter".to_owned())
        )
        .is_none());
        assert!(matches!(
            arrival_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));
    }

    #[test]
    fn failed_x11_enqueue_is_reported_without_waiting() {
        assert!(!try_send_x11_message(None, test_message()));

        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        drop(rx);
        assert!(!try_send_x11_message(Some(&tx), test_message()));

        let (tx, _rx) = std::sync::mpsc::sync_channel(0);
        assert!(!try_send_x11_message(Some(&tx), test_message()));
    }

    #[test]
    fn successful_x11_enqueue_is_reported() {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        assert!(try_send_x11_message(Some(&tx), test_message()));
        assert!(matches!(rx.try_recv(), Ok(OverlayMsg::Cmd(_))));
    }

    #[test]
    fn teardown_disconnects_before_releasing_registration() {
        let (cmd_tx, cmd_rx) = std::sync::mpsc::sync_channel(1);
        let mut cleanup = X11OverlayThreadCleanup {
            receiver: Some(cmd_rx),
            disable_render_state: false,
        };

        let key = "teardown-race".to_owned();
        let (arrival_tx, mut arrival_rx) = tokio::sync::oneshot::channel();
        cleanup.teardown_with_after_disconnect(|| {
            assert!(matches!(
                cmd_tx.try_send(test_message()),
                Err(std::sync::mpsc::TrySendError::Disconnected(_))
            ));
            arrival_register(key, arrival_tx);
        });
        assert!(matches!(
            arrival_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));
    }

    /// Regression: `animate_cursor_to_for` never stalls the calling action
    /// waiting for an overlay arrival signal, even when no renderer drains
    /// `CMD_TX`.
    #[tokio::test(start_paused = true)]
    async fn animate_cursor_never_stalls_waiting_for_arrival() {
        init(CursorConfig::default());
        let key = "nonblocking-glide-regression".to_owned();
        {
            let mut guard = RENDER.lock().unwrap();
            let map = guard.get_or_insert_with(default_render_map);
            let rs = map.cursor_mut(&key).unwrap();
            rs.core.cfg.enabled = true;
            rs.core.visible = true;
            rs.core.pos = (10.0, 10.0);
            rs.core.placed = true;
        }
        let started = tokio::time::Instant::now();
        // Nobody drains CMD_TX here, so no arrival can ever fire.
        animate_cursor_to_for(key.clone(), 60.0, 60.0).await;
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert!(ARRIVAL_TX
            .lock()
            .unwrap()
            .as_ref()
            .is_none_or(|map| !map.contains_key(&key)));
        // Consecutive rapid moves return immediately with zero wait too.
        animate_cursor_to_for(key.clone(), 20.0, 20.0).await;
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    #[test]
    fn active_frame_wake_does_not_consume_queued_command() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(test_message()).unwrap();

        assert!(matches!(
            wait_for_overlay_work(&rx, true, Some(Instant::now()), None),
            OverlayWake::Frame
        ));
        assert!(rx.try_recv().is_ok());
    }

    #[test]
    fn idle_wait_wakes_for_command() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(test_message()).unwrap();

        match wait_for_overlay_work(&rx, false, Some(Instant::now()), None) {
            OverlayWake::Message(OverlayMsg::Cmd(keyed)) => assert_eq!(keyed.key, "default"),
            _ => panic!("idle wait did not return the queued command"),
        }
    }

    #[test]
    fn resting_cursor_wait_times_out_for_maintenance() {
        let (_tx, rx) = std::sync::mpsc::channel();
        assert!(matches!(
            wait_for_overlay_work(
                &rx,
                false,
                Some(Instant::now() + Duration::from_millis(1)),
                None
            ),
            OverlayWake::MaintenanceTimeout
        ));
    }

    #[test]
    fn expired_maintenance_deadline_times_out_immediately() {
        let (_tx, rx) = std::sync::mpsc::channel();
        let deadline = Instant::now() - Duration::from_millis(1);
        assert!(matches!(
            wait_for_overlay_work(&rx, false, Some(deadline), None),
            OverlayWake::MaintenanceTimeout
        ));
    }

    #[test]
    fn idle_deadline_is_anchored_to_the_state_tick() {
        let state_tick = Instant::now();
        let z_order_tick = state_tick + Duration::from_millis(5);
        let deadline = next_maintenance_deadline(
            state_tick,
            z_order_tick,
            Duration::from_millis(80),
            true,
            Some(Duration::from_millis(20)),
            X11_EVENT_POLL_INTERVAL,
            false,
        );

        assert_eq!(deadline, Some(state_tick + Duration::from_millis(20)));
    }

    #[test]
    fn maintenance_tick_advances_the_full_elapsed_interval() {
        let mut map = default_render_map();
        let cursor = map.cursors.get_mut("default").unwrap();
        cursor.core.pos = (10.0, 10.0);
        cursor.core.placed = true;
        cursor.core.motion.idle_hide_ms = 500.0;
        let (_tx, rx) = std::sync::mpsc::channel();

        let (arrived, had_msg) = process_render_wake(&mut map, None, &rx, 0.08, true, false);

        assert!(arrived.is_empty());
        assert!(!had_msg);
        assert_eq!(map.cursors["default"].core.idle_secs, 0.08);
    }

    #[test]
    fn idle_wait_reports_disconnected_sender() {
        let (tx, rx) = std::sync::mpsc::channel();
        drop(tx);
        assert!(matches!(
            wait_for_overlay_work(&rx, false, Some(Instant::now()), None),
            OverlayWake::Disconnected
        ));
    }

    #[test]
    fn hidden_cursor_parks_without_deadline_when_x11_events_wake_the_wait() {
        let state_tick = Instant::now();
        let deadline = next_maintenance_deadline(
            state_tick,
            state_tick,
            Duration::from_millis(80),
            false,
            None,
            X11_EVENT_POLL_INTERVAL,
            true,
        );

        assert_eq!(deadline, None);
    }

    #[test]
    fn revealed_cursor_keeps_poll_cadence_when_x11_events_wake_the_wait() {
        let state_tick = Instant::now();
        let deadline = next_maintenance_deadline(
            state_tick,
            state_tick,
            Duration::from_millis(80),
            true,
            None,
            X11_EVENT_POLL_INTERVAL,
            true,
        );

        assert_eq!(deadline, Some(state_tick + X11_EVENT_POLL_INTERVAL));
    }

    #[test]
    fn pending_idle_fade_still_bounds_a_parked_wait() {
        let state_tick = Instant::now();
        let deadline = next_maintenance_deadline(
            state_tick,
            state_tick,
            Duration::from_millis(80),
            false,
            Some(Duration::from_millis(700)),
            X11_EVENT_POLL_INTERVAL,
            true,
        );

        assert_eq!(deadline, Some(state_tick + Duration::from_millis(700)));
    }

    /// A socketpair standing in for the X connection, plus a wake eventfd.
    struct ParkedFds {
        x11_ours: std::os::fd::OwnedFd,
        x11_peer: std::os::fd::OwnedFd,
        wake: std::os::fd::OwnedFd,
    }

    impl ParkedFds {
        fn new() -> Self {
            use std::os::fd::FromRawFd;
            let mut pair = [0; 2];
            // SAFETY: `pair` has room for the two descriptors socketpair writes.
            let rc = unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                    0,
                    pair.as_mut_ptr(),
                )
            };
            assert_eq!(rc, 0, "socketpair: {}", std::io::Error::last_os_error());
            // SAFETY: plain syscall.
            let wake = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
            assert!(wake >= 0, "eventfd: {}", std::io::Error::last_os_error());
            // SAFETY: each fd was just created above and is owned only here.
            unsafe {
                Self {
                    x11_ours: std::os::fd::OwnedFd::from_raw_fd(pair[0]),
                    x11_peer: std::os::fd::OwnedFd::from_raw_fd(pair[1]),
                    wake: std::os::fd::OwnedFd::from_raw_fd(wake),
                }
            }
        }

        fn wait_fds(&self) -> OverlayWaitFds {
            use std::os::fd::AsRawFd;
            OverlayWaitFds {
                x11: self.x11_ours.as_raw_fd(),
                wake: self.wake.as_raw_fd(),
            }
        }
    }

    #[test]
    fn parked_wait_sleeps_until_a_signalled_command_arrives() {
        use std::os::fd::AsRawFd;
        let fds = ParkedFds::new();
        let (tx, rx) = std::sync::mpsc::channel();
        let wake = fds.wake.as_raw_fd();
        let started = Instant::now();
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            tx.send(test_message()).unwrap();
            signal_eventfd(wake);
            tx
        });

        match wait_for_overlay_work(&rx, false, None, Some(fds.wait_fds())) {
            OverlayWake::Message(OverlayMsg::Cmd(keyed)) => assert_eq!(keyed.key, "default"),
            _ => panic!("parked wait did not return the signalled command"),
        }
        assert!(
            started.elapsed() >= Duration::from_millis(140),
            "a parked wait must not wake before the command"
        );
        let _tx = sender.join().unwrap();
    }

    #[test]
    fn parked_wait_returns_a_queued_command_without_blocking() {
        let fds = ParkedFds::new();
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(test_message()).unwrap();
        // Queued before the wait and never signalled: still returned.
        assert!(matches!(
            wait_for_overlay_work(&rx, false, None, Some(fds.wait_fds())),
            OverlayWake::Message(_)
        ));
    }

    #[test]
    fn parked_wait_wakes_for_x11_socket_traffic() {
        use std::os::fd::AsRawFd;
        let fds = ParkedFds::new();
        let (_tx, rx) = std::sync::mpsc::channel::<OverlayMsg>();
        let byte = [0u8; 1];
        // SAFETY: writes one byte from a live buffer to our socketpair peer.
        let written = unsafe { libc::write(fds.x11_peer.as_raw_fd(), byte.as_ptr().cast(), 1) };
        assert_eq!(written, 1);
        assert!(matches!(
            wait_for_overlay_work(&rx, false, None, Some(fds.wait_fds())),
            OverlayWake::MaintenanceTimeout
        ));
    }

    #[test]
    fn parked_wait_honours_a_deadline() {
        let fds = ParkedFds::new();
        let (_tx, rx) = std::sync::mpsc::channel::<OverlayMsg>();
        let deadline = Instant::now() + Duration::from_millis(30);
        assert!(matches!(
            wait_for_overlay_work(&rx, false, Some(deadline), Some(fds.wait_fds())),
            OverlayWake::MaintenanceTimeout
        ));
        assert!(Instant::now() >= deadline);
    }

    #[test]
    fn parked_wait_reports_a_closed_display_connection() {
        let fds = ParkedFds::new();
        let (_tx, rx) = std::sync::mpsc::channel::<OverlayMsg>();
        let ParkedFds {
            x11_ours,
            x11_peer,
            wake,
        } = fds;
        drop(x11_peer);
        let fds = ParkedFds {
            x11_ours,
            // Any open fd; the peer is gone.
            x11_peer: wake.try_clone().unwrap(),
            wake,
        };
        assert!(matches!(
            wait_for_overlay_work(&rx, false, None, Some(fds.wait_fds())),
            OverlayWake::Disconnected
        ));
    }

    #[test]
    fn spurious_wake_signal_does_not_end_a_parked_wait() {
        use std::os::fd::AsRawFd;
        let fds = ParkedFds::new();
        let (_tx, rx) = std::sync::mpsc::channel::<OverlayMsg>();
        // A signal left over from a command an earlier pass already drained.
        signal_eventfd(fds.wake.as_raw_fd());
        let deadline = Instant::now() + Duration::from_millis(30);
        assert!(matches!(
            wait_for_overlay_work(&rx, false, Some(deadline), Some(fds.wait_fds())),
            OverlayWake::MaintenanceTimeout
        ));
        assert!(Instant::now() >= deadline);
    }

    #[test]
    fn hidden_cursor_deadline_wakes_to_service_x11_events() {
        let state_tick = Instant::now();
        let deadline = next_maintenance_deadline(
            state_tick,
            state_tick,
            Duration::from_millis(80),
            false,
            None,
            X11_EVENT_POLL_INTERVAL,
            false,
        );

        assert_eq!(deadline, Some(state_tick + X11_EVENT_POLL_INTERVAL));
    }

    #[test]
    fn x11_event_poll_precedes_slower_visible_cursor_z_order_tick() {
        let state_tick = Instant::now();
        let deadline = next_maintenance_deadline(
            state_tick,
            state_tick,
            Duration::from_millis(80),
            true,
            None,
            X11_EVENT_POLL_INTERVAL,
            false,
        );

        assert_eq!(deadline, Some(state_tick + X11_EVENT_POLL_INTERVAL));
    }

    #[test]
    fn randr_display_changes_request_geometry_refresh() {
        let screen_change = x11rb::protocol::Event::RandrScreenChangeNotify(Default::default());
        let crtc_change =
            x11rb::protocol::Event::RandrNotify(x11rb::protocol::randr::NotifyEvent {
                response_type: 0,
                sub_code: x11rb::protocol::randr::Notify::CRTC_CHANGE,
                sequence: 0,
                u: x11rb::protocol::randr::CrtcChange::default().into(),
            });
        assert!(classify_x11_overlay_event(&screen_change, 7).unwrap());
        assert!(classify_x11_overlay_event(&crtc_change, 7).unwrap());
        assert!(!classify_x11_overlay_event(&x11rb::protocol::Event::Unknown(vec![]), 7).unwrap());
    }

    #[test]
    fn x11_server_error_is_fatal() {
        let error = x11rb::protocol::Event::Error(x11rb::x11_utils::X11Error {
            error_kind: x11rb::protocol::ErrorKind::Drawable,
            error_code: 9,
            sequence: 1,
            bad_value: 42,
            minor_opcode: 0,
            major_opcode: 72,
            extension_name: None,
            request_name: Some("PutImage"),
        });

        assert!(classify_x11_overlay_event(&error, 7).is_err());
    }

    #[test]
    fn stale_z_order_sibling_badwindow_is_recoverable() {
        let error = x11rb::protocol::Event::Error(x11rb::x11_utils::X11Error {
            error_kind: x11rb::protocol::ErrorKind::Window,
            error_code: 3,
            sequence: 1,
            bad_value: 42,
            minor_opcode: 0,
            major_opcode: x11rb::protocol::xproto::CONFIGURE_WINDOW_REQUEST,
            extension_name: None,
            request_name: Some("ConfigureWindow"),
        });

        assert!(!classify_x11_overlay_event(&error, 7).unwrap());
    }

    #[test]
    fn overlay_badwindow_remains_fatal() {
        let error = x11rb::protocol::Event::Error(x11rb::x11_utils::X11Error {
            error_kind: x11rb::protocol::ErrorKind::Window,
            error_code: 3,
            sequence: 1,
            bad_value: 7,
            minor_opcode: 0,
            major_opcode: x11rb::protocol::xproto::CONFIGURE_WINDOW_REQUEST,
            extension_name: None,
            request_name: Some("ConfigureWindow"),
        });

        assert!(classify_x11_overlay_event(&error, 7).is_err());
    }

    #[test]
    fn z_order_sibling_badmatch_is_recoverable() {
        // A reparenting WM can move the sibling under a frame window between
        // the ancestor resolution and the restack; the server answers with
        // BadMatch. That only means the z-order nudge missed — it must not
        // kill the overlay (it used to: the first PinAbove under xfwm4
        // silently disabled the cursor for the daemon's lifetime).
        let error = x11rb::protocol::Event::Error(x11rb::x11_utils::X11Error {
            error_kind: x11rb::protocol::ErrorKind::Match,
            error_code: 8,
            sequence: 1,
            bad_value: 42,
            minor_opcode: 0,
            major_opcode: x11rb::protocol::xproto::CONFIGURE_WINDOW_REQUEST,
            extension_name: None,
            request_name: Some("ConfigureWindow"),
        });

        assert!(!classify_x11_overlay_event(&error, 7).unwrap());
    }

    #[test]
    fn overlay_badmatch_remains_fatal() {
        // A Match error naming the overlay window itself is not a stale
        // sibling — something is structurally wrong with our own window.
        let error = x11rb::protocol::Event::Error(x11rb::x11_utils::X11Error {
            error_kind: x11rb::protocol::ErrorKind::Match,
            error_code: 8,
            sequence: 1,
            bad_value: 7,
            minor_opcode: 0,
            major_opcode: x11rb::protocol::xproto::CONFIGURE_WINDOW_REQUEST,
            extension_name: None,
            request_name: Some("ConfigureWindow"),
        });

        assert!(classify_x11_overlay_event(&error, 7).is_err());
    }

    #[test]
    fn geometry_shrink_reclips_cursor_tiles() {
        let mut map = default_render_map();
        map.platform.scr_w = 1920;
        map.platform.scr_h = 2160;
        map.cursors.get_mut("default").unwrap().core.pos = (100.0, 2000.0);
        map.cursors.get_mut("default").unwrap().core.placed = true;
        assert_eq!(render_x11_tiles(&map).len(), 1);

        update_render_map_geometry(&mut map, 1920, 1080);
        assert_eq!((map.platform.scr_w, map.platform.scr_h), (1920, 1080));
        assert!(render_x11_tiles(&map).is_empty());
    }

    #[test]
    fn sentinel_default_cursor_does_not_require_frame_ticks() {
        let map = default_render_map();
        assert!(!map.needs_frame_tick());
        assert!(!render_map_needs_z_order_tick(&map));
    }

    #[test]
    fn placement_controls_frames_independently_of_coordinates() {
        let mut map = default_render_map();
        let core = &mut map.cursors.get_mut("default").unwrap().core;
        core.pos = (-1.0e9, -1.0e9);
        core.placed = true;
        assert!(map.needs_frame_tick());
        map.cursors.get_mut("default").unwrap().core.placed = false;
        assert!(!map.needs_frame_tick());
    }

    #[test]
    fn disabling_settled_cursor_clears_once_then_parks() {
        let mut map = default_render_map();
        let cursor = map.cursors.get_mut("default").unwrap();
        cursor.core.pos = (100.0, 100.0);
        cursor.core.placed = true;
        cursor.core.motion.idle_hide_ms = 0.0;
        cursor.core.visual.reduced_motion = cursor_overlay::ReducedMotion::On;
        let (_tx, rx) = std::sync::mpsc::channel();

        assert!(!map.needs_frame_tick());
        assert!(render_map_needs_z_order_tick(&map));

        let (arrived, had_msg) = process_render_wake(
            &mut map,
            Some(OverlayMsg::Cmd(KeyedOverlayCommand {
                key: "default".to_owned(),
                cmd: OverlayCommand::SetEnabled(false),
            })),
            &rx,
            0.08,
            false,
            false,
        );

        assert!(arrived.is_empty());
        // The production render gate includes `had_msg`, so disabling paints
        // one final transparent frame before both scheduler paths park.
        assert!(had_msg);
        assert!(!map.cursors["default"].core.visible);
        assert!(!map.needs_frame_tick());
        assert!(!render_map_needs_z_order_tick(&map));
    }

    #[test]
    fn completed_move_parks_during_opaque_idle_delay() {
        let mut map = default_render_map();
        let cursor = map.cursors.get_mut("default").unwrap();
        // The public animate path seeds a newly created cursor near its target
        // before sending MoveTo; mirror that valid on-screen starting state.
        cursor.core.pos = (100.0, 100.0);
        cursor.core.placed = true;
        // Longer than the move plus its 1.6 s navigate cue, so the opaque
        // delay is still running once every animation has finished.
        cursor.core.motion.idle_hide_ms = 2500.0;
        cursor.core.visual.reduced_motion = cursor_overlay::ReducedMotion::On;
        cursor.apply_command(OverlayCommand::MoveTo {
            x: 250.0,
            y: 150.0,
            end_heading_radians: 0.0,
            target: None,
        });

        for _ in 0..1200 {
            cursor.tick(1.0 / 60.0);
            if !cursor.needs_frame_tick() {
                break;
            }
        }

        assert!(
            !cursor.needs_frame_tick(),
            "cursor did not quiesce: moving={}, click={}, idle_secs={:.3}, idle_alpha={:.3}, pos={:?}",
            cursor.core.trajectory.is_some(),
            cursor.core.click_t.is_some(),
            cursor.core.idle_secs,
            cursor.core.idle_alpha,
            cursor.core.pos,
        );
        assert_eq!(cursor.core.idle_alpha, 1.0);
        assert!(!map.needs_frame_tick());
        assert!(render_map_needs_z_order_tick(&map));
    }

    #[test]
    fn commands_for_one_cursor_do_not_starve_another_cursors_idle_deadline() {
        let mut map = default_render_map();
        {
            let cursor = map.cursors.get_mut("default").unwrap();
            cursor.core.pos = (10.0, 10.0);
            cursor.core.placed = true;
            cursor.core.motion.idle_hide_ms = 500.0;
        }
        let other = map.state_for_key("other");
        map.cursors.insert("other".to_owned(), other);
        let (_tx, rx) = std::sync::mpsc::channel();

        // Model five command-channel wakeups at 100 ms intervals. The parked
        // elapsed time must advance all existing cursors before each unrelated
        // command is applied.
        for _ in 0..5 {
            let (arrived, had_msg) = process_render_wake(
                &mut map,
                Some(OverlayMsg::Cmd(KeyedOverlayCommand {
                    key: "other".to_owned(),
                    cmd: OverlayCommand::SetTheme {
                        theme_id: cursor_overlay::DEFAULT_THEME_ID.to_owned(),
                        reduced_motion: cursor_overlay::ReducedMotion::Auto,
                    },
                })),
                &rx,
                0.1,
                false,
                false,
            );
            assert!(arrived.is_empty());
            assert!(had_msg);
        }

        let cursor = map.cursors.get("default").unwrap();
        assert!(cursor.core.idle_secs >= 0.5);
        assert!(cursor.needs_frame_tick());
        assert_eq!(cursor.core.idle_alpha, 1.0);
    }

    #[test]
    fn command_drained_after_maintenance_timeout_starts_at_zero_dt() {
        let mut map = default_render_map();
        {
            let cursor = map.cursors.get_mut("default").unwrap();
            cursor.core.pos = (10.0, 10.0);
            cursor.core.placed = true;
            cursor.core.motion.idle_hide_ms = 500.0;
        }
        let mut other = map.state_for_key("other");
        other.core.pos = (20.0, 20.0);
        other.core.placed = true;
        map.cursors.insert("other".to_owned(), other);

        // Model a command arriving after recv_timeout returned Timeout but
        // before the render loop's try_recv drain.
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(OverlayMsg::Cmd(KeyedOverlayCommand {
            key: "other".to_owned(),
            cmd: OverlayCommand::MoveTo {
                x: 250.0,
                y: 150.0,
                end_heading_radians: 0.0,
                target: None,
            },
        }))
        .unwrap();

        let (arrived, had_msg) = process_render_wake(&mut map, None, &rx, 0.08, true, false);

        assert!(arrived.is_empty());
        assert!(had_msg);
        assert_eq!(map.cursors["default"].core.idle_secs, 0.08);
        let other = &map.cursors["other"].core;
        assert!(other.trajectory.is_some());
        assert_eq!(other.pos, (20.0, 20.0));
        assert_eq!(other.motion_t, 0.0);
    }

    #[test]
    fn click_pulse_drained_after_maintenance_timeout_starts_at_zero_dt() {
        let mut map = default_render_map();
        let cursor = map.cursors.get_mut("default").unwrap();
        cursor.core.pos = (20.0, 20.0);
        cursor.core.placed = true;

        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(OverlayMsg::Cmd(KeyedOverlayCommand {
            key: "default".to_owned(),
            cmd: OverlayCommand::ClickPulse { x: 40.0, y: 50.0 },
        }))
        .unwrap();

        let (arrived, had_msg) = process_render_wake(&mut map, None, &rx, 0.08, true, false);

        assert!(arrived.is_empty());
        assert!(had_msg);
        let cursor = &map.cursors["default"].core;
        assert_eq!(
            cursor.pos,
            cursor_overlay::anchor_for_pointer(40.0, 50.0, cursor.heading)
        );
        assert_eq!(cursor.click_t, Some(0.0));
    }

    #[test]
    fn active_frame_replacement_does_not_return_stale_arrival() {
        let mut map = default_render_map();
        {
            let cursor = map.cursors.get_mut("default").unwrap();
            cursor.core.pos = (20.0, 20.0);
            cursor.core.placed = true;
            cursor.apply_command(OverlayCommand::MoveTo {
                x: 80.0,
                y: 80.0,
                end_heading_radians: 0.0,
                target: None,
            });
            let old_arrival = cursor.core.trajectory.as_ref().unwrap().arrival_t;
            // The old move would arrive on the next 16 ms tick if active-frame
            // wakes were globally changed to tick before applying commands.
            cursor.core.motion_t = old_arrival - 0.001;
        }

        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(OverlayMsg::Cmd(KeyedOverlayCommand {
            key: "default".to_owned(),
            cmd: OverlayCommand::MoveTo {
                x: 250.0,
                y: 150.0,
                end_heading_radians: 0.0,
                target: None,
            },
        }))
        .unwrap();

        let (arrived, had_msg) = process_render_wake(&mut map, None, &rx, 0.016, false, true);

        assert!(arrived.is_empty());
        assert!(had_msg);
        let cursor = &map.cursors["default"].core;
        let replacement = cursor.trajectory.as_ref().unwrap();
        assert!(cursor.motion_t > 0.0);
        assert!(cursor.motion_t < replacement.arrival_t);
    }

    #[test]
    fn idle_heartbeat_starts_fade_then_frames_return_to_quiescence() {
        let mut map = default_render_map();
        {
            let cursor = map.cursors.get_mut("default").unwrap();
            cursor.core.pos = (100.0, 100.0);
            cursor.core.placed = true;
            cursor.core.motion.idle_hide_ms = 500.0;
            cursor.core.visual.reduced_motion = cursor_overlay::ReducedMotion::On;

            // Cheap 80 ms z-order heartbeats advance the idle clock without
            // requesting expensive frame paints during the opaque delay.
            for _ in 0..6 {
                cursor.tick(0.08);
                assert!(!cursor.needs_frame_tick());
                assert_eq!(cursor.core.idle_alpha, 1.0);
            }
        }

        // Shorten the final maintenance wait to the exact fade deadline rather
        // than overshooting by another 80 ms and jumping the first alpha frame.
        let deadline_wait = map.idle_fade_wait().unwrap();
        assert!(deadline_wait >= Duration::from_millis(19));
        assert!(deadline_wait <= Duration::from_millis(21));

        let cursor = map.cursors.get_mut("default").unwrap();
        cursor.tick(deadline_wait.as_secs_f64());
        assert!(cursor.needs_frame_tick());
        assert_eq!(cursor.core.idle_alpha, 1.0);

        cursor.tick(1.0 / 60.0);
        assert!(cursor.core.idle_alpha < 1.0);

        for _ in 0..60 {
            cursor.tick(1.0 / 60.0);
            if !cursor.needs_frame_tick() {
                break;
            }
        }

        assert!(!cursor.needs_frame_tick());
        assert_eq!(cursor.core.idle_alpha, 0.0);
        assert!(!map.needs_frame_tick());
        assert!(!render_map_needs_z_order_tick(&map));
    }

    #[test]
    fn active_cursor_rendering_is_bounded_by_tile_not_root_size() {
        let mut map = default_render_map();
        map.platform.scr_w = 7680;
        map.platform.scr_h = 2160;
        let cursor = map.cursors.get_mut("default").unwrap();
        cursor.core.pos = (4000.0, 1000.0);
        cursor.core.placed = true;

        let tiles = render_x11_tiles(&map);

        assert_eq!(tiles.len(), 1);
        let tile = &tiles[0];
        assert_eq!(tile.bounds.width, 128);
        assert_eq!(tile.bounds.height, 128);
        assert_eq!(tile.pixmap.data().len(), 128 * 128 * 4);
        assert!(tile.pixmap.data().len() < (map.platform.scr_w * map.platform.scr_h * 4) as usize);
    }

    #[test]
    fn session_badge_expands_only_the_local_cursor_tile() {
        let mut map = default_render_map();
        map.platform.scr_w = 7680;
        map.platform.scr_h = 2160;
        let cursor = map.cursors.get_mut("default").unwrap();
        cursor.core.pos = (4000.0, 1000.0);
        cursor.core.placed = true;
        cursor.core.badge_mode_override = Some(cursor_overlay::BadgeMode::Verbose);
        cursor.apply_command(OverlayCommand::SetSessionLabel("research-run".to_owned()));

        let tiles = render_x11_tiles(&map);

        assert_eq!(tiles.len(), 1);
        assert_eq!(tiles[0].bounds.width, 208);
        assert_eq!(tiles[0].bounds.height, 128);
        assert!(
            tiles[0].pixmap.data().len() < (map.platform.scr_w * map.platform.scr_h * 4) as usize
        );
    }

    #[test]
    fn modifier_only_badge_expands_the_local_cursor_tile() {
        let mut map = default_render_map();
        map.platform.scr_w = 7680;
        map.platform.scr_h = 2160;
        let cursor = map.cursors.get_mut("default").unwrap();
        cursor.core.pos = (4000.0, 1000.0);
        cursor.core.placed = true;
        cursor.core.badge_mode_override = Some(cursor_overlay::BadgeMode::Verbose);
        cursor.apply_command(OverlayCommand::BeginAction {
            action: CursorAction::Click,
            delivery: Some(cursor_overlay::DeliveryModifier::Foreground),
            target: Some(cursor_overlay::TargetModifier::Pixel),
        });

        let tiles = render_x11_tiles(&map);

        assert_eq!(tiles.len(), 1);
        assert_eq!(tiles[0].bounds.width, 208);
        assert_eq!(tiles[0].bounds.height, 128);
    }

    #[test]
    fn minimal_badge_keeps_a_lone_resting_cursor_tile_compact() {
        let mut map = default_render_map();
        map.platform.scr_w = 7680;
        map.platform.scr_h = 2160;
        let cursor = map.cursors.get_mut("default").unwrap();
        cursor.core.pos = (4000.0, 1000.0);
        cursor.core.placed = true;
        cursor.core.badge_mode_override = Some(cursor_overlay::BadgeMode::Minimal);
        cursor.apply_command(OverlayCommand::SetSessionLabel("research-run".to_owned()));
        cursor.apply_command(OverlayCommand::BeginAction {
            action: CursorAction::Click,
            delivery: Some(cursor_overlay::DeliveryModifier::Background),
            target: Some(cursor_overlay::TargetModifier::Pixel),
        });

        let tiles = render_x11_tiles(&map);

        assert_eq!(tiles.len(), 1);
        assert_eq!(tiles[0].bounds.width, 128, "no name and no chips");
    }

    #[test]
    fn cursor_tiles_clip_at_screen_edges_and_skip_hidden_cursors() {
        let mut map = default_render_map();
        map.platform.scr_w = 1920;
        map.platform.scr_h = 1080;
        let cursor = map.cursors.get_mut("default").unwrap();
        cursor.core.pos = (10.0, 12.0);
        cursor.core.placed = true;

        let tiles = render_x11_tiles(&map);
        assert_eq!(tiles.len(), 1);
        assert_eq!(
            tiles[0].bounds,
            X11TileBounds {
                x: 0,
                y: 0,
                width: 74,
                height: 76,
            }
        );

        map.cursors.get_mut("default").unwrap().core.visible = false;
        assert!(render_x11_tiles(&map).is_empty());
    }

    #[test]
    fn effect_rect_expands_the_cursor_tile_and_clamps_to_screen() {
        let mut map = default_render_map();
        map.platform.scr_w = 1920;
        map.platform.scr_h = 1080;
        let cursor = map.cursors.get_mut("default").unwrap();
        cursor.core.pos = (1000.0, 500.0);
        cursor.core.placed = true;

        // A comet trail stretching back up-left of the cursor.
        let trail = cursor_tile_bounds_with_effects(
            &cursor.core,
            1920,
            1080,
            Some([700.5, 300.25, 320.0, 210.0]),
        )
        .unwrap();
        assert_eq!(
            trail,
            X11TileBounds {
                x: 700,
                y: 300,
                width: 364,
                height: 264,
            }
        );

        // An effect running off the screen edge is clipped to the root.
        let clipped = cursor_tile_bounds_with_effects(
            &cursor.core,
            1920,
            1080,
            Some([-50.0, 400.0, 2100.0, 900.0]),
        )
        .unwrap();
        assert_eq!(
            clipped,
            X11TileBounds {
                x: 0,
                y: 400,
                width: 1920,
                height: 680,
            }
        );

        // Degenerate or non-finite effect rects leave the cursor tile alone.
        for bogus in [[f64::NAN, 0.0, 10.0, 10.0], [990.0, 490.0, 0.0, 0.0]] {
            assert_eq!(
                cursor_tile_bounds_with_effects(&cursor.core, 1920, 1080, Some(bogus)),
                cursor_tile_bounds_with_effects(&cursor.core, 1920, 1080, None)
            );
        }

        // Effects never reveal a hidden cursor.
        cursor.core.visible = false;
        assert!(cursor_tile_bounds_with_effects(
            &cursor.core,
            1920,
            1080,
            Some([0.0, 0.0, 100.0, 100.0])
        )
        .is_none());
    }

    #[test]
    fn distant_cursors_use_independent_small_tiles() {
        let mut map = default_render_map();
        map.platform.scr_w = 7680;
        map.platform.scr_h = 2160;
        map.cursors.get_mut("default").unwrap().core.pos = (100.0, 100.0);
        map.cursors.get_mut("default").unwrap().core.placed = true;
        let mut other = map.state_for_key("other");
        other.core.pos = (7400.0, 1800.0);
        other.core.placed = true;
        map.cursors.insert("other".to_owned(), other);

        let tiles = render_x11_tiles(&map);

        assert_eq!(tiles.len(), 2);
        assert!(tiles
            .iter()
            .all(|tile| tile.bounds.width <= 128 && tile.bounds.height <= 128));
        assert_eq!(
            tiles
                .iter()
                .map(|tile| tile.pixmap.data().len())
                .sum::<usize>(),
            2 * 128 * 128 * 4
        );
    }

    #[test]
    fn visible_shape_contains_only_nontransparent_runs() {
        let mut pixmap = tiny_skia::Pixmap::new(4, 2).unwrap();
        pixmap.data_mut().copy_from_slice(&[
            1, 2, 3, 0, 10, 20, 30, 255, 11, 21, 31, 128, 4, 5, 6, 0, 7, 8, 9, 64, 1, 1, 1, 0, 2,
            2, 2, 0, 12, 22, 32, 255,
        ]);

        let (bgra, rectangles) = bgra_and_visible_shape(&pixmap, true);

        assert_eq!(&bgra[4..8], &[30, 20, 10, 255]);
        assert_eq!(rectangles.len(), 3);
        assert_eq!(
            (rectangles[0].x, rectangles[0].y, rectangles[0].width),
            (1, 0, 2)
        );
        assert_eq!(
            (rectangles[1].x, rectangles[1].y, rectangles[1].width),
            (0, 1, 1)
        );
        assert_eq!(
            (rectangles[2].x, rectangles[2].y, rectangles[2].width),
            (3, 1, 1)
        );
    }

    /// Golden for the documented fallback: whenever the real backdrop cannot be
    /// read (or a compositor is present), tiles still paint exactly like this.
    #[test]
    fn compositorless_shape_drops_bloom_and_unpremultiplies_visible_pixels() {
        let mut pixmap = tiny_skia::Pixmap::new(4, 1).unwrap();
        pixmap.data_mut().copy_from_slice(&[
            25, 12, 6, 127, 64, 32, 16, 128, 30, 20, 10, 180, 120, 80, 40, 255,
        ]);

        let (bgra, rectangles) = bgra_and_visible_shape(&pixmap, false);

        assert_eq!(&bgra[0..4], &[6, 12, 25, 127]);
        assert_eq!(&bgra[4..8], &[32, 64, 128, 255]);
        assert_eq!(&bgra[8..12], &[14, 28, 43, 255]);
        assert_eq!(&bgra[12..16], &[40, 80, 120, 255]);
        assert_eq!(rectangles.len(), 1);
        assert_eq!(
            (rectangles[0].x, rectangles[0].y, rectangles[0].width),
            (1, 0, 3)
        );
    }

    // ── Save-unders / software compositing ───────────────────────────────

    /// 4×1 premultiplied cursor strip with alphas 0 / 64 / 180 / 255.
    fn composite_test_pixmap() -> tiny_skia::Pixmap {
        let mut pixmap = tiny_skia::Pixmap::new(4, 1).unwrap();
        pixmap.data_mut().copy_from_slice(&[
            0, 0, 0, 0, // transparent
            32, 16, 8, 64, // faint bloom
            180, 90, 45, 180, // translucent body
            200, 100, 50, 255, // opaque core
        ]);
        pixmap
    }

    /// Matching BGRX root read: four distinct opaque desktop pixels.
    fn composite_test_backdrop() -> Vec<u8> {
        vec![
            10, 20, 30, 255, //
            40, 50, 60, 255, //
            70, 80, 90, 255, //
            100, 110, 120, 255,
        ]
    }

    fn tile_bounds(x: i16, y: i16, width: u16, height: u16) -> X11TileBounds {
        X11TileBounds {
            x,
            y,
            width,
            height,
        }
    }

    fn painted_rect(x: i16, y: i16, width: u16, height: u16) -> x11rb::protocol::xproto::Rectangle {
        x11rb::protocol::xproto::Rectangle {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn composited_tile_blends_translucent_pixels_over_the_backdrop() {
        let pixmap = composite_test_pixmap();
        let backdrop = composite_test_backdrop();

        let (bgra, _) = composited_bgra_and_visible_shape(&pixmap, &backdrop).unwrap();

        assert_eq!(&bgra[0..4], &[10, 20, 30, 255]);
        assert_eq!(&bgra[4..8], &[38, 53, 77, 255]);
        assert_eq!(&bgra[8..12], &[66, 114, 206, 255]);
        assert_eq!(&bgra[12..16], &[50, 100, 200, 255]);
        // Every uploaded pixel is opaque: the server has nothing left to blend.
        assert!(bgra.chunks_exact(4).all(|pixel| pixel[3] == 255));
    }

    #[test]
    fn composited_tile_keeps_the_bloom_the_cutoff_path_drops() {
        let pixmap = composite_test_pixmap();
        let backdrop = composite_test_backdrop();

        let (_, cutoff_shape) = bgra_and_visible_shape(&pixmap, false);
        let (bgra, shape) = composited_bgra_and_visible_shape(&pixmap, &backdrop).unwrap();

        // The alpha=64 bloom pixel sits at x=1: the cutoff path shapes it away.
        assert!(cutoff_shape.iter().all(|rect| rect.x > 1));
        assert!(shape
            .iter()
            .any(|rect| rect.x <= 1 && i32::from(rect.x) + i32::from(rect.width) > 1));
        // ...and its colour lands strictly between the backdrop and the
        // unpremultiplied source instead of being forced to either end.
        let unpremultiplied = [8u32 * 255 / 64, 16 * 255 / 64, 32 * 255 / 64];
        for (channel, source) in unpremultiplied.iter().enumerate() {
            let out = u32::from(bgra[4 + channel]);
            let back = u32::from(backdrop[4 + channel]);
            assert!(
                out > back.min(*source) && out < back.max(*source),
                "channel {channel}: {out} is not between {back} and {source}"
            );
        }
    }

    #[test]
    fn composited_tile_shape_matches_the_compositing_path() {
        let pixmap = composite_test_pixmap();
        let backdrop = composite_test_backdrop();

        let (_, compositing_shape) = bgra_and_visible_shape(&pixmap, true);
        let (_, composited_shape) = composited_bgra_and_visible_shape(&pixmap, &backdrop).unwrap();

        let as_tuples = |rects: Vec<x11rb::protocol::xproto::Rectangle>| {
            rects
                .into_iter()
                .map(|rect| (rect.x, rect.y, rect.width, rect.height))
                .collect::<Vec<_>>()
        };
        assert_eq!(as_tuples(compositing_shape), as_tuples(composited_shape));
    }

    #[test]
    fn composited_tile_rejects_a_mismatched_backdrop() {
        let pixmap = composite_test_pixmap();

        assert!(composited_bgra_and_visible_shape(&pixmap, &[0u8; 12]).is_none());
        assert!(composited_bgra_and_visible_shape(&pixmap, &[0u8; 20]).is_none());
    }

    /// A save-under as the paint path records one: the desktop that was under
    /// the rect, and the pixels the overlay put on top of it.
    fn saved_backdrop(
        bounds: X11TileBounds,
        under: Vec<u8>,
        uploaded: Vec<u8>,
    ) -> X11SavedBackdrop {
        X11SavedBackdrop {
            bounds,
            under,
            uploaded,
        }
    }

    #[test]
    fn saved_backdrop_serves_pixels_the_overlay_painted_last_frame() {
        let tile = tile_bounds(0, 0, 4, 1);
        let desktop: Vec<u8> = (0u8..16).collect();
        let mut cache = X11BackdropCache::default();
        let now = Instant::now();
        cache.record_frame(
            now,
            vec![painted_rect(0, 0, 2, 1)],
            vec![saved_backdrop(tile, desktop.clone(), vec![0xAA; 16])],
        );

        // 0xAA is what the overlay uploaded, so a root read that still returns
        // it is our own paint rather than desktop.
        let out = cache.resolve_backdrop(now, tile, &[0xAA; 16]).unwrap();

        assert_eq!(&out[0..8], &desktop[0..8]);
        assert_eq!(&out[8..16], &[0xAA; 8]);
    }

    #[test]
    fn a_repainted_pixel_is_read_live_even_inside_the_painted_rect() {
        let tile = tile_bounds(0, 0, 4, 1);
        let mut cache = X11BackdropCache::default();
        let now = Instant::now();
        cache.record_frame(
            now,
            vec![painted_rect(0, 0, 2, 1)],
            vec![saved_backdrop(tile, vec![0x11; 16], vec![0xAA; 16])],
        );

        // The owner answered its Expose: the first pixel no longer holds what
        // we uploaded, so the live read is the truth and the stale save-under
        // must not be served.
        let mut live = vec![0xAAu8; 16];
        live[0..4].copy_from_slice(&[0x77, 0x77, 0x77, 0xFF]);
        let out = cache.resolve_backdrop(now, tile, &live).unwrap();

        assert_eq!(&out[0..4], &[0x77, 0x77, 0x77, 0xFF]);
        assert_eq!(&out[4..8], &[0x11; 4]);
    }

    /// The halo regression: on a server whose root reads return black inside
    /// our own footprint (xorgxrdp + ARGB32 overlay), the mismatch must serve
    /// the save-under, not adopt the unreadable black — compositing each frame
    /// over the last otherwise drives a translucent shadow to solid black.
    #[test]
    fn untrusted_readback_serves_the_save_under_on_mismatch() {
        let tile = tile_bounds(0, 0, 4, 1);
        let mut cache = X11BackdropCache {
            readback_untrusted: true,
            ..X11BackdropCache::default()
        };
        let now = Instant::now();
        cache.record_frame(
            now,
            vec![painted_rect(0, 0, 2, 1)],
            vec![saved_backdrop(tile, vec![0x11; 16], vec![0xAA; 16])],
        );

        // Live read is black where we painted — unreadable, not repainted.
        let mut live = vec![0xAAu8; 16];
        live[0..8].fill(0x00);
        let out = cache.resolve_backdrop(now, tile, &live).unwrap();

        // Both painted pixels come from the save-under; the unpainted rest of
        // the tile keeps the live read.
        assert_eq!(&out[0..8], &[0x11; 8]);
        assert_eq!(&out[8..16], &[0xAA; 8]);
    }

    #[test]
    fn readback_comparison_ignores_the_unused_fourth_byte() {
        let tile = tile_bounds(0, 0, 4, 1);
        let mut cache = X11BackdropCache::default();
        let now = Instant::now();
        // The overlay uploads alpha=255; a depth-24 root read pads with zero.
        let uploaded: Vec<u8> = (0..4).flat_map(|_| [0x20, 0x30, 0x40, 0xFF]).collect();
        let live: Vec<u8> = (0..4).flat_map(|_| [0x20, 0x30, 0x40, 0x00]).collect();
        cache.record_frame(
            now,
            vec![painted_rect(0, 0, 4, 1)],
            vec![saved_backdrop(tile, vec![0x11; 16], uploaded)],
        );

        assert_eq!(
            cache.resolve_backdrop(now, tile, &live).unwrap(),
            vec![0x11; 16]
        );
    }

    #[test]
    fn moving_cursor_reads_only_newly_exposed_pixels_from_the_root() {
        let first = tile_bounds(0, 0, 4, 1);
        let second = tile_bounds(2, 0, 4, 1);
        let mut cache = X11BackdropCache::default();
        let now = Instant::now();

        // Frame 1: empty cache, the whole tile is read live.
        let desktop: Vec<u8> = (1u8..17).collect();
        assert_eq!(
            cache.resolve_backdrop(now, first, &desktop).unwrap(),
            desktop
        );
        cache.record_frame(
            now,
            vec![painted_rect(1, 0, 2, 1)],
            vec![saved_backdrop(first, desktop.clone(), vec![0xAA; 16])],
        );

        // Frame 2: the shifted tile. 0xAA marks everything the root read would
        // hand back, including our own frame-1 pixels.
        let out = cache.resolve_backdrop(now, second, &[0xAA; 16]).unwrap();

        // x=2 was inside frame 1's shape and still holds our pixels → served
        // from the save-under.
        assert_eq!(&out[0..4], &desktop[8..12]);
        // x=3 was inside frame 1's tile but outside its shape → read live.
        assert_eq!(&out[4..8], &[0xAA; 4]);
        // x=4,5 are the newly exposed band → read live.
        assert_eq!(&out[8..16], &[0xAA; 8]);
    }

    #[test]
    fn badge_expansion_reads_the_new_side_strips_from_the_root() {
        let narrow = tile_bounds(136, 0, 128, 1);
        let widened = tile_bounds(96, 0, 208, 1);
        let mut cache = X11BackdropCache::default();
        let now = Instant::now();
        cache.record_frame(
            now,
            vec![painted_rect(136, 0, 128, 1)],
            vec![saved_backdrop(
                narrow,
                vec![0x33; 128 * 4],
                vec![0xAA; 128 * 4],
            )],
        );

        let out = cache
            .resolve_backdrop(now, widened, &vec![0xAA; 208 * 4])
            .unwrap();

        assert_eq!(&out[0..40 * 4], &vec![0xAA; 40 * 4][..]);
        assert_eq!(&out[40 * 4..168 * 4], &vec![0x33; 128 * 4][..]);
        assert_eq!(&out[168 * 4..208 * 4], &vec![0xAA; 40 * 4][..]);
    }

    #[test]
    fn resolving_fails_when_a_painted_pixel_has_no_saved_backdrop() {
        let tile = tile_bounds(0, 0, 4, 1);
        let mut cache = X11BackdropCache::default();
        let now = Instant::now();
        cache.record_frame(now, vec![painted_rect(0, 0, 2, 1)], Vec::new());

        assert!(cache.resolve_backdrop(now, tile, &[0xAA; 16]).is_none());
    }

    #[test]
    fn a_frame_is_vacated_when_it_is_superseded_not_when_it_was_painted() {
        let tile = tile_bounds(0, 0, 4, 1);
        let elsewhere = tile_bounds(8, 0, 4, 1);
        let start = Instant::now();
        let mut cache = X11BackdropCache::default();
        cache.record_frame(
            start,
            vec![painted_rect(0, 0, 2, 1)],
            vec![saved_backdrop(tile, vec![0x11; 16], vec![0xAA; 16])],
        );

        // The cursor rests for five seconds, then moves. The old frame's pixels
        // were vacated just now, so the window under them has not repainted yet
        // and the save-under has to survive the next few frames.
        let moved = start + Duration::from_secs(5);
        for step in 0..3 {
            cache.record_frame(
                moved + Duration::from_millis(16 * step),
                vec![painted_rect(8, 0, 2, 1)],
                vec![saved_backdrop(elsewhere, vec![0x22; 16], vec![0xAA; 16])],
            );
        }

        let out = cache
            .resolve_backdrop(moved + Duration::from_millis(48), tile, &[0xAA; 16])
            .unwrap();
        assert_eq!(&out[0..8], &[0x11; 8]);
    }

    #[test]
    fn a_long_vacated_frame_stops_being_consulted_without_waiting_for_a_prune() {
        let tile = tile_bounds(0, 0, 4, 1);
        let elsewhere = tile_bounds(8, 0, 4, 1);
        let start = Instant::now();
        let mut cache = X11BackdropCache::default();
        cache.record_frame(
            start,
            vec![painted_rect(0, 0, 2, 1)],
            vec![saved_backdrop(tile, vec![0x11; 16], vec![0xAA; 16])],
        );
        cache.record_frame(
            start + Duration::from_millis(16),
            vec![painted_rect(8, 0, 2, 1)],
            vec![saved_backdrop(elsewhere, vec![0x22; 16], vec![0xAA; 16])],
        );

        // Nothing painted for a long while, so nothing pruned either: expiry is
        // applied where the save-unders are consumed.
        let later = start + X11_BACKDROP_RETENTION + Duration::from_secs(1);
        assert_eq!(
            cache.resolve_backdrop(later, tile, &[0xAA; 16]).unwrap(),
            vec![0xAA; 16]
        );
    }

    #[test]
    fn pruning_keeps_the_frame_that_is_still_on_screen() {
        let start = Instant::now();
        let mut visible = X11BackdropCache::default();
        visible.record_frame(
            start,
            vec![painted_rect(0, 0, 2, 1)],
            vec![saved_backdrop(
                tile_bounds(0, 0, 4, 1),
                vec![0x11; 16],
                vec![0xAA; 16],
            )],
        );
        visible.prune(start + Duration::from_secs(10));
        assert_eq!(visible.frames.len(), 1);

        let mut cleared = X11BackdropCache::default();
        cleared.record_frame(start, Vec::new(), Vec::new());
        cleared.prune(start + Duration::from_secs(10));
        assert!(cleared.frames.is_empty());
    }

    #[test]
    fn a_clearing_paint_vacates_the_frame_it_replaces_without_dropping_it() {
        let tile = tile_bounds(0, 0, 4, 1);
        let start = Instant::now();
        let mut cache = X11BackdropCache::default();
        cache.record_frame(
            start,
            vec![painted_rect(0, 0, 2, 1)],
            vec![saved_backdrop(tile, vec![0x11; 16], vec![0xAA; 16])],
        );
        // The cursor faded out: the tile is cleared, but the trail it leaves is
        // still on screen until its owner repaints it.
        cache.record_frame(start + Duration::from_millis(16), Vec::new(), Vec::new());

        let out = cache
            .resolve_backdrop(start + Duration::from_millis(32), tile, &[0xAA; 16])
            .unwrap();
        assert_eq!(&out[0..8], &[0x11; 8]);
    }

    #[test]
    fn retained_frames_are_capped() {
        let start = Instant::now();
        let mut cache = X11BackdropCache::default();
        for step in 0..(X11_BACKDROP_MAX_FRAMES + 8) {
            cache.record_frame(
                start + Duration::from_millis(16 * step as u64),
                vec![painted_rect(0, 0, 2, 1)],
                vec![saved_backdrop(
                    tile_bounds(0, 0, 4, 1),
                    vec![0x11; 16],
                    vec![0xAA; 16],
                )],
            );
        }

        assert_eq!(cache.frames.len(), X11_BACKDROP_MAX_FRAMES);
    }

    #[test]
    fn invalidate_drops_every_saved_backdrop() {
        let tile = tile_bounds(0, 0, 4, 1);
        let mut cache = X11BackdropCache::default();
        let now = Instant::now();
        cache.record_frame(
            now,
            vec![painted_rect(0, 0, 4, 1)],
            vec![saved_backdrop(tile, vec![0x11; 16], vec![0xAA; 16])],
        );

        cache.invalidate();

        assert_eq!(
            cache.resolve_backdrop(now, tile, &[0xAA; 16]).unwrap(),
            vec![0xAA; 16]
        );
    }

    #[test]
    fn a_resync_blanks_once_and_suppresses_painting_for_the_grace() {
        let tile = tile_bounds(0, 0, 4, 1);
        let start = Instant::now();
        let mut cache = X11BackdropCache::default();
        cache.record_frame(
            start,
            vec![painted_rect(0, 0, 4, 1)],
            vec![saved_backdrop(tile, vec![0x11; 16], vec![0xAA; 16])],
        );

        cache.resync(start);

        // The save-unders are gone and painting is suppressed, so no root read
        // can happen while our own pixels are still on screen.
        assert!(cache.frames.is_empty());
        assert!(cache.resyncing(start));
        assert!(cache.take_resync_blanking());
        assert!(!cache.take_resync_blanking());
        assert!(cache.resyncing(start + X11_BACKDROP_RESYNC_GRACE - Duration::from_millis(1)));
        assert!(!cache.resyncing(start + X11_BACKDROP_RESYNC_GRACE));
        // The next resync blanks again.
        cache.resync(start + X11_BACKDROP_RESYNC_GRACE);
        assert!(cache.take_resync_blanking());
    }

    #[test]
    fn a_transient_backdrop_failure_defers_frames_before_latching_compositing_off() {
        let mut cache = X11BackdropCache::default();

        for _ in 1..X11_BACKDROP_UNBACKED_FRAME_LIMIT {
            assert!(!cache.note_unbacked_frame());
            assert!(cache.enabled());
        }
        // A frame that composites clears the streak, so a one-off X11 error
        // cannot cost the session its translucency.
        cache.note_composited_frame();
        for _ in 1..X11_BACKDROP_UNBACKED_FRAME_LIMIT {
            assert!(!cache.note_unbacked_frame());
        }
        assert!(cache.enabled());

        assert!(cache.note_unbacked_frame());
        assert!(!cache.enabled());
    }

    #[test]
    fn slow_backdrop_reads_latch_compositing_off() {
        let over_budget = X11_BACKDROP_READ_BUDGET + Duration::from_millis(1);
        let mut cache = X11BackdropCache::default();

        cache.note_read_duration(over_budget);
        cache.note_read_duration(over_budget);
        assert!(cache.enabled());

        // A fast frame clears the streak.
        cache.note_read_duration(Duration::from_millis(1));
        cache.note_read_duration(over_budget);
        cache.note_read_duration(over_budget);
        assert!(cache.enabled());

        cache.note_read_duration(over_budget);
        assert!(!cache.enabled());
        assert!(cache
            .resolve_backdrop(Instant::now(), tile_bounds(0, 0, 4, 1), &[0xAA; 16])
            .is_none());
    }

    #[test]
    fn a_save_under_keeps_only_the_painted_bounding_box() {
        let shape = vec![painted_rect(2, 1, 3, 1), painted_rect(1, 2, 2, 2)];

        let bbox = shape_bounding_box(&shape).unwrap();

        assert_eq!(bbox, (1, 1, 5, 4));
        assert!(shape_bounding_box(&[]).is_none());
    }

    #[test]
    fn cropping_a_tile_buffer_keeps_row_order() {
        // 3×3 tile, one distinct byte quad per pixel.
        let tile: Vec<u8> = (0u8..9)
            .flat_map(|index| [index, index, index, 255])
            .collect();

        let cropped = crop_tile_pixels(&tile, 3, (1, 1, 3, 3));

        assert_eq!(
            cropped,
            vec![4, 4, 4, 255, 5, 5, 5, 255, 7, 7, 7, 255, 8, 8, 8, 255]
        );
    }

    // ── Framebuffer model ────────────────────────────────────────────────
    //
    // The save-under logic is only correct against a real screen, where our own
    // paint is physically present in the pixels a root read returns. These
    // tests model that screen: paint writes the overlay's pixels into it, reads
    // come back out of it, and the windows underneath answer their Expose after
    // a configurable delay. The invariant every frame asserts is the one the
    // whole design exists for — the backdrop we composite over is the real
    // desktop, never our own previous frame.

    /// 8×1 premultiplied cursor strip: transparent edges, a translucent bloom
    /// and an opaque core, i.e. every alpha class the shape has to handle.
    fn strip_cursor_pixmap() -> tiny_skia::Pixmap {
        let mut pixmap = tiny_skia::Pixmap::new(8, 1).unwrap();
        let alphas = [0u8, 40, 120, 255, 255, 120, 40, 0];
        let data = pixmap.data_mut();
        for (index, alpha) in alphas.into_iter().enumerate() {
            let scale = |value: u32| ((value * u32::from(alpha)) / 255) as u8;
            data[index * 4..index * 4 + 4].copy_from_slice(&[
                scale(200),
                scale(120),
                scale(60),
                alpha,
            ]);
        }
        pixmap
    }

    struct ScreenModel {
        /// What the windows underneath would draw: the answer every composited
        /// backdrop has to reproduce.
        desktop: Vec<u8>,
        /// What a root read actually returns, including our own paint.
        screen: Vec<u8>,
        painted_at: Vec<Option<usize>>,
        /// Frames a vacated pixel takes to be repainted by its owner; `None`
        /// models a client that never answers its Expose at all.
        repaint_delay: Option<usize>,
    }

    impl ScreenModel {
        fn new(width: usize, repaint_delay: Option<usize>) -> Self {
            let desktop: Vec<u8> = (0..width)
                .flat_map(|x| [x as u8, (x * 3) as u8, (x * 7) as u8, 0])
                .collect();
            Self {
                screen: desktop.clone(),
                painted_at: vec![None; width],
                desktop,
                repaint_delay,
            }
        }

        fn read(&self, x: usize, width: usize) -> Vec<u8> {
            self.screen[x * 4..(x + width) * 4].to_vec()
        }

        fn desktop_slice(&self, x: usize, width: usize) -> Vec<u8> {
            self.desktop[x * 4..(x + width) * 4].to_vec()
        }

        /// Redraw part of the desktop. Pixels the overlay is currently covering
        /// keep our paint: the server clips their owner away from them.
        fn redraw_desktop(&mut self, range: std::ops::Range<usize>, tint: u8) {
            for pixel in range {
                let at = pixel * 4;
                self.desktop[at..at + 4].copy_from_slice(&[tint, tint / 2, tint / 3, 0]);
                if self.painted_at[pixel].is_none() {
                    self.screen[at..at + 4].copy_from_slice(&self.desktop[at..at + 4]);
                }
            }
        }

        fn paint(
            &mut self,
            frame: usize,
            x: usize,
            bgra: &[u8],
            shape: &[x11rb::protocol::xproto::Rectangle],
        ) {
            for rect in shape {
                for col in usize::from(rect.x as u16)..usize::from(rect.x as u16 + rect.width) {
                    let at = (x + col) * 4;
                    // The server keeps our colour bytes; a depth-24 root read
                    // pads the fourth byte with zero rather than our 255.
                    self.screen[at..at + 3].copy_from_slice(&bgra[col * 4..col * 4 + 3]);
                    self.screen[at + 3] = 0;
                    self.painted_at[x + col] = Some(frame);
                }
            }

            let Some(delay) = self.repaint_delay else {
                return;
            };
            for pixel in 0..self.painted_at.len() {
                let Some(at_frame) = self.painted_at[pixel] else {
                    continue;
                };
                if at_frame < frame && frame - at_frame > delay {
                    let at = pixel * 4;
                    self.screen[at..at + 4].copy_from_slice(&self.desktop[at..at + 4]);
                    self.painted_at[pixel] = None;
                }
            }
        }
    }

    /// Drive the real cache and the real compositing helper across `path`,
    /// asserting on every frame that the backdrop resolves to the true desktop.
    fn run_screen_model(model: &mut ScreenModel, path: &[usize], redraw: Option<(usize, u8)>) {
        let pixmap = strip_cursor_pixmap();
        let start = Instant::now();
        let mut cache = X11BackdropCache::default();

        for (frame, &x) in path.iter().enumerate() {
            if let Some((at_frame, tint)) = redraw {
                if frame == at_frame {
                    model.redraw_desktop(0..6, tint);
                }
            }
            let now = start + Duration::from_millis(16 * frame as u64);
            let bounds = tile_bounds(x as i16, 0, 8, 1);

            let fresh = model.read(x, 8);
            let under = cache
                .resolve_backdrop(now, bounds, &fresh)
                .unwrap_or_else(|| panic!("frame {frame}: no backdrop"));
            assert_eq!(
                under,
                model.desktop_slice(x, 8),
                "frame {frame} composited over something other than the desktop"
            );

            let (bgra, mut shape) = composited_bgra_and_visible_shape(&pixmap, &under).unwrap();
            model.paint(frame, x, &bgra, &shape);

            let saved: Vec<X11SavedBackdrop> = shape_bounding_box(&shape)
                .map(|bbox| X11SavedBackdrop {
                    bounds: tile_bounds(
                        (x + bbox.0) as i16,
                        0,
                        (bbox.2 - bbox.0) as u16,
                        (bbox.3 - bbox.1) as u16,
                    ),
                    under: crop_tile_pixels(&under, 8, bbox),
                    uploaded: crop_tile_pixels(&bgra, 8, bbox),
                })
                .into_iter()
                .collect();
            for rect in &mut shape {
                rect.x = rect.x.saturating_add(x as i16);
            }
            cache.record_frame(now, shape, saved);
        }
    }

    /// One pass right and back again, so every frame's tile overlaps the trail
    /// the previous frames left behind.
    fn sweep_path(limit: usize) -> Vec<usize> {
        (0..=limit).chain((0..limit).rev()).collect()
    }

    #[test]
    fn a_moving_cursor_never_composites_over_its_own_previous_frame() {
        for delay in [Some(0), Some(1), Some(5)] {
            let mut model = ScreenModel::new(64, delay);
            run_screen_model(&mut model, &sweep_path(12), None);
        }
    }

    #[test]
    fn a_client_that_never_answers_expose_still_gets_a_clean_backdrop() {
        // The 200 ms-style timing guess is exactly what this case used to
        // break: nothing under the trail is ever repainted, so every vacated
        // pixel still holds our own paint when it is read back.
        let mut model = ScreenModel::new(64, None);
        run_screen_model(&mut model, &sweep_path(12), None);
    }

    #[test]
    fn a_backdrop_that_changed_while_uncovered_is_picked_up_again() {
        // The trail is repainted quickly and then its owner draws something
        // else there. Returning over it must show the new content, not the
        // save-under captured on the way out.
        let mut model = ScreenModel::new(64, Some(1));
        run_screen_model(&mut model, &sweep_path(12), Some((13, 0x5A)));
    }
}

#[cfg(not(target_os = "linux"))]
fn run_overlay_thread(_cfg: CursorConfig, _rx: std::sync::mpsc::Receiver<OverlayMsg>) {}

#[cfg(all(test, target_os = "linux"))]
mod shell_helper_surface_tests {
    use super::*;

    fn cmd(key: &str) -> OverlayMsg {
        OverlayMsg::Cmd(KeyedOverlayCommand {
            key: key.to_owned(),
            cmd: OverlayCommand::SnapTo {
                x: 10.0,
                y: 10.0,
                heading_radians: None,
            },
        })
    }

    /// The GNOME Shell helper has one cursor: another session ending must not
    /// hide the agent that is drawing, and a late command from an ended
    /// session must not take the cursor back.
    #[test]
    fn only_the_drawing_session_ending_hides_the_shell_helper_cursor() {
        let now = Instant::now();
        let a = "shell-surface-test-a";
        let b = "shell-surface-test-b";
        assert!(shell_helper_surface_event(&cmd(a), now));
        assert!(!shell_helper_surface_event(
            &OverlayMsg::Remove(b.to_owned()),
            now
        ));
        assert!(!shell_helper_surface_event(&cmd(b), now));
        assert!(shell_helper_surface_event(&cmd(a), now));
        assert!(shell_helper_surface_event(
            &OverlayMsg::Remove(a.to_owned()),
            now
        ));
        assert!(!shell_helper_surface_event(&cmd(a), now));
        assert!(!shell_helper_surface_event(
            &OverlayMsg::Revive(b.to_owned()),
            now
        ));
        assert!(shell_helper_surface_event(&cmd(b), now));
    }

    /// The helper paints one label. A session that takes its cursor over
    /// gets its own label and visibility sent, so a hidden label stays
    /// hidden and a shown one comes back as sessions alternate.
    #[test]
    fn shell_helper_label_follows_the_session_that_takes_the_cursor() {
        let mut labels = ShellHelperLabels::default();
        let label =
            |key: &str, text: &str| keyed(key, OverlayCommand::SetSessionLabel(text.into()));
        let visible = |key: &str, show| keyed(key, OverlayCommand::SetSessionLabelVisible(show));
        let mut step = |msg: OverlayMsg| {
            let changed = labels.record(&msg);
            let OverlayMsg::Cmd(command) = &msg else {
                return None;
            };
            labels.paint(&command.key, changed, true)
        };

        assert_eq!(step(label("a", "Agent A")), Some("Agent A".into()));
        assert_eq!(step(visible("a", false)), Some(String::new()));
        assert_eq!(step(cmd("a")), None);
        assert_eq!(step(label("b", "Agent B")), Some("Agent B".into()));
        assert_eq!(step(cmd("b")), None);
        assert_eq!(step(cmd("a")), Some(String::new()));
        assert_eq!(step(cmd("b")), Some("Agent B".into()));
        assert_eq!(step(OverlayMsg::Remove("b".into())), None);
        assert_eq!(step(cmd("b")), Some(String::new()));
        assert_eq!(step(visible("a", true)), Some("Agent A".into()));
    }

    fn keyed(key: &str, cmd: OverlayCommand) -> OverlayMsg {
        OverlayMsg::Cmd(KeyedOverlayCommand {
            key: key.to_owned(),
            cmd,
        })
    }

    fn poses() -> ShellHelperPoses {
        ShellHelperPoses {
            model: cursor_overlay::pose_stream::PoseModel::new(CursorConfig::default()),
            look_sent: None,
        }
    }

    fn move_to(x: f64, y: f64) -> OverlayCommand {
        OverlayCommand::MoveTo {
            x,
            y,
            end_heading_radians: std::f64::consts::FRAC_PI_4,
            target: None,
        }
    }

    /// The helper gets the shared planner's path for a move, with the
    /// arrival that releases the waiting action, and a one-pose track for
    /// a snap. Only commands that reach it send anything.
    #[test]
    fn moves_and_snaps_reach_the_helper_as_pose_tracks() {
        let now = Instant::now();
        let mut poses = poses();
        let snap = shell_helper_pose_update(&mut poses, &cmd("a"), true, now);
        let track: serde_json::Value =
            serde_json::from_str(snap.track.as_deref().unwrap()).unwrap();
        assert_eq!(track["samples"].as_array().unwrap().len(), 1);
        assert!(track["arrival"].is_null());
        assert_eq!(track["rest"].as_array().unwrap().len(), 3);
        assert_eq!(snap.arrival, None, "a snap has no glide to wait for");

        let glide =
            shell_helper_pose_update(&mut poses, &keyed("a", move_to(600.0, 400.0)), true, now);
        let track: serde_json::Value =
            serde_json::from_str(glide.track.as_deref().unwrap()).unwrap();
        let samples = track["samples"].as_array().unwrap();
        assert!(samples.len() > 10, "the planned path, not one jump");
        let last = samples.last().unwrap().as_array().unwrap();
        assert!((last[1].as_f64().unwrap() - 600.0).abs() < 1.0);
        assert!((last[2].as_f64().unwrap() - 400.0).abs() < 1.0);
        let (wait, seq) = glide.arrival.unwrap();
        assert!(wait > Duration::ZERO);
        assert_eq!(poses.model.move_seq(&"a".to_owned()), Some(seq));

        let elsewhere =
            shell_helper_pose_update(&mut poses, &keyed("b", move_to(9.0, 9.0)), false, now);
        assert_eq!(elsewhere, ShellHelperPoseUpdate::default());
    }

    /// The look (resting float, halo colour) is sent once, again when it
    /// changes (another session's colour), and again after the helper hid.
    #[test]
    fn the_helper_look_is_sent_only_when_it_changes() {
        let now = Instant::now();
        let mut poses = poses();
        let first = shell_helper_pose_update(&mut poses, &cmd("a"), true, now);
        assert!(first.look.is_some());
        assert_eq!(
            shell_helper_pose_update(&mut poses, &cmd("a"), true, now).look,
            None
        );
        let other = shell_helper_pose_update(&mut poses, &cmd("b"), true, now);
        assert!(other.look.is_some() && other.look != first.look);
        shell_helper_pose_update(&mut poses, &OverlayMsg::Remove("b".to_owned()), true, now);
        assert!(shell_helper_pose_update(&mut poses, &cmd("a"), true, now)
            .look
            .is_some());
    }
}

#[cfg(test)]
mod overlay_availability_tests {
    use super::*;
    use crate::desktop::Compositor;

    fn sample_render_map() -> RenderMap {
        RenderMap::new(
            CursorConfig::default(),
            X11Screen {
                scr_w: 1920,
                scr_h: 1080,
            },
        )
    }

    #[test]
    fn desktop_and_wayland_backend_availability_is_classified_honestly() {
        assert_eq!(
            classify_linux_overlay_availability(
                Desktop::XWayland(Compositor::Other),
                || WaylandOverlayBackend::LayerShell,
                || true,
                || Ok(()),
                || Ok(()),
            ),
            Err(OverlayUnavailableReason::UnsupportedCompositor)
        );
        assert_eq!(
            classify_linux_overlay_availability(
                Desktop::Wayland(Compositor::Other),
                || WaylandOverlayBackend::None,
                || true,
                || Err(OverlayUnavailableReason::UnsupportedCompositor),
                || Ok(()),
            ),
            Err(OverlayUnavailableReason::UnsupportedCompositor)
        );
        assert_eq!(
            classify_linux_overlay_availability(
                Desktop::Wayland(Compositor::Other),
                || WaylandOverlayBackend::None,
                || true,
                || Err(OverlayUnavailableReason::NoDisplay),
                || Ok(()),
            ),
            Err(OverlayUnavailableReason::NoDisplay)
        );
        assert_eq!(
            classify_linux_overlay_availability(
                Desktop::Wayland(Compositor::Hyprland),
                || WaylandOverlayBackend::LayerShell,
                || false,
                || Ok(()),
                || Err(OverlayUnavailableReason::NoDisplay),
            ),
            Ok(())
        );
        assert_eq!(
            classify_linux_overlay_availability(
                Desktop::Wayland(Compositor::Hyprland),
                || WaylandOverlayBackend::LayerShell,
                || false,
                || Err(OverlayUnavailableReason::NoDisplay),
                || Ok(()),
            ),
            Err(OverlayUnavailableReason::NoDisplay)
        );
        for helper in [
            WaylandOverlayBackend::SemanticShellHelper,
            WaylandOverlayBackend::LegacyShellHelper,
        ] {
            assert_eq!(
                classify_linux_overlay_availability(
                    Desktop::Wayland(Compositor::Other),
                    || helper,
                    || true,
                    || Err(OverlayUnavailableReason::UnsupportedCompositor),
                    || Err(OverlayUnavailableReason::NoDisplay),
                ),
                Ok(())
            );
            assert_eq!(
                classify_linux_overlay_availability(
                    Desktop::Wayland(Compositor::Other),
                    || helper,
                    || false,
                    || Ok(()),
                    || Ok(()),
                ),
                Err(OverlayUnavailableReason::RendererStopped)
            );
        }
        assert_eq!(
            classify_linux_overlay_availability(
                Desktop::X11,
                || WaylandOverlayBackend::None,
                || true,
                || Ok(()),
                || Err(OverlayUnavailableReason::NoDisplay),
            ),
            Err(OverlayUnavailableReason::NoDisplay)
        );
        assert_eq!(
            classify_linux_overlay_availability(
                Desktop::X11,
                || WaylandOverlayBackend::None,
                || true,
                || Ok(()),
                || Ok(()),
            ),
            Ok(())
        );
    }

    #[test]
    fn layer_shell_globals_distinguish_no_display_from_unsupported_compositor() {
        assert_eq!(
            classify_layer_shell_globals([
                "wl_compositor",
                "wl_shm",
                "zwlr_layer_shell_v1",
                "wl_output",
            ]),
            Ok(())
        );
        assert_eq!(
            classify_layer_shell_globals(["wl_compositor", "wl_shm", "zwlr_layer_shell_v1"]),
            Err(OverlayUnavailableReason::NoDisplay)
        );
        for missing in [
            &["wl_compositor", "wl_shm", "wl_output"][..],
            &["wl_shm", "zwlr_layer_shell_v1", "wl_output"][..],
            &["wl_compositor", "zwlr_layer_shell_v1", "wl_output"][..],
            &["zwlr_layer_shell_v1"][..],
            &[][..],
        ] {
            assert_eq!(
                classify_layer_shell_globals(missing.iter().copied()),
                Err(OverlayUnavailableReason::UnsupportedCompositor),
                "globals {missing:?}"
            );
        }
    }

    #[tokio::test]
    async fn lazy_overlay_host_waits_for_starting_and_allows_not_started() {
        static NOT_STARTED: OverlayHostTracker = OverlayHostTracker::new();
        assert_eq!(
            wait_lazy_overlay_host(false, &NOT_STARTED, Duration::from_secs(1)).await,
            Err(OverlayUnavailableReason::NotEnabledByHost)
        );
        assert_eq!(
            wait_lazy_overlay_host(true, &NOT_STARTED, Duration::from_secs(1)).await,
            Ok(())
        );

        static STARTING_OK: OverlayHostTracker = OverlayHostTracker::new();
        STARTING_OK.mark_starting();
        let handle = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(15));
            STARTING_OK.mark_running();
        });
        assert_eq!(
            wait_lazy_overlay_host(true, &STARTING_OK, Duration::from_secs(2)).await,
            Ok(())
        );
        handle.join().unwrap();

        static STARTING_FAIL: OverlayHostTracker = OverlayHostTracker::new();
        STARTING_FAIL.mark_starting();
        let handle = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(15));
            STARTING_FAIL.mark_unavailable(OverlayUnavailableReason::NoDisplay);
        });
        assert_eq!(
            wait_lazy_overlay_host(true, &STARTING_FAIL, Duration::from_secs(2)).await,
            Err(OverlayUnavailableReason::NoDisplay)
        );
        handle.join().unwrap();

        static STARTING_TIMEOUT: OverlayHostTracker = OverlayHostTracker::new();
        STARTING_TIMEOUT.mark_starting();
        assert_eq!(
            wait_lazy_overlay_host(true, &STARTING_TIMEOUT, Duration::from_millis(15)).await,
            Err(OverlayUnavailableReason::RendererNotStarted)
        );
    }

    #[test]
    fn wayland_render_lifecycle_resets_disabled_cursor_on_remove_and_revive() {
        let render = Mutex::new(Some(sample_render_map()));
        let is_enabled = |key: &str| {
            render
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|map| map.is_enabled(key))
        };

        apply_enabled_in_render(&render, "a".to_owned(), false);
        assert!(!is_enabled("a"));
        remove_in_render(&render, "a".to_owned());
        assert!(render.lock().unwrap().as_ref().unwrap().ended.contains("a"));
        // A late disable while tombstoned must not resurrect a disabled entry.
        apply_enabled_in_render(&render, "a".to_owned(), false);
        assert!(is_enabled("a"));

        revive_in_render(&render, "a".to_owned());
        assert!(!render.lock().unwrap().as_ref().unwrap().ended.contains("a"));
        assert!(is_enabled("a"));

        apply_enabled_in_render(&render, "a".to_owned(), false);
        assert!(!is_enabled("a"));

        let cleared: Mutex<Option<RenderMap>> = Mutex::new(None);
        remove_in_render(&cleared, "a".to_owned());
        revive_in_render(&cleared, "a".to_owned());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wayland_remove_and_revive_cursor_reset_is_enabled_for() {
        const CHILD: &str = "CUA_TEST_WAYLAND_CURSOR_LIFECYCLE_SYNC";
        if std::env::var_os(CHILD).is_none() {
            let directory = tempfile::tempdir().unwrap();
            let missing_bus = directory.path().join("missing-bus");
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "overlay::overlay_availability_tests::wayland_remove_and_revive_cursor_reset_is_enabled_for",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env(crate::desktop::ENABLE_WAYLAND_ENV, "1")
                .env("WAYLAND_DISPLAY", directory.path().join("missing-compositor"))
                .env("XDG_RUNTIME_DIR", directory.path())
                .env(
                    "DBUS_SESSION_BUS_ADDRESS",
                    format!("unix:path={}", missing_bus.display()),
                )
                .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
                .env_remove("NIRI_SOCKET")
                .env_remove("CUA_INJECT_SOCKET")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        assert!(crate::wayland::is_wayland());
        init(CursorConfig::default());
        apply_enabled_in_render(&RENDER, "a".to_owned(), false);
        assert!(!is_enabled_for("a"));
        remove_cursor("a".to_owned());
        revive_cursor("a".to_owned());
        assert!(is_enabled_for("a"));
    }

    #[test]
    fn x11_set_enabled_refuses_unavailable_and_updates_healthy_render_map() {
        let render = Mutex::new(Some(sample_render_map()));
        assert_eq!(
            set_x11_enabled_with(None, &render, "s".to_owned(), true),
            Err(OverlayUnavailableReason::NotEnabledByHost)
        );

        let (tx, _rx) = std::sync::mpsc::sync_channel::<OverlayMsg>(1);
        let cleared: Mutex<Option<RenderMap>> = Mutex::new(None);
        assert_eq!(
            set_x11_enabled_with(Some(&tx), &cleared, "s".to_owned(), true),
            Err(OverlayUnavailableReason::RendererStopped)
        );

        let (tx, rx) = std::sync::mpsc::sync_channel::<OverlayMsg>(1);
        drop(rx);
        assert_eq!(
            set_x11_enabled_with(Some(&tx), &render, "s".to_owned(), false),
            Err(OverlayUnavailableReason::RendererStopped)
        );
        assert!(render.lock().unwrap().as_ref().unwrap().is_enabled("s"));

        let (tx, _rx) = std::sync::mpsc::sync_channel::<OverlayMsg>(1);
        tx.try_send(OverlayMsg::Wake).unwrap();
        assert_eq!(
            set_x11_enabled_with(Some(&tx), &render, "s".to_owned(), false),
            Err(OverlayUnavailableReason::CommandQueueFull)
        );
        assert!(render.lock().unwrap().as_ref().unwrap().is_enabled("s"));

        let (tx, rx) = std::sync::mpsc::sync_channel::<OverlayMsg>(4);
        set_x11_enabled_with(Some(&tx), &render, "alpha".to_owned(), false).unwrap();
        assert!(!render.lock().unwrap().as_ref().unwrap().is_enabled("alpha"));
        assert!(render.lock().unwrap().as_ref().unwrap().is_enabled("beta"));
        assert!(matches!(
            rx.try_recv(),
            Ok(OverlayMsg::Cmd(KeyedOverlayCommand {
                ref key,
                cmd: OverlayCommand::SetEnabled(false),
            })) if key == "alpha"
        ));

        apply_enabled_in_render(&render, "alpha".to_owned(), true);
        assert!(render.lock().unwrap().as_ref().unwrap().is_enabled("alpha"));
        apply_enabled_in_render(&cleared, "alpha".to_owned(), true);

        let refusal = crate::tools::cursor_overlay_unavailable(
            OverlayUnavailableReason::UnsupportedCompositor,
        );
        assert_eq!(refusal.is_error, Some(true));
        let body = refusal.structured_content.unwrap();
        assert_eq!(body["refusal"]["code"], "facility_unavailable");
        assert_eq!(body["refusal"]["facility"], "linux_cursor_overlay");
        assert_eq!(body["refusal"]["reason"], "unsupported_compositor");
    }

    #[tokio::test]
    async fn set_enabled_for_refuses_human_origin_sessions() {
        use cua_driver_core::agent_cursor::{forget_input_origin, set_input_origin, InputOrigin};
        let session = "linux-overlay-human-set-enabled";
        set_input_origin(session, InputOrigin::Human);
        let result = set_enabled_for(session.to_owned(), true).await;
        forget_input_origin(session);
        assert_eq!(result, Err(OverlayUnavailableReason::SuppressedForSession));
    }
}
